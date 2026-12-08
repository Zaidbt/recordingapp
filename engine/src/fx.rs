//! Character / storytelling voice effects (telephone, walkie-talkie, old
//! radio, megaphone, through a wall, underwater, inner voice, cathedral,
//! robot, giant, goblin, ghost).
//!
//! Settings follow common sound-design practice: telephone = 300-3400 Hz
//! band (ITU narrow-band) with steep slopes, a 1-1.5 kHz "honk" and light
//! saturation applied after the EQ; walkie-talkie / megaphone = narrower,
//! harder-driven bands; muffled = low-pass ~500 Hz (underwater lower, with
//! a slow wobble); robot = ring modulation mixed with the dry voice;
//! creatures = pitch shift (formants follow, which makes them sound bigger
//! or smaller).
//!
//! Effects are applied offline to a range ("baked"), so reverbs and echoes
//! can ring past the end of the selection.

use serde::{Deserialize, Serialize};

use crate::dsp::Biquad;

const SR: f32 = 48_000.0;

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Effect {
    Telephone,
    WalkieTalkie,
    OldRadio,
    Megaphone,
    ThroughWall,
    Underwater,
    InnerVoice,
    Cathedral,
    Robot,
    Giant,
    Goblin,
    Ghost,
}

impl Effect {
    pub const ALL: [Effect; 12] = [
        Effect::Telephone,
        Effect::WalkieTalkie,
        Effect::OldRadio,
        Effect::Megaphone,
        Effect::ThroughWall,
        Effect::Underwater,
        Effect::InnerVoice,
        Effect::Cathedral,
        Effect::Robot,
        Effect::Giant,
        Effect::Goblin,
        Effect::Ghost,
    ];

    /// Samples the effect keeps sounding after the input ends.
    pub fn tail(self) -> usize {
        let s = match self {
            Effect::WalkieTalkie => 0.25, // squelch
            Effect::Megaphone => 0.6,
            Effect::ThroughWall => 0.4,
            Effect::InnerVoice => 1.2,
            Effect::Cathedral => 3.0,
            Effect::Ghost => 2.5,
            Effect::Underwater => 0.1,
            _ => 0.0,
        };
        (s * SR) as usize
    }
}

// ---------------------------------------------------------------- building blocks

/// Cascade of biquads (4th order = two 2nd-order sections).
struct Filters(Vec<Biquad>);

impl Filters {
    fn new() -> Self {
        Self(Vec::new())
    }
    fn hp(mut self, f: f32, order4: bool) -> Self {
        for q in if order4 { vec![0.5412, 1.3066] } else { vec![0.7071] } {
            let mut b = Biquad::identity();
            b.set_highpass(f, q);
            self.0.push(b);
        }
        self
    }
    fn lp(mut self, f: f32, order4: bool) -> Self {
        for q in if order4 { vec![0.5412, 1.3066] } else { vec![0.7071] } {
            let mut b = Biquad::identity();
            b.set_lowpass(f, q);
            self.0.push(b);
        }
        self
    }
    fn peak(mut self, f: f32, q: f32, db: f32) -> Self {
        let mut b = Biquad::identity();
        b.set_peaking(f, q, db);
        self.0.push(b);
        self
    }
    fn low_shelf(mut self, f: f32, db: f32) -> Self {
        let mut b = Biquad::identity();
        b.set_low_shelf(f, db);
        self.0.push(b);
        self
    }
    fn run(&mut self, x: &mut [f32]) {
        for v in x.iter_mut() {
            let mut y = *v;
            for b in self.0.iter_mut() {
                y = b.process(y);
            }
            *v = y;
        }
    }
}

/// Soft saturation: the peak is driven `drive_db` into a tanh curve and the
/// result scaled back so the peak keeps its level. `mix` 0-1 (wet/dry).
fn saturate(x: &mut [f32], drive_db: f32, mix: f32) {
    let peak = x.iter().fold(0f32, |m, v| m.max(v.abs()));
    if peak < 1e-6 {
        return;
    }
    let d = 10f32.powf(drive_db / 20.0) / peak;
    let k = peak / (d * peak).tanh();
    for v in x.iter_mut() {
        let s = (*v * d).tanh() * k;
        *v = *v * (1.0 - mix) + s * mix;
    }
}

