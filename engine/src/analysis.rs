//! Automatic analysis of the voice: levels, noise, pitch, tonal balance,
//! sibilance, and the "Auto" settings derived from them.

use std::sync::Arc;

use rustfft::num_complex::Complex32;
use rustfft::FftPlanner;
use serde::{Deserialize, Serialize};

use crate::chain::{Analysis, Params};
use crate::dsp::{lin_to_db, Biquad};
use crate::timeline::Timeline;

const FRAME: usize = 1024;
const NFFT: usize = 4096;

/// Tonal-balance bands (Hz) matching the EQ bands.
pub const BANDS: [(f32, f32); 5] = [(70.0, 160.0), (200.0, 450.0), (600.0, 1100.0), (2500.0, 5500.0), (8000.0, 14000.0)];
/// Target per-octave level of a polished voice-over, relative to the 200-450 Hz band (dB).
const TARGET: [f32; 5] = [-4.0, 0.0, -2.5, -8.0, -15.0];

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct Report {
    pub analysis: Analysis,
    /// Measured per-octave band levels relative to the 200-450 Hz band (dB).
    pub bands: [f32; 5],
    /// Spread of speech levels (p90 - p10, dB): how uneven the voice is.
    pub dynamics_db: f32,
    pub speech_seconds: f32,
}

fn percentile(v: &mut [f32], p: f32) -> f32 {
    if v.is_empty() {
        return f32::NAN;
    }
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let i = ((v.len() - 1) as f32 * p).round() as usize;
    v[i]
}

fn rms_db(x: &[f32]) -> f32 {
    let s: f32 = x.iter().map(|v| v * v).sum();
    10.0 * (s / x.len().max(1) as f32 + 1e-12).log10()
}

/// Pitch by normalised autocorrelation (70-400 Hz). Returns None when unvoiced.
fn pitch(x: &[f32]) -> Option<f32> {
    let (min_lag, max_lag) = (120usize, 685usize);
    let n = x.len() - max_lag;
    let e0: f32 = x[..n].iter().map(|v| v * v).sum();
    let mut best = (0.0f32, 0usize);
    for lag in min_lag..=max_lag {
        let mut num = 0.0;
        let mut e1 = 0.0;
        for i in 0..n {
            num += x[i] * x[i + lag];
            e1 += x[i + lag] * x[i + lag];
        }
        let r = num / (e0 * e1 + 1e-12).sqrt();
        if r > best.0 {
            best = (r, lag);
        }
    }
    if best.0 > 0.6 {
        Some(48_000.0 / best.1 as f32)
    } else {
        None
    }
}

