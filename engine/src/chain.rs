//! The voice processing chain.
//!
//! Noise-print reduction (noiseprint.rs) runs offline before this chain.
//!
//! Order: high-pass → noise reduction (mix of raw / AI-denoised) → expander
//! (breaths & room tone) → 5-band EQ → peak control → compressor → de-esser → loudness gain →
//! look-ahead limiter.
//!
//! Thresholds are stored *relative to the measured voice level* (see
//! [`Analysis`]), so the same settings work whatever the recording level.

use serde::{Deserialize, Serialize};

use crate::dsp::*;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Params {
    /// High-pass cut-off (Hz). Removes rumble, desk bumps, plosive thumps.
    pub hpf_hz: f32,
    /// AI noise reduction strength, 0..1.
    pub denoise: f32,
    /// Noise-print reduction: how far the learned room noise is lowered (dB, 0 = off).
    pub nr_db: f32,
    /// Noise-print sensitivity: how far above the noise level a sound must be
    /// to be kept (dB). Higher = removes more, but may eat soft voice.
    pub nr_sens: f32,
    /// Mouth-click removal sensitivity (0 = off, 1..10).
    pub declick: f32,
    /// "IA pro" (DeepFilterNet) noise removal limit (dB, 0 = off, 40 = max).
    pub pro_db: f32,
    /// How much breaths / room tone between phrases are lowered (dB, 0 = off).
    pub breath_db: f32,
    /// Expander threshold relative to the voice level (dB, negative).
    pub gate_rel_db: f32,
    /// EQ gains (dB): low shelf 110 Hz, mud 300 Hz, box 800 Hz, presence 4 kHz, air shelf 10 kHz.
    pub eq_low: f32,
    pub eq_mud: f32,
    pub eq_box: f32,
    pub eq_presence: f32,
    pub eq_air: f32,
    /// Maximum de-esser reduction (dB, 0 = off).
    pub deess_db: f32,
    /// De-esser threshold relative to the measured sibilance level (dB).
    pub deess_rel_db: f32,
    /// Compressor threshold relative to the voice level (dB, negative).
    pub comp_rel_db: f32,
    pub comp_ratio: f32,
    /// Peak control threshold relative to the voice level (dB above it).
    pub peak_rel_db: f32,
    /// Final loudness target (LUFS). YouTube ≈ -14, podcast ≈ -16.
    pub target_lufs: f32,
    /// Peak ceiling (dBFS).
    pub ceiling_db: f32,
}

impl Default for Params {
    fn default() -> Self {
        Self {
            hpf_hz: 80.0,
            denoise: 0.85,
            nr_db: 0.0,
            nr_sens: 6.0,
            declick: 5.0,
            pro_db: 0.0,
            breath_db: 8.0,
            gate_rel_db: -30.0,
            eq_low: 0.0,
            eq_mud: -2.0,
            eq_box: -1.0,
            eq_presence: 2.0,
            eq_air: 2.0,
            deess_db: 5.0,
            deess_rel_db: 0.0,
            comp_rel_db: -3.0,
            comp_ratio: 3.0,
            peak_rel_db: 9.0,
            target_lufs: -14.0,
            ceiling_db: -1.0,
        }
    }
}

/// What the automatic analysis measured on the recordings.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Analysis {
    /// Typical voice level (RMS dBFS of active speech frames, median).
    pub speech_db: f32,
    /// Background noise floor of the raw recording (dBFS).
    pub noise_db: f32,
    /// Noise floor after AI noise reduction (dBFS).
    pub clean_noise_db: f32,
    /// Typical level of sibilant peaks in the > 5 kHz band (dBFS).
    pub sib_db: f32,
    /// Median pitch of the voice (Hz), 0 if unknown.
    pub f0_hz: f32,
    /// Peak level of the raw recording (dBFS) — warns about clipping.
    pub peak_db: f32,
}

impl Default for Analysis {
    fn default() -> Self {
        Self { speech_db: -24.0, noise_db: -70.0, clean_noise_db: -80.0, sib_db: -40.0, f0_hz: 0.0, peak_db: -6.0 }
    }
}

