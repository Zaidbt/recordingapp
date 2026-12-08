//! Building blocks: biquad filters, envelope followers, dynamics processors.
//! Everything runs at the engine's internal rate (48 kHz mono, f32).

pub const SR: f32 = 48_000.0;

#[inline]
pub fn db_to_lin(db: f32) -> f32 {
    10f32.powf(db / 20.0)
}

#[inline]
pub fn lin_to_db(x: f32) -> f32 {
    20.0 * (x.abs() + 1e-12).log10()
}

/// One-pole smoothing coefficient for a time constant in seconds.
#[inline]
pub fn time_coef(seconds: f32) -> f32 {
    if seconds <= 0.0 {
        0.0
    } else {
        (-1.0 / (seconds * SR)).exp()
    }
}

/// Transposed direct form II biquad (RBJ cookbook coefficients).
#[derive(Clone, Copy, Debug, Default)]
pub struct Biquad {
    b0: f32,
    b1: f32,
    b2: f32,
    a1: f32,
    a2: f32,
    z1: f32,
    z2: f32,
}

impl Biquad {
    pub fn identity() -> Self {
        Self { b0: 1.0, ..Default::default() }
    }

    fn set(&mut self, b0: f64, b1: f64, b2: f64, a0: f64, a1: f64, a2: f64) {
        self.b0 = (b0 / a0) as f32;
        self.b1 = (b1 / a0) as f32;
        self.b2 = (b2 / a0) as f32;
        self.a1 = (a1 / a0) as f32;
        self.a2 = (a2 / a0) as f32;
    }

    fn w0(f: f32) -> (f64, f64) {
        let w = 2.0 * std::f64::consts::PI * (f as f64).clamp(1.0, SR as f64 * 0.49) / SR as f64;
        (w.cos(), w.sin())
    }

    pub fn set_highpass(&mut self, f: f32, q: f32) {
        let (c, s) = Self::w0(f);
        let alpha = s / (2.0 * q as f64);
        self.set((1.0 + c) / 2.0, -(1.0 + c), (1.0 + c) / 2.0, 1.0 + alpha, -2.0 * c, 1.0 - alpha);
    }

    pub fn set_lowpass(&mut self, f: f32, q: f32) {
        let (c, s) = Self::w0(f);
        let alpha = s / (2.0 * q as f64);
        self.set((1.0 - c) / 2.0, 1.0 - c, (1.0 - c) / 2.0, 1.0 + alpha, -2.0 * c, 1.0 - alpha);
    }

    pub fn set_peaking(&mut self, f: f32, q: f32, gain_db: f32) {
        let (c, s) = Self::w0(f);
        let a = 10f64.powf(gain_db as f64 / 40.0);
        let alpha = s / (2.0 * q as f64);
        self.set(1.0 + alpha * a, -2.0 * c, 1.0 - alpha * a, 1.0 + alpha / a, -2.0 * c, 1.0 - alpha / a);
    }

    pub fn set_low_shelf(&mut self, f: f32, gain_db: f32) {
        let (c, s) = Self::w0(f);
        let a = 10f64.powf(gain_db as f64 / 40.0);
        let alpha = s / 2.0 * 2f64.sqrt(); // shelf slope S = 1
        let sa = 2.0 * a.sqrt() * alpha;
        self.set(
            a * ((a + 1.0) - (a - 1.0) * c + sa),
            2.0 * a * ((a - 1.0) - (a + 1.0) * c),
            a * ((a + 1.0) - (a - 1.0) * c - sa),
            (a + 1.0) + (a - 1.0) * c + sa,
            -2.0 * ((a - 1.0) + (a + 1.0) * c),
            (a + 1.0) + (a - 1.0) * c - sa,
        );
    }

    pub fn set_high_shelf(&mut self, f: f32, gain_db: f32) {
        let (c, s) = Self::w0(f);
        let a = 10f64.powf(gain_db as f64 / 40.0);
        let alpha = s / 2.0 * 2f64.sqrt();
        let sa = 2.0 * a.sqrt() * alpha;
        self.set(
            a * ((a + 1.0) + (a - 1.0) * c + sa),
            -2.0 * a * ((a - 1.0) + (a + 1.0) * c),
            a * ((a + 1.0) + (a - 1.0) * c - sa),
            (a + 1.0) - (a - 1.0) * c + sa,
            2.0 * ((a - 1.0) - (a + 1.0) * c),
            (a + 1.0) - (a - 1.0) * c - sa,
        );
    }