pub fn analyze(tl: &Timeline) -> Report {
    let total = tl.len();
    let mut rep = Report::default();
    if total < FRAME * 4 {
        return rep;
    }
    let mut hp = [Biquad::identity(); 2];
    hp[0].set_highpass(70.0, 0.5412);
    hp[1].set_highpass(70.0, 1.3066);
    let mut hf = [Biquad::identity(); 2];
    hf[0].set_highpass(5000.0, 0.707);
    hf[1].set_highpass(5000.0, 0.707);

    let mut raw_db = Vec::new();
    let mut clean_db = Vec::new();
    let mut hf_db = Vec::new();
    let mut peak = 0f32;
    // Keep the HPF'd clean signal of a subset of frames for pitch / spectrum.
    let mut frames: Vec<Vec<f32>> = Vec::new();
    let stride = (total / FRAME / 1500).max(1); // at most ~1500 frames kept

    let mut raw = vec![0f32; FRAME];
    let mut dry = vec![0f32; FRAME];
    let mut clean = vec![0f32; FRAME];
    let mut hist: Vec<f32> = Vec::new(); // previous frames for a 4096 window
    let mut pos = 0;
    let mut idx = 0usize;
    while pos + FRAME <= total {
        tl.render3(pos, Some(&mut raw), &mut dry, &mut clean);
        for v in &raw {
            peak = peak.max(v.abs());
        }
        let mut c = clean.clone();
        for v in c.iter_mut() {
            let y = hp[0].process(*v);
            *v = hp[1].process(y);
        }
        let h: Vec<f32> = c.iter().map(|&v| { let y = hf[0].process(v); hf[1].process(y) }).collect();
        raw_db.push(rms_db(&raw));
        clean_db.push(rms_db(&c));
        hf_db.push(rms_db(&h));
        hist.extend_from_slice(&c);
        if hist.len() > NFFT {
            hist.drain(..hist.len() - NFFT);
        }
        if idx % stride == 0 && hist.len() == NFFT {
            frames.push(hist.clone());
        }
        pos += FRAME;
        idx += 1;
    }

    let mut a = Analysis { peak_db: lin_to_db(peak), ..Analysis::default() };
    a.noise_db = percentile(&mut raw_db.clone(), 0.08);
    a.clean_noise_db = percentile(&mut clean_db.clone(), 0.08);
    let loudest = percentile(&mut clean_db.clone(), 0.98);
    let gate = (a.clean_noise_db + 15.0).max(loudest - 40.0);
    let mut speech: Vec<f32> = clean_db.iter().copied().filter(|&d| d > gate).collect();
    rep.speech_seconds = speech.len() as f32 * FRAME as f32 / 48_000.0;
    if speech.len() < 10 {
        rep.analysis = a;
        return rep;
    }
    a.speech_db = percentile(&mut speech, 0.5);
    rep.dynamics_db = percentile(&mut speech, 0.9) - percentile(&mut speech, 0.1);
    let mut sib: Vec<f32> = clean_db.iter().zip(&hf_db).filter(|(c, _)| **c > gate).map(|(_, h)| *h).collect();
    a.sib_db = percentile(&mut sib, 0.95);

    // Pitch + long-term spectrum on voiced frames.
    let fft = FftPlanner::<f32>::new().plan_fft_forward(NFFT);
    let win: Vec<f32> = (0..NFFT).map(|i| 0.5 - 0.5 * (2.0 * std::f32::consts::PI * i as f32 / NFFT as f32).cos()).collect();
    let mut power = vec![0f64; NFFT / 2];
    let mut f0s = Vec::new();
    let mut used = 0;
    let mut buf = vec![Complex32::new(0.0, 0.0); NFFT];
    for f in &frames {
        if rms_db(&f[NFFT - FRAME..]) <= gate {
            continue;
        }
        if f0s.len() < 400 {
            if let Some(p) = pitch(&f[NFFT - 2048..]) {
                f0s.push(p);
            }
        }
        for i in 0..NFFT {
            buf[i] = Complex32::new(f[i] * win[i], 0.0);
        }
        fft.process(&mut buf);
        for (k, p) in power.iter_mut().enumerate() {
            *p += buf[k].norm_sqr() as f64;
        }
        used += 1;
    }
    if !f0s.is_empty() {
        a.f0_hz = percentile(&mut f0s, 0.5);
    }
    if used > 0 {
        let hz = 48_000.0 / NFFT as f32;
        let mut lv = [0f32; 5];
        for (b, (lo, hi)) in BANDS.iter().enumerate() {
            let (k0, k1) = ((lo / hz) as usize, (hi / hz) as usize);
            let s: f64 = power[k0..k1].iter().sum();
            let octaves = (hi / lo).log2();
            lv[b] = 10.0 * ((s / octaves as f64) + 1e-20).log10() as f32;
        }
        let r = lv[1];
        for b in 0..5 {
            rep.bands[b] = lv[b] - r;
        }
    }
    rep.analysis = a;
    rep
}