struct Rng(u32);
impl Rng {
    fn next(&mut self) -> f32 {
        self.0 = self.0.wrapping_mul(1664525).wrapping_add(1013904223);
        (self.0 >> 9) as f32 / (1u32 << 23) as f32 * 2.0 - 1.0
    }
}

/// Classic Schroeder/Moorer reverb (Freeverb tunings rescaled to 48 kHz).
struct Reverb {
    combs: Vec<(Vec<f32>, usize, f32)>, // buffer, index, filter state
    allpass: Vec<(Vec<f32>, usize)>,
    feedback: f32,
    damp: f32,
    predelay: Vec<f32>,
    pd_i: usize,
}

impl Reverb {
    /// `size` 0-1 (decay), `damp` 0-1 (darker), `predelay_ms`.
    fn new(size: f32, damp: f32, predelay_ms: f32, spread: f32) -> Self {
        let k = SR / 44_100.0 * spread;
        let combs = [1116, 1188, 1277, 1356, 1422, 1491, 1557, 1617]
            .iter()
            .map(|&n| (vec![0f32; ((n as f32 * k) as usize).max(1)], 0, 0f32))
            .collect();
        let allpass = [556, 441, 341, 225].iter().map(|&n| (vec![0f32; ((n as f32 * k) as usize).max(1)], 0)).collect();
        Self {
            combs,
            allpass,
            feedback: 0.7 + 0.28 * size,
            damp: 0.2 + 0.6 * damp,
            predelay: vec![0f32; ((predelay_ms / 1000.0 * SR) as usize).max(1)],
            pd_i: 0,
        }
    }

    fn process(&mut self, x: f32) -> f32 {
        let inp = self.predelay[self.pd_i];
        self.predelay[self.pd_i] = x;
        self.pd_i = (self.pd_i + 1) % self.predelay.len();
        let inp = inp * 0.015;
        let mut out = 0f32;
        for (buf, i, st) in self.combs.iter_mut() {
            let y = buf[*i];
            *st = y * (1.0 - self.damp) + *st * self.damp;
            buf[*i] = inp + *st * self.feedback;
            *i = (*i + 1) % buf.len();
            out += y;
        }
        for (buf, i) in self.allpass.iter_mut() {
            let b = buf[*i];
            buf[*i] = out + b * 0.5;
            out = b - out;
            *i = (*i + 1) % buf.len();
        }
        out
    }
}

/// Mix a reverb into `x` (wet level relative to dry, `wet` 0-1).
fn reverb(x: &mut [f32], size: f32, damp: f32, predelay_ms: f32, wet: f32, dry: f32) {
    let mut r = Reverb::new(size, damp, predelay_ms, 1.0);
    // Normalise the wet level to the dry level (reverb gain depends on size).
    let wet_sig: Vec<f32> = x.iter().map(|&v| r.process(v)).collect();
    let e_d: f32 = x.iter().map(|v| v * v).sum::<f32>().max(1e-12);
    let e_w: f32 = wet_sig.iter().map(|v| v * v).sum::<f32>().max(1e-12);
    let g = (e_d / e_w).sqrt() * wet;
    for (v, w) in x.iter_mut().zip(wet_sig) {
        *v = *v * dry + w * g;
    }
}

/// Feedback echo.
fn echo(x: &mut [f32], delay_ms: f32, feedback: f32, mix: f32, lp_hz: f32) {
    let n = (delay_ms / 1000.0 * SR) as usize;
    let mut buf = vec![0f32; n.max(1)];
    let mut i = 0;
    let mut lp = Biquad::identity();
    lp.set_lowpass(lp_hz, 0.7071);
    for v in x.iter_mut() {
        let d = buf[i];
        buf[i] = lp.process(*v + d * feedback);
        i = (i + 1) % buf.len();
        *v += d * mix;
    }
}