    #[inline]
    pub fn process(&mut self, x: f32) -> f32 {
        let y = self.b0 * x + self.z1;
        self.z1 = self.b1 * x - self.a1 * y + self.z2;
        self.z2 = self.b2 * x - self.a2 * y;
        y
    }

    pub fn reset(&mut self) {
        self.z1 = 0.0;
        self.z2 = 0.0;
    }
}

/// Downward expander: lowers noise, breaths and room tone between phrases
/// by up to `range_db`, never fully muting (sounds natural).
#[derive(Clone, Debug)]
pub struct Expander {
    env: f32,
    gain: f32,
    hold: usize,
    att: f32,
    rel: f32,
    g_open: f32,
    g_close: f32,
}

impl Default for Expander {
    fn default() -> Self {
        Self {
            env: 0.0,
            gain: 1.0,
            hold: 0,
            att: time_coef(0.002),
            rel: time_coef(0.060),
            g_open: time_coef(0.003),
            g_close: time_coef(0.080),
        }
    }
}

impl Expander {
    const HOLD: usize = (SR * 0.12) as usize;

    #[inline]
    pub fn process(&mut self, x: f32, threshold_db: f32, range_db: f32) -> f32 {
        if range_db <= 0.01 {
            return x;
        }
        let a = x.abs();
        let c = if a > self.env { self.att } else { self.rel };
        self.env = c * self.env + (1.0 - c) * a;
        let env_db = lin_to_db(self.env);
        let target_db = if env_db >= threshold_db {
            self.hold = Self::HOLD;
            0.0
        } else if self.hold > 0 {
            self.hold -= 1;
            0.0
        } else {
            ((env_db - threshold_db) * 2.0).max(-range_db)
        };
        let target = db_to_lin(target_db);
        let c = if target > self.gain { self.g_open } else { self.g_close };
        self.gain = c * self.gain + (1.0 - c) * target;
        x * self.gain
    }
}

/// Feed-forward RMS compressor with soft knee.
#[derive(Clone, Debug)]
pub struct Compressor {
    env: f32, // mean square
    att: f32,
    rel: f32,
    gr_db: f32,
    gr_att: f32,
    gr_rel: f32,
}

impl Default for Compressor {
    fn default() -> Self {
        Self {
            env: 0.0,
            att: time_coef(0.005),
            rel: time_coef(0.090),
            gr_db: 0.0,
            gr_att: time_coef(0.004),
            gr_rel: time_coef(0.150),
        }
    }
}

impl Compressor {
    /// Returns the gain reduction in dB (<= 0) to apply to the current sample.
    #[inline]
    pub fn gain_db(&mut self, x: f32, threshold_db: f32, ratio: f32, knee_db: f32) -> f32 {
        let p = x * x;
        let c = if p > self.env { self.att } else { self.rel };
        self.env = c * self.env + (1.0 - c) * p;
        let lvl = 10.0 * (self.env + 1e-12).log10();
        let over = lvl - threshold_db;
        let slope = 1.0 - 1.0 / ratio.max(1.0);
        let target = if 2.0 * over <= -knee_db {
            0.0
        } else if 2.0 * over >= knee_db {
            -over * slope
        } else {
            let k = over + knee_db / 2.0;
            -slope * k * k / (2.0 * knee_db)
        };
        let c = if target < self.gr_db { self.gr_att } else { self.gr_rel };
        self.gr_db = c * self.gr_db + (1.0 - c) * target;
        self.gr_db
    }
}

/// Fast peak compressor: tames syllable peaks so the limiter barely works.
#[derive(Clone, Debug)]
pub struct PeakComp {
    env: f32,
    att: f32,
    rel: f32,
}

impl Default for PeakComp {
    fn default() -> Self {
        Self { env: 0.0, att: time_coef(0.0004), rel: time_coef(0.040) }
    }
}

