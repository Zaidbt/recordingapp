//! Background music: one stereo track under the voice.
//!
//! The music is decoded once into a 48 kHz interleaved stereo f32 file in the
//! project, normalised to the voice's loudness, then mixed under the processed
//! voice with a volume, an automatic "ducking" (the music dips while you speak
//! and comes back in the pauses), a loop, a short fade-in and a fade-out at
//! the end of the video.

use std::path::Path;
use std::sync::Arc;

use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};

use crate::dsp::{db_to_lin, SR};
use crate::io;
use crate::source::F32Writer;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct MusicSettings {
    /// Interleaved stereo f32 file in the project's audio folder.
    pub file: String,
    /// Original file name (shown to the user).
    pub name: String,
    /// Length in stereo frames (48 kHz).
    pub frames: usize,
    /// Gain that brings the music to the voice's loudness.
    pub norm_db: f32,
    /// Music level under the voice (dB, 0 = as loud as the voice).
    pub volume_db: f32,
    /// How much the music dips while you speak (dB).
    pub duck_db: f32,
    /// Repeat the music until the end of the voice.
    pub looped: bool,
    /// Fade-out at the end of the project (seconds).
    pub fade_s: f32,
}

impl MusicSettings {
    pub const DEFAULT_VOLUME_DB: f32 = -12.0;
    pub const DEFAULT_DUCK_DB: f32 = 8.0;
}

/// Decode `path`, resample to 48 kHz stereo and store it in `audio_dir`.
pub fn import(audio_dir: &Path, path: &Path, progress: &mut dyn FnMut(&str, f32)) -> Result<MusicSettings> {
    std::fs::create_dir_all(audio_dir)?;
    let (l, r, sr) = io::decode_stereo(path, &mut |f| progress("Lecture de la musique", f * 0.6))?;
    if l.len() < sr as usize / 2 {
        return Err(anyhow!("fichier de musique trop court ou illisible"));
    }
    let mut chans: Vec<Vec<f32>> = Vec::new();
    for (k, x) in [l, r].into_iter().enumerate() {
        if sr == SR as u32 {
            chans.push(x);
            continue;
        }
        let mut y = Vec::with_capacity((x.len() as f64 * SR as f64 / sr as f64) as usize + 16);
        io::resample(&x, sr, SR as u32, &mut |c| {
            y.extend_from_slice(c);
            Ok(())
        })?;
        progress("Conversion de la musique", 0.6 + 0.15 * (k + 1) as f32);
        chans.push(y);
    }
    let frames = chans[0].len().min(chans[1].len());
    // Loudness: RMS of the loudest 50 % of 400 ms blocks (ignores intros / silences).
    let blk = SR as usize * 2 / 5;
    let mut e: Vec<f32> = (0..frames / blk)
        .map(|b| {
            let s = b * blk;
            (s..s + blk).map(|i| 0.5 * (chans[0][i] * chans[0][i] + chans[1][i] * chans[1][i])).sum::<f32>() / blk as f32
        })
        .collect();
    e.sort_by(|a, b| b.partial_cmp(a).unwrap());
    let top = &e[..(e.len() / 2).max(1).min(e.len())];
    let rms = (top.iter().sum::<f32>() / top.len().max(1) as f32).max(1e-10);
    // The processed voice sits around -17 dBFS RMS (-14 LUFS): match it.
    let norm_db = (-17.0 - 10.0 * rms.log10()).clamp(-30.0, 30.0);
    let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
    let file = format!("music_{stamp}.f32");
    let mut w = F32Writer::create(&audio_dir.join(&file))?;
    let mut buf = Vec::with_capacity(1 << 16);
    for i in 0..frames {
        buf.push(chans[0][i]);
        buf.push(chans[1][i]);
        if buf.len() >= 1 << 16 {
            w.write(&buf)?;
            buf.clear();
        }
    }
    w.write(&buf)?;
    w.finish()?;
    progress("Musique prête", 1.0);
    let name = path.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    Ok(MusicSettings {
        file,
        name,
        frames,
        norm_db,
        volume_db: MusicSettings::DEFAULT_VOLUME_DB,
        duck_db: MusicSettings::DEFAULT_DUCK_DB,
        looped: true,
        fade_s: 3.0,
    })
}

/// The decoded music, memory-mapped.
pub struct MusicTrack {
    pub settings: MusicSettings,
    map: memmap2::Mmap,
}

impl std::fmt::Debug for MusicTrack {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MusicTrack").field("settings", &self.settings).finish()
    }
}