/// Modulated delay (vibrato when mix = 1, chorus when mixed with dry).
fn modulated_delay(x: &mut [f32], base_ms: f32, depth_ms: f32, rate_hz: f32, mix: f32) {
    let max = ((base_ms + depth_ms) / 1000.0 * SR) as usize + 4;
    let mut buf = vec![0f32; max + 1];
    let mut w = 0usize;
    for (n, v) in x.iter_mut().enumerate() {
        buf[w] = *v;
        let t = n as f32 / SR;
        let d = (base_ms + depth_ms * (2.0 * std::f32::consts::PI * rate_hz * t).sin()) / 1000.0 * SR;
        let pos = w as f32 - d;
        let pos = if pos < 0.0 { pos + buf.len() as f32 } else { pos };
        let i0 = pos.floor() as usize % buf.len();
        let i1 = (i0 + 1) % buf.len();
        let f = pos - pos.floor();
        let y = buf[i0] * (1.0 - f) + buf[i1] * f;
        *v = *v * (1.0 - mix) + y * mix;
        w = (w + 1) % buf.len();
    }
}

/// Pitch shift by `semitones`, keeping the duration (WSOLA time-stretch,
/// then resampling). Formants move with the pitch.
pub fn pitch_shift(x: &[f32], semitones: f32) -> Vec<f32> {
    let ratio = 2f32.powf(semitones / 12.0);
    let stretched = wsola(x, ratio);
    // Resample by `ratio` (read faster/slower) back to the original length.
    let n = x.len();
    (0..n)
        .map(|i| {
            let p = i as f32 * ratio;
            let i0 = p.floor() as usize;
            let f = p - i0 as f32;
            let g = |k: usize| stretched.get(k).copied().unwrap_or(0.0);
            // Cubic (Catmull-Rom) interpolation.
            let (y0, y1, y2, y3) = (g(i0.wrapping_sub(1).min(i0)), g(i0), g(i0 + 1), g(i0 + 2));
            let c1 = 0.5 * (y2 - y0);
            let c2 = y0 - 2.5 * y1 + 2.0 * y2 - 0.5 * y3;
            let c3 = 0.5 * (y3 - y0) + 1.5 * (y1 - y2);
            ((c3 * f + c2) * f + c1) * f + y1
        })
        .collect()
}

/// Time-stretch by `factor` (> 1 = longer) without changing the pitch.
fn wsola(x: &[f32], factor: f32) -> Vec<f32> {
    const W: usize = 1920; // 40 ms
    const HOP_OUT: usize = W / 2;
    const TOL: usize = 480; // ±10 ms search
    let hop_in = HOP_OUT as f32 / factor;
    let win: Vec<f32> = (0..W).map(|i| (std::f32::consts::PI * (i as f32 + 0.5) / W as f32).sin().powi(2)).collect();
    let out_len = (x.len() as f32 * factor) as usize + W;
    let mut out = vec![0f32; out_len + W];
    let get = |i: isize| if i >= 0 && (i as usize) < x.len() { x[i as usize] } else { 0.0 };
    let mut prev_start: isize = 0;
    let mut k = 0usize;
    loop {
        let o = k * HOP_OUT;
        if o >= out_len {
            break;
        }
        let nominal = (k as f32 * hop_in) as isize;
        // Best match to the natural continuation of the previous frame.
        let start = if k == 0 {
            0
        } else {
            let target = prev_start + HOP_OUT as isize;
            let mut best = (f32::MIN, nominal);
            let step = 4;
            let mut d = -(TOL as isize);
            while d <= TOL as isize {
                let s = nominal + d;
                let mut c = 0f32;
                for j in (0..HOP_OUT).step_by(4) {
                    c += get(s + j as isize) * get(target + j as isize);
                }
                if c > best.0 {
                    best = (c, s);
                }
                d += step;
            }
            best.1
        };
        for j in 0..W {
            out[o + j] += get(start + j as isize) * win[j];
        }
        prev_start = start;
        k += 1;
    }
    out
}

