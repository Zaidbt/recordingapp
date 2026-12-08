//! File input/output: decoding imported audio, high-quality resampling to 48 kHz.

use std::fs::File;
use std::path::Path;

use anyhow::{anyhow, Result};
use symphonia::core::audio::SampleBuffer;
use symphonia::core::codecs::{DecoderOptions, CODEC_TYPE_NULL};
use symphonia::core::errors::Error as SymErr;
use symphonia::core::formats::FormatOptions;
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;

use crate::source::F32Writer;

/// Decode any common audio file (wav, mp3, m4a/aac, flac, ogg) to a mono f32
/// file at the file's own sample rate. Returns that sample rate.
pub fn decode_to_f32(path: &Path, out: &mut F32Writer, progress: &mut dyn FnMut(f32)) -> Result<u32> {
    let mut mono: Vec<f32> = Vec::new();
    decode_with(path, progress, &mut |inter, ch| {
        mono.clear();
        mono.extend(inter.chunks_exact(ch).map(|f| f.iter().sum::<f32>() / ch as f32));
        out.write(&mono)
    })
}

/// Decode to two channels in memory (mono files are duplicated). Returns
/// (left, right, sample rate).
pub fn decode_stereo(path: &Path, progress: &mut dyn FnMut(f32)) -> Result<(Vec<f32>, Vec<f32>, u32)> {
    let (mut l, mut r) = (Vec::new(), Vec::new());
    let sr = decode_with(path, progress, &mut |inter, ch| {
        for f in inter.chunks_exact(ch) {
            l.push(f[0]);
            r.push(if ch > 1 { f[1] } else { f[0] });
        }
        Ok(())
    })?;
    Ok((l, r, sr))
}

