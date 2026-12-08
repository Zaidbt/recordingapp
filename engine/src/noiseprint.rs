//! Noise-print reduction (like FL Studio Edison / Audacity "Noise Reduction"):
//! learn the spectrum of the room noise from a passage where nobody speaks,
//! then subtract it from the whole recording, frequency by frequency.
//!
//! STFT 2048 / hop 512 (75 % overlap, Hann), smoothed spectral gains with a
//! floor (never fully mutes) to avoid "musical noise" artefacts.

use rustfft::num_complex::Complex32;
use rustfft::{Fft, FftPlanner};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

use anyhow::Result;

use crate::source::F32Writer;
use crate::timeline::Timeline;

pub const N: usize = 2048;
pub const HOP: usize = 512;
pub const BINS: usize = N / 2 + 1;
/// Speech range used to tell voice frames from noise frames (150 Hz - 8 kHz).
const LO_BIN: usize = 150 * N / 48_000;
const HI_BIN: usize = 8_000 * N / 48_000;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct NoiseProfile {
    /// Mean noise power per FFT bin of the original recording.
    pub power: Vec<f32>,
    /// Same, measured on the AI-denoised signal (what is left after RNNoise).
    #[serde(default)]
    pub power_wet: Vec<f32>,
    /// 95th percentile of the power per bin: how loud the noise gets at its
    /// peaks (catches crackles and "tch tch" that an average misses).
    #[serde(default)]
    pub p95: Vec<f32>,
    #[serde(default)]
    pub p95_wet: Vec<f32>,
    /// Seconds of audio the profile was learned from.
    pub seconds: f32,
    /// true = learned on the user's selection, false = found automatically.
    pub manual: bool,
}

impl NoiseProfile {
    /// Short fingerprint used to know whether a source is up to date.
    pub fn hash(&self) -> u64 {
        let mut h: u64 = 1469598103934665603;
        for v in self.power.iter().chain(&self.p95) {
            h ^= v.to_bits() as u64;
            h = h.wrapping_mul(1099511628211);
        }
        h
    }

    /// Level per bin under which sound is treated as noise. `sensitivity_db`
    /// (the "Seuil" slider) raises it: 0 = only the quietest noise, 12 = also
    /// sounds well above the noise peaks.
    pub fn thresholds(&self, wet: bool, sensitivity_db: f32) -> Thresholds {
        Thresholds {
            bins: self.threshold(wet, sensitivity_db),
            voice: self.threshold(wet, 6.0),
            // Noise that hides under the voice: the AI denoiser lets it through
            // while someone speaks, so the original level is the right estimate
            // for both signals.
            noise: if self.power.len() == BINS { self.power.clone() } else { vec![0.0; BINS] },
        }
    }

    pub fn threshold(&self, wet: bool, sensitivity_db: f32) -> Vec<f32> {
        let (mean, p95) = if wet && self.power_wet.len() == BINS {
            (&self.power_wet, &self.p95_wet)
        } else {
            (&self.power, &self.p95)
        };
        if p95.len() == BINS {
            p95.iter().map(|p| p * 10f32.powf((sensitivity_db - 5.0) / 10.0) + 1e-20).collect()
        } else {
            mean.iter().map(|p| p * 10f32.powf(sensitivity_db / 10.0) + 1e-20).collect()
        }
    }
}

fn hann() -> Vec<f32> {
    (0..N).map(|i| 0.5 - 0.5 * (2.0 * std::f32::consts::PI * i as f32 / N as f32).cos()).collect()
}

struct Stft {
    fwd: Arc<dyn Fft<f32>>,
    inv: Arc<dyn Fft<f32>>,
    win: Vec<f32>,
    buf: Vec<Complex32>,
}

impl Stft {
    fn new() -> Self {
        let mut p = FftPlanner::<f32>::new();
        Self { fwd: p.plan_fft_forward(N), inv: p.plan_fft_inverse(N), win: hann(), buf: vec![Complex32::new(0.0, 0.0); N] }
    }

    fn power(&mut self, frame: &[f32], out: &mut [f32]) {
        for i in 0..N {
            self.buf[i] = Complex32::new(frame[i] * self.win[i], 0.0);
        }
        self.fwd.process(&mut self.buf);
        for k in 0..BINS {
            out[k] = self.buf[k].norm_sqr();
        }
    }
}