fn rms(x: &[f32]) -> f32 {
    (x.iter().map(|v| v * v).sum::<f32>() / x.len().max(1) as f32).sqrt()
}

// ---------------------------------------------------------------- effects

/// Apply `fx` to `x` (the selection followed by `fx.tail()` zeros, which
/// receive the reverb / echo tail). Loudness of the voice is preserved.
pub fn apply(fx: Effect, x: &mut [f32], voice_len: usize) {
    let in_rms = rms(&x[..voice_len.min(x.len())]);
    let mut rng = Rng(0x2545F491);
    match fx {
        Effect::Telephone => {
            Filters::new().hp(300.0, true).lp(3400.0, true).peak(1300.0, 1.0, 4.0).run(x);
            saturate(x, 6.0, 0.35);
            Filters::new().hp(300.0, false).lp(3400.0, true).run(x);
        }
        Effect::WalkieTalkie => {
            Filters::new().hp(500.0, true).lp(2800.0, true).peak(1800.0, 1.2, 6.0).run(x);
            saturate(x, 14.0, 0.8);
            Filters::new().hp(500.0, false).lp(3000.0, true).run(x);
            // Faint carrier hiss while talking, and a squelch burst at release.
            let lvl = rms(&x[..voice_len.min(x.len())]) * 0.06;
            let mut f = Filters::new().hp(800.0, false).lp(3500.0, false);
            let mut n: Vec<f32> = (0..x.len()).map(|_| rng.next() * lvl).collect();
            let sq = (0.18 * SR) as usize;
            for (i, v) in n.iter_mut().enumerate() {
                if i >= voice_len {
                    let t = (i - voice_len) as f32 / sq as f32;
                    *v = if t < 1.0 { *v / 0.06 * 0.35 * (1.0 - t).powi(2) } else { 0.0 };
                }
            }
            f.run(&mut n);
            for (v, a) in x.iter_mut().zip(n) {
                *v += a;
            }
        }
        Effect::OldRadio => {
            Filters::new().hp(350.0, true).lp(3800.0, false).peak(1000.0, 0.9, 4.0).run(x);
            saturate(x, 9.0, 0.6);
            // Gentle crackle: sparse soft clicks, filtered.
            let lvl = rms(&x[..voice_len.min(x.len())]) * 0.5;
            let mut c = vec![0f32; x.len()];
            for v in c.iter_mut() {
                if rng.next() > 0.9993 {
                    *v = rng.next() * lvl;
                }
            }
            Filters::new().hp(1000.0, false).lp(5000.0, false).run(&mut c);
            for (v, a) in x.iter_mut().zip(c) {
                *v += a;
            }
        }
        Effect::Megaphone => {
            Filters::new().hp(600.0, true).lp(4500.0, true).peak(2000.0, 1.5, 8.0).run(x);
            saturate(x, 16.0, 0.85);
            Filters::new().hp(500.0, false).lp(5000.0, false).run(x);
            // Outdoors: a slap echo off the buildings.
            echo(x, 140.0, 0.3, 0.3, 3000.0);
        }
        Effect::ThroughWall => {
            Filters::new().hp(80.0, false).lp(500.0, true).run(x);
            reverb(x, 0.3, 0.7, 5.0, 0.25, 1.0);
        }
        Effect::Underwater => {
            Filters::new().lp(450.0, true).low_shelf(150.0, 3.0).run(x);
            modulated_delay(x, 6.0, 2.5, 1.3, 1.0);
        }
        Effect::InnerVoice => {
            Filters::new().hp(150.0, false).lp(9000.0, false).peak(3000.0, 1.0, -2.0).run(x);
            modulated_delay(x, 12.0, 1.0, 0.4, 0.25);
            reverb(x, 0.55, 0.4, 30.0, 0.35, 1.0);
        }
        Effect::Cathedral => {
            Filters::new().hp(100.0, false).run(x);
            reverb(x, 0.95, 0.35, 45.0, 0.55, 0.85);
        }
        Effect::Robot => {
            let dry: Vec<f32> = x.to_vec();
            for (i, v) in x.iter_mut().enumerate() {
                *v *= (2.0 * std::f32::consts::PI * 55.0 * i as f32 / SR).sin();
            }
            // Metallic comb (short feedback echo).
            echo(x, 7.0, 0.55, 0.6, 9000.0);
            for (v, d) in x.iter_mut().zip(dry) {
                *v = 0.7 * *v + 0.4 * d;
            }
            Filters::new().hp(150.0, false).run(x);
        }
        Effect::Giant => {
            let y = pitch_shift(x, -6.0);
            x.copy_from_slice(&y);
            Filters::new().low_shelf(180.0, 4.0).hp(40.0, false).run(x);
            reverb(x, 0.4, 0.5, 10.0, 0.12, 1.0);
        }
        Effect::Goblin => {
            let y = pitch_shift(x, 5.0);
            x.copy_from_slice(&y);
            Filters::new().hp(150.0, false).run(x);
        }
        Effect::Ghost => {
            let y = pitch_shift(x, -2.0);
            x.copy_from_slice(&y);
            Filters::new().hp(200.0, false).run(x);
            modulated_delay(x, 4.0, 2.0, 0.25, 0.5);
            reverb(x, 0.9, 0.5, 60.0, 0.7, 0.75);
        }
    }
    // Same loudness as the original voice (±12 dB max).
    let out_rms = rms(&x[..voice_len.min(x.len())]);
    if in_rms > 1e-6 && out_rms > 1e-6 {
        let g = (in_rms / out_rms).clamp(0.25, 4.0);
        x.iter_mut().for_each(|v| *v *= g);
    }
    // Never clip.
    let peak = x.iter().fold(0f32, |m, v| m.max(v.abs()));
    if peak > 0.98 {
        let g = 0.98 / peak;
        x.iter_mut().for_each(|v| *v *= g);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn freq(x: &[f32]) -> f32 {
        // Count rising zero crossings in the steady middle part.
        let m = &x[x.len() / 4..x.len() * 3 / 4];
        let n = m.windows(2).filter(|w| w[0] <= 0.0 && w[1] > 0.0).count();
        n as f32 / (m.len() as f32 / SR)
    }

    #[test]
    fn pitch_shift_hits_the_right_note_and_keeps_length() {
        let x: Vec<f32> = (0..48_000 * 2).map(|i| (2.0 * std::f32::consts::PI * 200.0 * i as f32 / SR).sin() * 0.5).collect();
        for (st, want) in [(5.0f32, 200.0 * 2f32.powf(5.0 / 12.0)), (-6.0, 200.0 * 2f32.powf(-0.5)), (-2.0, 200.0 * 2f32.powf(-2.0 / 12.0))] {
            let y = pitch_shift(&x, st);
            assert_eq!(y.len(), x.len());
            let f = freq(&y);
            assert!((f / want - 1.0).abs() < 0.02, "{st} st: {f:.1} Hz, want {want:.1}");
        }
    }

    #[test]
    fn every_effect_is_finite_and_keeps_level() {
        let mut seed = Rng(7);
        let n = 48_000;
        for fx in Effect::ALL {
            // Voice-like: 150 Hz with harmonics up to 6 kHz.
            let mut x: Vec<f32> = (0..n)
                .map(|i| (1..40).map(|h| 0.1 / h as f32 * (2.0 * std::f32::consts::PI * 150.0 * h as f32 * i as f32 / SR).sin()).sum::<f32>() + 0.01 * seed.next())
                .collect();
            let r0 = rms(&x);
            x.resize(n + fx.tail(), 0.0);
            apply(fx, &mut x, n);
            assert!(x.iter().all(|v| v.is_finite() && v.abs() <= 0.99), "{fx:?}");
            let r1 = rms(&x[..n]);
            assert!((20.0 * (r1 / r0).log10()).abs() < 1.0, "{fx:?} level changed");
        }
    }
}