/// Derive the "Auto" settings from the analysis (keeps the loudness target).
pub fn auto_params(rep: &Report, current: &Params) -> Params {
    let a = &rep.analysis;
    let mut p = Params {
        target_lufs: current.target_lufs,
        ceiling_db: current.ceiling_db,
        nr_db: current.nr_db,
        nr_sens: current.nr_sens,
        declick: current.declick,
        pro_db: current.pro_db,
        ..Params::default()
    };
    // High-pass just below the voice's fundamental.
    p.hpf_hz = if a.f0_hz > 0.0 { (a.f0_hz * 0.55).clamp(60.0, 100.0) } else { 80.0 };
    // Noise reduction scaled by the signal-to-noise ratio.
    let snr = a.speech_db - a.noise_db;
    p.denoise = (1.0 - (snr - 30.0) / 30.0 * 0.5).clamp(0.5, 1.0);
    // Breaths / room tone between phrases.
    p.breath_db = if snr < 35.0 { 12.0 } else { 8.0 };
    p.gate_rel_db = ((a.clean_noise_db + 10.0).max(a.speech_db - 34.0) - a.speech_db).clamp(-45.0, -20.0);
    // Tonal balance: partial correction toward the target curve.
    // Baseline "broadcast voice" polish, plus a zero-mean partial correction
    // of the measured balance toward the target curve.
    let base = [0.0, -1.5, -1.0, 1.5, 1.5];
    let mut c = [0f32; 5];
    if rep.speech_seconds > 2.0 {
        for b in 0..5 {
            c[b] = (TARGET[b] - rep.bands[b]).clamp(-12.0, 12.0);
        }
        let mean = c.iter().sum::<f32>() / 5.0;
        for v in c.iter_mut() {
            *v = (*v - mean) * 0.5;
        }
    }
    let lim = [(-6.0, 3.0), (-6.0, 1.0), (-5.0, 2.0), (-2.0, 5.0), (-2.0, 5.0)];
    let g: Vec<f32> = (0..5).map(|b| ((base[b] + c[b]) * 2.0).round() / 2.0).map(|v| v).collect();
    p.eq_low = g[0].clamp(lim[0].0, lim[0].1);
    p.eq_mud = g[1].clamp(lim[1].0, lim[1].1);
    p.eq_box = g[2].clamp(lim[2].0, lim[2].1);
    p.eq_presence = g[3].clamp(lim[3].0, lim[3].1);
    p.eq_air = g[4].clamp(lim[4].0, lim[4].1);
    // De-esser: stronger on sibilant voices.
    p.deess_db = if a.sib_db - a.speech_db > -14.0 { 7.0 } else { 4.5 };
    p.deess_rel_db = -2.0;
    // Compression: firmer on uneven voices.
    if rep.dynamics_db > 18.0 {
        p.comp_ratio = 3.5;
        p.comp_rel_db = -5.0;
    } else {
        p.comp_ratio = 3.0;
        p.comp_rel_db = -3.0;
    }
    p
}

/// Silent stretches (pauses) longer than `min_len` samples: list of [start, end).
/// A pause is where the denoised voice stays `rel_db` below the voice level.
pub fn find_silences(tl: &Timeline, a: &Analysis, min_len: usize, rel_db: f32) -> Vec<(usize, usize)> {
    const HOP: usize = 480;
    let thr = (a.speech_db + rel_db).max(a.clean_noise_db + 6.0);
    let mut raw = vec![0f32; 1 << 15];
    let mut clean = vec![0f32; 1 << 15];
    let mut out = Vec::new();
    let mut run_start: Option<usize> = None;
    let total = tl.len();
    let mut pos = 0;
    let mut hp = Biquad::identity();
    hp.set_highpass(80.0, 0.707);
    while pos < total {
        let n = tl.render(pos, &mut raw, &mut clean);
        for (i, ch) in clean[..n].chunks(HOP).enumerate() {
            let t = pos + i * HOP;
            let f: Vec<f32> = ch.iter().map(|&v| hp.process(v)).collect();
            let quiet = rms_db(&f) < thr;
            match (quiet, run_start) {
                (true, None) => run_start = Some(t),
                (false, Some(s)) => {
                    if t - s >= min_len {
                        out.push((s, t));
                    }
                    run_start = None;
                }
                _ => {}
            }
        }
        pos += n;
    }
    if let Some(s) = run_start {
        if total - s >= min_len {
            out.push((s, total));
        }
    }
    out
}

pub type SharedTimeline = Arc<Timeline>;