/// Decode `path` and hand every block to `sink` as interleaved samples with
/// their channel count. Returns the file's sample rate.
fn decode_with(path: &Path, progress: &mut dyn FnMut(f32), sink: &mut dyn FnMut(&[f32], usize) -> Result<()>) -> Result<u32> {
    let file = File::open(path)?;
    let mss = MediaSourceStream::new(Box::new(file), Default::default());
    let mut hint = Hint::new();
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        hint.with_extension(ext);
    }
    let probed = symphonia::default::get_probe().format(
        &hint,
        mss,
        &FormatOptions::default(),
        &MetadataOptions::default(),
    )?;
    let mut format = probed.format;
    let track = format
        .tracks()
        .iter()
        .find(|t| t.codec_params.codec != CODEC_TYPE_NULL)
        .ok_or_else(|| anyhow!("aucune piste audio dans ce fichier"))?;
    let track_id = track.id;
    let sr = track.codec_params.sample_rate.unwrap_or(48_000);
    let n_frames = track.codec_params.n_frames.unwrap_or(0);
    let mut decoder = symphonia::default::get_codecs().make(&track.codec_params, &DecoderOptions::default())?;
    let mut done: u64 = 0;
    loop {
        let packet = match format.next_packet() {
            Ok(p) => p,
            Err(SymErr::IoError(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(SymErr::ResetRequired) => break,
            Err(e) => return Err(e.into()),
        };
        if packet.track_id() != track_id {
            continue;
        }
        match decoder.decode(&packet) {
            Ok(decoded) => {
                let spec = *decoded.spec();
                let ch = spec.channels.count().max(1);
                let mut buf = SampleBuffer::<f32>::new(decoded.capacity() as u64, spec);
                buf.copy_interleaved_ref(decoded);
                sink(buf.samples(), ch)?;
                done += (buf.samples().len() / ch) as u64;
                if n_frames > 0 {
                    progress((done as f32 / n_frames as f32).min(1.0));
                }
            }
            Err(SymErr::DecodeError(_)) => continue,
            Err(e) => return Err(e.into()),
        }
    }
    Ok(sr)
}

/// Band-limited windowed-sinc resampler (Blackman-Harris window, 512 phases).
/// Transparent for voice (passband to ~0.92 × Nyquist, > 90 dB stopband).
pub fn resample(input: &[f32], in_sr: u32, out_sr: u32, sink: &mut dyn FnMut(&[f32]) -> Result<()>) -> Result<()> {
    if in_sr == out_sr {
        for c in input.chunks(1 << 16) {
            sink(c)?;
        }
        return Ok(());
    }
    const PHASES: usize = 512;
    const HALF: f64 = 24.0;
    let ratio = in_sr as f64 / out_sr as f64; // input samples per output sample
    let fc = (out_sr as f64 / in_sr as f64).min(1.0) * 0.92;
    let w = (HALF / fc).ceil() as isize; // half-width in input samples
    let taps = (2 * w) as usize;
    let mut table = vec![0f32; PHASES * taps];
    for p in 0..PHASES {
        let frac = p as f64 / PHASES as f64;
        let mut sum = 0.0;
        for k in 0..taps {
            let t = (k as isize - w + 1) as f64 - frac; // tap position relative to the output time
            let sinc = if t.abs() < 1e-9 { 1.0 } else { (std::f64::consts::PI * fc * t).sin() / (std::f64::consts::PI * fc * t) };
            let x = (t / (w as f64) + 1.0) / 2.0; // 0..1 across the window
            let win = if (0.0..=1.0).contains(&x) {
                let a = 2.0 * std::f64::consts::PI * x;
                0.35875 - 0.48829 * a.cos() + 0.14128 * (2.0 * a).cos() - 0.01168 * (3.0 * a).cos()
            } else {
                0.0
            };
            let v = fc * sinc * win;
            table[p * taps + k] = v as f32;
            sum += v;
        }
        // Normalise each phase to unity DC gain.
        for k in 0..taps {
            table[p * taps + k] /= sum as f32;
        }
    }
    let out_len = ((input.len() as f64) / ratio).floor() as usize;
    let mut buf = Vec::with_capacity(1 << 16);
    for n in 0..out_len {
        let t = n as f64 * ratio;
        let i0 = t.floor() as isize;
        let frac = t - i0 as f64;
        let p = (frac * PHASES as f64).round() as usize;
        let (i0, p) = if p >= PHASES { (i0 + 1, 0) } else { (i0, p) };
        let kern = &table[p * taps..(p + 1) * taps];
        let start = i0 - w + 1;
        let mut acc = 0f32;
        if start >= 0 && (start as usize + taps) <= input.len() {
            let s = &input[start as usize..start as usize + taps];
            for k in 0..taps {
                acc += s[k] * kern[k];
            }
        } else {
            for k in 0..taps {
                let idx = start + k as isize;
                if idx >= 0 && (idx as usize) < input.len() {
                    acc += input[idx as usize] * kern[k];
                }
            }
        }
        buf.push(acc);
        if buf.len() == buf.capacity() {
            sink(&buf)?;
            buf.clear();
        }
    }
    if !buf.is_empty() {
        sink(&buf)?;
    }
    Ok(())
}

/// Write a 48 kHz WAV file, 16 or 24-bit, mono or stereo (dual mono),
/// pulling samples from `render` until it returns 0.
/// `render` fills interleaved samples with `in_ch` channels (1 or 2) and
/// returns how many samples it wrote; they are written as `channels`.
pub fn write_wav(
    path: &Path,
    channels: u16,
    bits: u16,
    in_ch: usize,
    total: usize,
    render: &mut dyn FnMut(&mut [f32]) -> usize,
    progress: &mut dyn FnMut(f32),
) -> Result<()> {
    let spec = hound::WavSpec { channels, sample_rate: 48_000, bits_per_sample: bits, sample_format: hound::SampleFormat::Int };
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
    }
    let mut w = hound::WavWriter::create(path, spec)?;
    let scale = if bits == 16 { 32767.0 } else { 8_388_607.0 };
    let mut buf = vec![0f32; (1 << 15) * in_ch];
    let mut done = 0usize;
    loop {
        let n = render(&mut buf);
        if n == 0 {
            break;
        }
        let q = |v: f32| (v.clamp(-1.0, 1.0) * scale).round() as i32;
        for f in buf[..n].chunks_exact(in_ch) {
            let (l, r) = if in_ch > 1 { (f[0], f[1]) } else { (f[0], f[0]) };
            let outs: [i32; 2] = if channels > 1 { [q(l), q(r)] } else { [q(0.5 * (l + r)), 0] };
            for &s in &outs[..channels.min(2) as usize] {
                if bits == 16 {
                    w.write_sample(s as i16)?;
                } else {
                    w.write_sample(s)?;
                }
            }
        }
        done += n / in_ch;
        progress((done as f32 / total.max(1) as f32).min(1.0));
    }
    w.finalize()?;
    Ok(())
}