impl PeakComp {
    #[inline]
    pub fn gain_db(&mut self, x: f32, threshold_db: f32, ratio: f32) -> f32 {
        let a = x.abs();
        let c = if a > self.env { self.att } else { self.rel };
        self.env = c * self.env + (1.0 - c) * a;
        let over = lin_to_db(self.env) - threshold_db;
        if over <= 0.0 {
            0.0
        } else {
            -over * (1.0 - 1.0 / ratio)
        }
    }
}

/// Split-band de-esser: only the band above ~5 kHz is turned down when
/// sibilance ("s", "ch") exceeds the threshold. Transparent otherwise.
#[derive(Clone, Debug)]
pub struct DeEsser {
    split: Biquad,
    side: Biquad,
    side2: Biquad,
    env: f32,
    gain: f32,
    att: f32,
    rel: f32,
}

impl Default for DeEsser {
    fn default() -> Self {
        let mut split = Biquad::identity();
        split.set_lowpass(5200.0, 0.707);
        let mut side = Biquad::identity();
        side.set_highpass(4800.0, 0.707);
        let mut side2 = Biquad::identity();
        side2.set_highpass(4800.0, 0.707);
        Self { split, side, side2, env: 0.0, gain: 1.0, att: time_coef(0.0008), rel: time_coef(0.050) }
    }
}

impl DeEsser {
    #[inline]
    pub fn process(&mut self, x: f32, threshold_db: f32, max_reduction_db: f32) -> f32 {
        let low = self.split.process(x);
        let high = x - low;
        let s = self.side2.process(self.side.process(x)).abs();
        let c = if s > self.env { self.att } else { self.rel };
        self.env = c * self.env + (1.0 - c) * s;
        let over = lin_to_db(self.env) - threshold_db;
        let red = if max_reduction_db <= 0.01 || over <= 0.0 {
            0.0
        } else {
            (over * 0.75).min(max_reduction_db)
        };
        let target = db_to_lin(-red);
        let c = if target < self.gain { 0.6 } else { 0.9985 };
        self.gain = c * self.gain + (1.0 - c) * target;
        low + high * self.gain
    }
}

/// Look-ahead peak limiter (5 ms). Output never exceeds the ceiling.
/// The window minimum is tracked with a monotonic deque: O(1) per sample.
#[derive(Clone, Debug)]
pub struct Limiter {
    delay: Vec<f32>,
    pos: usize,
    n: u64,
    // (sample index, required gain) with increasing gains
    dq: std::collections::VecDeque<(u64, f32)>,
    gain: f32,
    att: f32,
    rel: f32,
}

impl Default for Limiter {
    fn default() -> Self {
        Self {
            delay: vec![0.0; Self::LATENCY],
            pos: 0,
            n: 0,
            dq: std::collections::VecDeque::with_capacity(Self::LATENCY + 2),
            gain: 1.0,
            att: time_coef(0.0012),
            rel: time_coef(0.080),
        }
    }
}

impl Limiter {
    pub const LATENCY: usize = (SR * 0.005) as usize;

    #[inline]
    pub fn process(&mut self, x: f32, ceiling: f32) -> f32 {
        let a = x.abs();
        let need = if a > ceiling { ceiling / a } else { 1.0 };
        let out = self.delay[self.pos];
        self.delay[self.pos] = x;
        self.pos = (self.pos + 1) % Self::LATENCY;
        while let Some(&(_, g)) = self.dq.back() {
            if g >= need {
                self.dq.pop_back();
            } else {
                break;
            }
        }
        self.dq.push_back((self.n, need));
        // Window = the outgoing sample (index n - LATENCY) up to the newest (n).
        let oldest = self.n.saturating_sub(Self::LATENCY as u64);
        while let Some(&(i, _)) = self.dq.front() {
            if i < oldest {
                self.dq.pop_front();
            } else {
                break;
            }
        }
        self.n += 1;
        let m = self.dq.front().map(|e| e.1).unwrap_or(1.0);
        let c = if m < self.gain { self.att } else { self.rel };
        self.gain = c * self.gain + (1.0 - c) * m;
        let out_need = if out.abs() > ceiling { ceiling / out.abs() } else { 1.0 };
        let g = self.gain.min(out_need);
        out * g
    }
}