/// Learn a noise profile from the timeline (original + AI-denoised signals).
/// With `range`, every frame inside it is used (the user selected pure noise).
/// Without, the quietest 10 % of frames are used (pauses between phrases).
pub fn learn(tl: &Timeline, range: Option<(usize, usize)>) -> Option<NoiseProfile> {
    let (a, b) = range.unwrap_or((0, tl.len()));
    let b = b.min(tl.len());
    if b < a + N {
        return None;
    }
    let mut raw = vec![0f32; N];
    let mut wet = vec![0f32; N];
    let mut starts: Vec<usize> = (a..=b - N).step_by(HOP).collect();
    if range.is_none() {
        // Pass 1: energy of every frame (cheap, time domain).
        let mut e: Vec<(f32, usize)> = starts
            .iter()
            .map(|&s| {
                tl.render_base(s, &mut raw, &mut wet);
                (raw.iter().map(|v| v * v).sum::<f32>(), s)
            })
            .collect();
        // Ignore digital silence (exact zeros), keep the quietest 10 %.
        e.retain(|(x, _)| *x > 1e-12);
        if e.len() < 20 {
            return None;
        }
        e.sort_by(|x, y| x.0.partial_cmp(&y.0).unwrap());
        let keep = (e.len() / 10).max(20).min(e.len());
        starts = e[..keep].iter().map(|x| x.1).collect();
    }
    let mut st = Stft::new();
    let mut acc = vec![0f64; BINS];
    let mut acc_w = vec![0f64; BINS];
    let mut p = vec![0f32; BINS];
    // Frames kept for the percentiles (at most 1500, evenly spread).
    let stride = starts.len().div_ceil(1500).max(1);
    let mut frames: Vec<Vec<f32>> = Vec::new();
    let mut frames_w: Vec<Vec<f32>> = Vec::new();
    for (i, &s) in starts.iter().enumerate() {
        tl.render_base(s, &mut raw, &mut wet);
        st.power(&raw, &mut p);
        for k in 0..BINS {
            acc[k] += p[k] as f64;
        }
        if i % stride == 0 {
            frames.push(p.clone());
        }
        st.power(&wet, &mut p);
        for k in 0..BINS {
            acc_w[k] += p[k] as f64;
        }
        if i % stride == 0 {
            frames_w.push(p.clone());
        }
    }
    let n = starts.len().max(1) as f64;
    let pct = |fr: &[Vec<f32>]| -> Vec<f32> {
        let mut col = vec![0f32; fr.len()];
        let idx = ((fr.len() as f32 - 1.0) * 0.95).round() as usize;
        (0..BINS)
            .map(|k| {
                for (j, f) in fr.iter().enumerate() {
                    col[j] = f[k];
                }
                *col.select_nth_unstable_by(idx, |a, b| a.partial_cmp(b).unwrap()).1
            })
            .collect()
    };
    Some(NoiseProfile {
        power: acc.iter().map(|v| (v / n) as f32).collect(),
        power_wet: acc_w.iter().map(|v| (v / n) as f32).collect(),
        p95: pct(&frames),
        p95_wet: pct(&frames_w),
        seconds: (starts.len() * HOP) as f32 / 48_000.0,
        manual: range.is_some(),
    })
}

/// Remove the learned noise from `input`; writes exactly `input.len()` samples.
///
/// Per frequency bin, the (time-smoothed) power is compared to the noise
/// level + `sensitivity_db`: below it the bin is lowered by `reduction_db`,
/// above it it is kept, with a 6 dB soft knee. Gains are smoothed across
/// frequency and released slowly over time, which avoids "musical noise".
pub fn reduce(input: &[f32], thr: &Thresholds, reduction_db: f32, out: &mut F32Writer, progress: &mut dyn FnMut(f32)) -> Result<()> {
    reduce_to(input, thr, reduction_db, &mut |c| out.write(c), progress)
}

/// Per-bin levels: `bins` = the user's threshold (Seuil), `voice` = fixed
/// reference used only to decide whether a frame contains voice at all.
pub struct Thresholds {
    pub bins: Vec<f32>,
    pub voice: Vec<f32>,
    /// Mean noise power per bin (subtracted under the voice).
    pub noise: Vec<f32>,
}

/// Same, in memory (previews).
pub fn reduce_vec(input: &[f32], thr: &Thresholds, reduction_db: f32) -> Vec<f32> {
    let mut v = Vec::with_capacity(input.len());
    let _ = reduce_to(
        input,
        thr,
        reduction_db,
        &mut |c| {
            v.extend_from_slice(c);
            Ok(())
        },
        &mut |_| {},
    );
    v
}