pub const EQ_BANDS: [(f32, f32); 5] = [(110.0, 0.0), (300.0, 1.0), (800.0, 1.2), (4000.0, 0.9), (10000.0, 0.0)];

#[derive(Clone, Debug)]
pub struct Chain {
    hpf: [Biquad; 2],
    eq: [Biquad; 5],
    exp: Expander,
    comp: Compressor,
    peak: PeakComp,
    deess: DeEsser,
    lim: Limiter,
    p: Params,
    a: Analysis,
    gain: f32,
    ceiling: f32,
    pub bypass: bool,
    bypass_gain: f32,
}

impl Chain {
    pub fn new(p: &Params, a: &Analysis, gain_db: f32, bypass_gain_db: f32) -> Self {
        let mut c = Self {
            hpf: [Biquad::identity(); 2],
            eq: [Biquad::identity(); 5],
            exp: Expander::default(),
            comp: Compressor::default(),
            peak: PeakComp::default(),
            deess: DeEsser::default(),
            lim: Limiter::default(),
            p: p.clone(),
            a: a.clone(),
            gain: 1.0,
            ceiling: 1.0,
            bypass: false,
            bypass_gain: 1.0,
        };
        c.configure(p, a, gain_db, bypass_gain_db);
        c
    }

    /// Update settings without resetting the filter states (no clicks).
    pub fn configure(&mut self, p: &Params, a: &Analysis, gain_db: f32, bypass_gain_db: f32) {
        // 4th-order Butterworth high-pass (24 dB/oct).
        self.hpf[0].set_highpass(p.hpf_hz, 0.5412);
        self.hpf[1].set_highpass(p.hpf_hz, 1.3066);
        let gains = [p.eq_low, p.eq_mud, p.eq_box, p.eq_presence, p.eq_air];
        for (i, (f, q)) in EQ_BANDS.iter().enumerate() {
            match i {
                0 => self.eq[i].set_low_shelf(*f, gains[i]),
                4 => self.eq[i].set_high_shelf(*f, gains[i]),
                _ => self.eq[i].set_peaking(*f, *q, gains[i]),
            }
        }
        self.p = p.clone();
        self.a = a.clone();
        self.gain = db_to_lin(gain_db);
        self.bypass_gain = db_to_lin(bypass_gain_db);
        self.ceiling = db_to_lin(p.ceiling_db - 1.0); // margin for inter-sample (true) peaks
    }

    /// Output peak ceiling of the voice (dBFS).
    pub fn ceiling_db(&self) -> f32 {
        20.0 * self.ceiling.max(1e-6).log10()
    }

    /// Everything before the loudness gain + limiter.
    #[inline]
    pub fn process_pre(&mut self, raw: f32, clean: f32) -> f32 {
        let p = &self.p;
        let d = p.denoise.clamp(0.0, 1.0);
        let mut x = raw * (1.0 - d) + clean * d;
        x = self.hpf[0].process(x);
        x = self.hpf[1].process(x);
        let gate_thr = self.a.speech_db + p.gate_rel_db;
        x = self.exp.process(x, gate_thr, p.breath_db);
        for b in &mut self.eq {
            x = b.process(x);
        }
        // Peak control first (relative to the voice level), then the leveler.
        let pg = self.peak.gain_db(x, self.a.speech_db + p.peak_rel_db, 6.0);
        x *= db_to_lin(pg);
        let gr = self.comp.gain_db(x, self.a.speech_db + p.comp_rel_db, p.comp_ratio, 6.0);
        x *= db_to_lin(gr);
        self.deess.process(x, self.a.sib_db + p.deess_rel_db + gr + pg, p.deess_db)
    }

    #[inline]
    /// `orig` = untouched recording (for the A/B bypass), `dry` / `wet` = chain inputs.
    pub fn process(&mut self, orig: f32, dry: f32, wet: f32) -> f32 {
        if self.bypass {
            // Level-matched original, delayed like the limiter so A/B stays in sync.
            return self.lim.process(orig * self.bypass_gain, 1.0);
        }
        let x = self.process_pre(dry, wet) * self.gain;
        self.lim.process(x, self.ceiling)
    }
}