impl MusicTrack {
    pub fn open(audio_dir: &Path, settings: MusicSettings) -> Result<Arc<Self>> {
        let f = std::fs::File::open(audio_dir.join(&settings.file))?;
        // SAFETY: written once at import, read-only afterwards.
        let map = unsafe { memmap2::Mmap::map(&f)? };
        Ok(Arc::new(Self { settings, map }))
    }

    fn data(&self) -> &[f32] {
        bytemuck::cast_slice(&self.map[..self.map.len() / 8 * 8])
    }

    fn frames(&self) -> usize {
        (self.data().len() / 2).min(self.settings.frames.max(1))
    }

    /// Stereo frame at timeline position `i` (looped or silent past the end).
    fn frame(&self, i: usize) -> (f32, f32) {
        let n = self.frames();
        if n == 0 {
            return (0.0, 0.0);
        }
        let k = if self.settings.looped { i % n } else if i < n { i } else { return (0.0, 0.0) };
        let d = self.data();
        (d[2 * k], d[2 * k + 1])
    }
}

/// Mixes the music under the processed voice, sample by sample.
pub struct MusicMix {
    track: Option<Arc<MusicTrack>>,
    /// Timeline position of the next output sample (may start negative).
    pos: i64,
    /// Total project length (for the fade-out).
    total: usize,
    gain: f32,
    duck: f32,
    env: f32,
    hold: usize,
    duck_gain: f32,
    lim_gain: f32,
    ceiling: f32,
}

impl MusicMix {
    /// `start`: timeline position of the first sample given to `process`.
    pub fn new(track: Option<Arc<MusicTrack>>, start: i64, total: usize, ceiling_db: f32) -> Self {
        let mut m = Self {
            track: None,
            pos: start,
            total,
            gain: 0.0,
            duck: 1.0,
            env: 0.0,
            hold: 0,
            duck_gain: 1.0,
            lim_gain: 1.0,
            ceiling: db_to_lin(ceiling_db),
        };
        m.set_track(track);
        m
    }

    pub fn set_track(&mut self, track: Option<Arc<MusicTrack>>) {
        if let Some(t) = &track {
            self.gain = db_to_lin(t.settings.norm_db + t.settings.volume_db);
            self.duck = db_to_lin(-t.settings.duck_db.max(0.0));
        }
        self.track = track;
    }

    pub fn active(&self) -> bool {
        self.track.is_some()
    }

    /// Voice sample in, stereo mix out.
    #[inline]
    pub fn process(&mut self, voice: f32) -> (f32, f32) {
        let pos = self.pos;
        self.pos += 1;
        let Some(t) = &self.track else { return (voice, voice) };
        // Voice detector for the ducking (voice above -30 dBFS: the processed voice
        // peaks near 0 dBFS, room noise stays far below): fast attack, hold
        // through short gaps.
        const ATT: f32 = 0.0021; // ~10 ms
        const REL: f32 = 0.00014; // ~150 ms
        let a = voice.abs();
        self.env += (a - self.env) * if a > self.env { ATT } else { REL };
        if self.env > 0.03 {
            self.hold = (SR * 0.25) as usize;
        } else if self.hold > 0 {
            self.hold -= 1;
        }
        let target = if self.hold > 0 { self.duck } else { 1.0 };
        // Dip in ~80 ms, come back in ~400 ms.
        let c = if target < self.duck_gain { 0.00026 } else { 0.00005 };
        self.duck_gain += (target - self.duck_gain) * c;
        if pos < 0 {
            return (voice, voice);
        }
        let p = pos as usize;
        // Fade-in 0.4 s at the start, fade-out at the end of the project.
        let fin = (p as f32 / (SR * 0.4)).min(1.0);
        let fade_len = (t.settings.fade_s.max(0.0) * SR) as usize;
        let fout = if fade_len > 0 && self.total > 0 {
            if p >= self.total {
                0.0
            } else {
                ((self.total - p) as f32 / fade_len as f32).min(1.0)
            }
        } else if p >= self.total {
            0.0
        } else {
            1.0
        };
        let (ml, mr) = t.frame(p);
        let g = self.gain * self.duck_gain * fin * fout * fout;
        let (l, r) = (voice + ml * g, voice + mr * g);
        // Safety limiter on the sum (instant attack, ~50 ms release).
        let peak = l.abs().max(r.abs());
        let need = if peak * self.lim_gain > self.ceiling { self.ceiling / peak } else { 1.0 };
        self.lim_gain = if need < self.lim_gain { need } else { self.lim_gain + (1.0 - self.lim_gain) * 0.0004 };
        (l * self.lim_gain, r * self.lim_gain)
    }
}