fn reduce_to(
    input: &[f32],
    thresholds: &Thresholds,
    reduction_db: f32,
    out: &mut dyn FnMut(&[f32]) -> Result<()>,
    progress: &mut dyn FnMut(f32),
) -> Result<()> {
    let len = input.len();
    let mut st = Stft::new();
    let red = reduction_db.max(0.0);
    let thr = &thresholds.bins;
    let vthr = &thresholds.voice;
    let noise = &thresholds.noise;
    // Under the voice the noise is subtracted too (spectral subtraction with
    // over-subtraction 2.5), down to the "Intensité" setting per bin. Bins where
    // the voice is well above the noise keep a gain of ~1, so vowels and "s" /
    // "ch" stay whole while the hiss between and above the harmonics goes
    // (measured on a real take: hiss under vowels -25 dB, voice +-0.2 dB).
    let alpha: f32 = 2.5;
    let wfl_db: f32 = red;
    let wfloor = 10f32.powf(-wfl_db.min(red) / 10.0);
    let mut wdb = vec![0f32; BINS];
    let norm = 1.0 / (N as f32 * 1.5); // IFFT scale × Hann² overlap-add (75 %) = 1.5
    let mut acc = vec![0f32; N];
    let mut ps = vec![0f32; BINS]; // smoothed power
    let mut gdb = vec![0f32; BINS];
    let mut dil = vec![0f32; BINS];
    let mut gprev = vec![0f32; BINS]; // gain in dB (<= 0)
    let mut frame = vec![0f32; N];
    let mut chunk: Vec<f32> = Vec::with_capacity(1 << 16);
    let mut written = 0usize;
    const KNEE: f32 = 6.0;
    const RELEASE_DB_PER_HOP: f32 = 2.0; // ~190 dB/s: closes in ~100 ms
    let mut s: isize = -((N - HOP) as isize);
    while written < len {
        for i in 0..N {
            let idx = s + i as isize;
            frame[i] = if idx >= 0 && (idx as usize) < len { input[idx as usize] } else { 0.0 };
        }
        for i in 0..N {
            st.buf[i] = Complex32::new(frame[i] * st.win[i], 0.0);
        }
        st.fwd.process(&mut st.buf);
        let mut open = 0usize;
        for k in 0..BINS {
            let p = st.buf[k].norm_sqr();
            ps[k] = 0.5 * ps[k] + 0.5 * p;
            // Under the voice: subtract the noise share of every bin (Wiener).
            let snr = (ps[k].max(p) / (noise[k] + 1e-20)).max(1e-6);
            let gw = (1.0 - alpha / snr).max(wfloor);
            wdb[k] = 10.0 * gw.log10(); // power gain -> amplitude dB
            let over = 10.0 * ((ps[k].max(p)) / thr[k] + 1e-20).log10(); // dB above threshold
            let t = ((over + KNEE / 2.0) / KNEE).clamp(0.0, 1.0);
            gdb[k] = -red * (1.0 - t);
            if (LO_BIN..HI_BIN).contains(&k) && ps[k].max(p) > vthr[k] {
                open += 1;
            }
        }
        // A frame where only a few scattered bins poke above the noise is
        // still noise (random peaks, "tch"): close it. Voice lights up many
        // bins at once (harmonics, or broadband for "s" / "ch").
        let frac = open as f32 / (HI_BIN - LO_BIN) as f32;
        let w = ((frac - 0.06) / 0.08).clamp(0.0, 1.0);
        if w < 1.0 {
            for g in gdb.iter_mut() {
                *g = *g * w - red * (1.0 - w);
            }
        }
        // Frequency smoothing that protects the voice: a bin keeps the gain of
        // its most open neighbour (±2 bins, so a harmonic and its skirt stay
        // whole), then a light ±1 average removes "musical noise" specks.
        for k in 0..BINS {
            let lo = k.saturating_sub(2);
            let hi = (k + 2).min(BINS - 1);
            dil[k] = gdb[lo..=hi].iter().fold(f32::MIN, |m, v| m.max(*v));
        }
        for k in 0..BINS {
            let lo = k.saturating_sub(1);
            let hi = (k + 1).min(BINS - 1);
            let m = dil[lo..=hi].iter().sum::<f32>() / (hi - lo + 1) as f32;
            // Attack instantly, release slowly.
            gprev[k] = m.max(gprev[k] - RELEASE_DB_PER_HOP);
        }
        for k in 0..BINS {
            let lo = k.saturating_sub(1);
            let hi = (k + 1).min(BINS - 1);
            let w = wdb[lo..=hi].iter().sum::<f32>() / (hi - lo + 1) as f32;
            let g = 10f32.powf((gprev[k] + w).max(-red) / 20.0);
            st.buf[k] *= g;
            if k > 0 && k < N / 2 {
                st.buf[N - k] = st.buf[k].conj();
            }
        }
        st.inv.process(&mut st.buf);
        for i in 0..N {
            acc[i] += st.buf[i].re * st.win[i] * norm;
        }
        // The first HOP samples of the accumulator are final.
        for i in 0..HOP {
            let idx = s + i as isize;
            if idx >= 0 && (idx as usize) < len {
                chunk.push(acc[i]);
                written += 1;
            }
        }
        acc.copy_within(HOP.., 0);
        acc[N - HOP..].iter_mut().for_each(|v| *v = 0.0);
        s += HOP as isize;
        if chunk.len() >= 1 << 16 {
            out(&chunk)?;
            chunk.clear();
            progress(written as f32 / len.max(1) as f32);
        }
    }
    out(&chunk)?;
    progress(1.0);
    Ok(())
}
