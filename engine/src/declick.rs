//! Mouth-click removal ("de-click"), in the spirit of CEDAR / Godsill & Rayner
//! (autoregressive model-based restoration) and iZotope's Mouth De-click:
//!
//! 1. Detection: an AR model (order 24) predicts each sample of the
//!    high-passed voice from the previous ones. A click is a burst the model
//!    cannot predict: a prediction error far above the local error level.
//! 2. Voice protection, so speech is never "repaired":
//!    - the glottal pulses of a voiced sound also give prediction errors, but
//!      they repeat every pitch period: a peak that has a twin one period
//!      before or after is voice, not a click;
//!    - plosives ("t", "k", "p") are a burst right after a closure (silence)
//!      followed by sustained sound: kept;
//!    - only short events (<= 4 ms) count.
//! 3. Repair: least-squares AR interpolation (LSAR, Janssen et al.): the
//!    damaged samples are re-computed as the most likely continuation of the
//!    audio on both sides, so the waveform stays natural.
//!
//! `sensitivity` 0..10 (0 = off). Clicks found on the original recording are
//! repaired at the same places on both signals (original and AI-denoised).

use crate::dsp::{Biquad, SR};

const ORDER: usize = 24;
const BLOCK: usize = 2048;
/// Longest click (samples): 4 ms.
const MAX_LEN: usize = (SR as usize) * 4 / 1000;

/// A damaged span [start, end) of the recording.
pub type Click = (usize, usize);

/// Levinson-Durbin on autocorrelation `r` (len >= p+1). Returns the
/// prediction-error filter c[0..=p] with c[0] = 1 (e[n] = sum c[k] x[n-k]).
fn levinson(r: &[f64], p: usize) -> Vec<f64> {
    let mut a = vec![0f64; p + 1];
    a[0] = 1.0;
    let mut err = r[0].max(1e-20);
    for i in 1..=p {
        let mut acc = r[i];
        for j in 1..i {
            acc += a[j] * r[i - j];
        }
        let k = -acc / err;
        let prev = a.clone();
        for j in 1..i {
            a[j] = prev[j] + k * prev[i - j];
        }
        a[i] = k;
        err *= 1.0 - k * k;
        if err <= 1e-20 {
            break;
        }
    }
    a
}

fn autocorr(x: &[f32], p: usize, r: &mut [f64]) {
    let n = x.len();
    for lag in 0..=p {
        let mut s = 0f64;
        for i in lag..n {
            s += x[i] as f64 * x[i - lag] as f64;
        }
        r[lag] += s;
    }
}

fn hann_windowed(x: &[f32]) -> Vec<f32> {
    let n = x.len().max(2);
    x.iter()
        .enumerate()
        .map(|(i, v)| v * (0.5 - 0.5 * (2.0 * std::f32::consts::PI * i as f32 / (n - 1) as f32).cos()))
        .collect()
}

fn mean_sq(x: &[f32]) -> f32 {
    if x.is_empty() {
        return 0.0;
    }
    x.iter().map(|v| v * v).sum::<f32>() / x.len() as f32
}

fn db(p: f32) -> f32 {
    10.0 * (p + 1e-20).log10()
}

/// Detection threshold (x local error level) for a sensitivity 1..10.
fn threshold(sensitivity: f32) -> f32 {
    let s = sensitivity.clamp(1.0, 10.0);
    // 1 -> 14x (only huge clicks), 5 -> 9x, 10 -> 5x (Godsill & Rayner: 4-8).
    14.0 - (s - 1.0)
}

/// `detect` on a long recording, 10 s at a time (memory stays small).
pub fn detect_long(x: &[f32], sensitivity: f32) -> Vec<Click> {
    const CHUNK: usize = SR as usize * 10;
    const PAD: usize = SR as usize;
    if x.len() <= CHUNK + 2 * PAD {
        return detect(x, sensitivity);
    }
    let mut out: Vec<Click> = Vec::new();
    let mut s = 0;
    while s < x.len() {
        let a = s.saturating_sub(PAD);
        let b = (s + CHUNK + PAD).min(x.len());
        for (ca, cb) in detect(&x[a..b], sensitivity) {
            let (ca, cb) = (ca + a, cb + a);
            if ca >= s && ca < s + CHUNK {
                match out.last_mut() {
                    Some(l) if ca <= l.1 => l.1 = l.1.max(cb),
                    _ => out.push((ca, cb)),
                }
            }
        }
        s += CHUNK;
    }
    out
}

/// Find the mouth clicks of `x` (48 kHz mono).
pub fn detect(x: &[f32], sensitivity: f32) -> Vec<Click> {
    detect_with(x, sensitivity, true, 0, x.len())
}

/// Manual repair: the user selected [a, b) around a click. Everything that
/// sticks out of the AR prediction there is a click (no voice protections,
/// highest sensitivity); if nothing does, the biggest error peak is it.
pub fn find_manual(x: &[f32], a: usize, b: usize) -> Vec<Click> {
    let b = b.min(x.len());
    if b <= a || x.len() < 4 * BLOCK {
        return vec![];
    }
    if b - a <= 720 {
        return vec![(a, b)]; // a tight selection (<= 15 ms) is the click
    }
    let found = detect_with(x, 10.0, false, a, b);
    if !found.is_empty() {
        return found;
    }
    let (_, e) = hp_error(x);
    let peak = (a..b).max_by(|&i, &j| e[i].abs().partial_cmp(&e[j].abs()).unwrap()).unwrap_or(a);
    vec![(peak.saturating_sub(72).max(a), (peak + 144).min(b))]
}

/// High-passed signal and its block-wise AR prediction error.
fn hp_error(x: &[f32]) -> (Vec<f32>, Vec<f32>) {
    let (mut h1, mut h2) = (Biquad::identity(), Biquad::identity());
    h1.set_highpass(1200.0, 0.54);
    h2.set_highpass(1200.0, 1.31);
    let xh: Vec<f32> = x.iter().map(|&v| h2.process(h1.process(v))).collect();
    let n = xh.len();
    let mut e = vec![0f32; n];
    let mut r = vec![0f64; ORDER + 1];
    let mut s = 0;
    while s < n {
        let a0 = s.saturating_sub(BLOCK / 2);
        let b0 = (s + BLOCK + BLOCK / 2).min(n);
        r.iter_mut().for_each(|v| *v = 0.0);
        autocorr(&hann_windowed(&xh[a0..b0]), ORDER, &mut r);
        r[0] *= 1.0 + 1e-4;
        let c = levinson(&r, ORDER);
        for i in s.max(ORDER)..(s + BLOCK).min(n) {
            let mut acc = 0f64;
            for (k, ck) in c.iter().enumerate() {
                acc += ck * xh[i - k] as f64;
            }
            e[i] = acc as f32;
        }
        s += BLOCK;
    }
    (xh, e)
}

fn detect_with(x: &[f32], sensitivity: f32, protect: bool, lo: usize, hi: usize) -> Vec<Click> {
    if sensitivity <= 0.0 || x.len() < 4 * BLOCK {
        return vec![];
    }
    let k_thr = threshold(sensitivity);
    // Mouth clicks live in the mids / highs; the voice's body does not.
    let (xh, e) = hp_error(x);
    let n = xh.len();
    // Local error level: median |e| of 256-sample cells, then the median of
    // the cells within +/- 24 ms (robust: a click does not raise it).
    const CELL: usize = 256;
    let cells: Vec<f32> = e
        .chunks(CELL)
        .map(|c| {
            let mut v: Vec<f32> = c.iter().map(|x| x.abs()).collect();
            let m = v.len() / 2;
            v.select_nth_unstable_by(m, |a, b| a.partial_cmp(b).unwrap());
            v[m]
        })
        .collect();
    let level: Vec<f32> = (0..cells.len())
        .map(|i| {
            let lo = i.saturating_sub(4);
            let hi = (i + 5).min(cells.len());
            let mut v = cells[lo..hi].to_vec();
            let m = v.len() / 2;
            v.select_nth_unstable_by(m, |a, b| a.partial_cmp(b).unwrap());
            v[m] * 1.4826 + 1e-7
        })
        .collect();
    // Room floor of the error (quietest cells): never flag noise-level wiggles.
    let mut sorted = cells.clone();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let floor = sorted[sorted.len() / 10] * 1.4826 * 3.0 + 1e-7;

    // Candidates, grouped into events.
    let mut events: Vec<(usize, usize, f32)> = Vec::new(); // start, end, peak ratio
    for i in lo..hi.min(n) {
        let thr = k_thr * level[i / CELL].max(floor);
        let a = e[i].abs();
        if a > thr {
            match events.last_mut() {
                Some(ev) if i <= ev.1 + 48 => {
                    ev.1 = i + 1;
                    ev.2 = ev.2.max(a / thr);
                }
                _ => events.push((i, i + 1, a / thr)),
            }
        }
    }

    let mut out: Vec<Click> = Vec::new();
    for (a, b, _) in events {
        if b - a > if protect { MAX_LEN } else { 2 * MAX_LEN } {
            continue; // a long burst is a sound (fricative, laugh), not a click
        }
        if protect && (is_periodic(x, &e, a, b) || is_plosive(x, &xh, a, b)) {
            continue;
        }
        // Widen: the click's own ringing (iZotope "click widening").
        let s = a.saturating_sub(24).max(lo);
        let t = (b + 72).min(n).min(hi.max(lo + 1));
        match out.last_mut() {
            Some(last) if s <= last.1 => last.1 = t,
            _ => out.push((s, t)),
        }
    }
    out
}

/// Voiced sound: the error peak at [a, b) has a twin one pitch period away.
fn is_periodic(x: &[f32], e: &[f32], a: usize, b: usize) -> bool {
    let n = x.len();
    let c = (a + b) / 2;
    let w = 1440; // 30 ms analysis window
    if c < w || c + w >= n {
        return false;
    }
    let seg = &x[c - w / 2..c + w / 2];
    let e0: f64 = seg.iter().map(|v| (*v as f64) * (*v as f64)).sum();
    if e0 <= 0.0 {
        return false;
    }
    // Pitch: best normalised autocorrelation for 60-400 Hz.
    let (mut best, mut lag) = (0f64, 0usize);
    for l in (120..=800).step_by(2) {
        let mut s = 0f64;
        let mut ea = 0f64;
        let mut eb = 0f64;
        for i in 0..w - l {
            s += seg[i] as f64 * seg[i + l] as f64;
            ea += (seg[i] as f64).powi(2);
            eb += (seg[i + l] as f64).powi(2);
        }
        let r = s / (ea * eb).sqrt().max(1e-20);
        if r > best {
            best = r;
            lag = l;
        }
    }
    if best < 0.45 {
        return false; // not voiced
    }
    let peak = e[a..b].iter().fold(0f32, |m, v| m.max(v.abs()));
    for dir in [-1i64, 1] {
        let ctr = c as i64 + dir * lag as i64;
        let lo = (ctr - 30).max(0) as usize;
        let hi = ((ctr + 30) as usize).min(n);
        let twin = e[lo..hi].iter().fold(0f32, |m, v| m.max(v.abs()));
        if twin > 0.4 * peak {
            return true;
        }
    }
    false
}

/// Plosive release ("t", "k", "p", "b", "d"): a closure right before (quiet
/// in the high band `xh`, even if the voice still hums below), then either
/// sustained noise (aspiration / "s") or the vowel starting (full band `x`).
fn is_plosive(x: &[f32], xh: &[f32], a: usize, b: usize) -> bool {
    let n = x.len();
    let ms = SR as usize / 1000;
    if a < 30 * ms || b + 40 * ms >= n {
        return false;
    }
    if aspirated(xh, a, b) {
        return true;
    }
    let before = db(mean_sq(&x[a - 25 * ms..a - 2 * ms]));
    let after = db(mean_sq(&x[b + 3 * ms..b + 40 * ms]));
    let hb = db(mean_sq(&xh[a - 25 * ms..a - 2 * ms]));
    let hburst = db(mean_sq(&xh[a..b]));
    // Voiced release: the vowel starts right after a closure.
    after > before + 10.0 && hburst > hb + 8.0
}

fn aspirated(x: &[f32], a: usize, b: usize) -> bool {
    let n = x.len();
    let ms = SR as usize / 1000;
    if a < 30 * ms || b + 40 * ms >= n {
        return false;
    }
    let before = db(mean_sq(&x[a - 25 * ms..a - 2 * ms]));
    let after = db(mean_sq(&x[b + 3 * ms..b + 25 * ms]));
    let late = db(mean_sq(&x[b + 15 * ms..b + 40 * ms]));
    let burst = db(mean_sq(&x[a..b]));
    // The noise after the burst stays (a click decays to the room in a few
    // ms) and is well above what came before (the closure).
    after > before + 8.0 && late > before + 6.0 && after > burst - 24.0
}

/// Least-squares AR interpolation of x[a..b) from its surroundings.
pub fn repair(x: &mut [f32], clicks: &[Click]) {
    for &(a, b) in clicks {
        repair_one(x, a, b);
    }
}

fn repair_one(x: &mut [f32], a: usize, b: usize) {
    let n = x.len();
    let p = 32usize;
    let ctx = 1024usize;
    if b <= a || a < p + 8 || b + p + 8 > n {
        return;
    }
    let m = b - a;
    // AR model from both sides (excluding the click).
    let mut r = vec![0f64; p + 1];
    let la = a.saturating_sub(ctx);
    let rb = (b + ctx).min(n);
    autocorr(&hann_windowed(&x[la..a]), p, &mut r);
    autocorr(&hann_windowed(&x[b..rb]), p, &mut r);
    r[0] *= 1.0 + 1e-3;
    let c = levinson(&r, p);
    // Normal equations: (A_u^T A_u) x_u = -A_u^T A_k x_k, with rows
    // e[t] = sum_k c[k] x[t-k] for every t touching an unknown (a..b+p).
    // A_u^T A_u is Toeplitz: R(d) = sum_k c[k] c[k+d].
    let rc: Vec<f64> = (0..m).map(|d| if d > p { 0.0 } else { (0..=p - d).map(|k| c[k] * c[k + d]).sum() }).collect();
    let mut mat = vec![0f64; m * m];
    for i in 0..m {
        for j in 0..m {
            mat[i * m + j] = rc[i.abs_diff(j)];
        }
    }
    // e_known[t]: the known part of each row.
    let mut rhs = vec![0f64; m];
    for t in a..b + p {
        let mut ek = 0f64;
        for (k, ck) in c.iter().enumerate() {
            let idx = t - k;
            if idx < a || idx >= b {
                ek += ck * x[idx] as f64;
            }
        }
        for (k, ck) in c.iter().enumerate() {
            let idx = t as i64 - k as i64;
            if idx >= a as i64 && idx < b as i64 {
                rhs[idx as usize - a] -= ck * ek;
            }
        }
    }
    // Cholesky solve (the matrix is symmetric positive definite).
    if !cholesky_solve(&mut mat, &mut rhs, m) {
        return;
    }
    for i in 0..m {
        let v = rhs[i] as f32;
        if v.is_finite() {
            x[a + i] = v.clamp(-1.0, 1.0);
        }
    }
}

fn cholesky_solve(mat: &mut [f64], rhs: &mut [f64], m: usize) -> bool {
    for j in 0..m {
        let mut d = mat[j * m + j];
        for k in 0..j {
            d -= mat[j * m + k] * mat[j * m + k];
        }
        if d <= 1e-18 {
            return false;
        }
        let d = d.sqrt();
        mat[j * m + j] = d;
        for i in j + 1..m {
            let mut s = mat[i * m + j];
            for k in 0..j {
                s -= mat[i * m + k] * mat[j * m + k];
            }
            mat[i * m + j] = s / d;
        }
    }
    for i in 0..m {
        let mut s = rhs[i];
        for k in 0..i {
            s -= mat[i * m + k] * rhs[k];
        }
        rhs[i] = s / mat[i * m + i];
    }
    for i in (0..m).rev() {
        let mut s = rhs[i];
        for k in i + 1..m {
            s -= mat[k * m + i] * rhs[k];
        }
        rhs[i] = s / mat[i * m + i];
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lsar_rebuilds_a_missing_piece_of_a_tone() {
        let x: Vec<f32> = (0..8000).map(|i| (i as f32 * 0.05).sin() * 0.5 + (i as f32 * 0.13).sin() * 0.2).collect();
        let mut y = x.clone();
        for v in &mut y[4000..4060] {
            *v = 0.9;
        }
        repair(&mut y, &[(4000, 4060)]);
        let err: f32 = (4000..4060).map(|i| (y[i] - x[i]).powi(2)).sum::<f32>() / 60.0;
        assert!(err < 1e-4, "interpolation error {err}");
    }
}

#[cfg(test)]
mod manual_tests {
    use super::*;

    #[test]
    fn manual_finds_a_click_in_a_rough_selection() {
        let n = 48000;
        let mut x: Vec<f32> = (0..n)
            .map(|i| 0.3 * (i as f32 * 2.0 * std::f32::consts::PI * 180.0 / 48000.0).sin())
            .collect();
        let clean = x.clone();
        for k in 0..30 {
            x[24000 + k] += 0.4 * if k % 2 == 0 { 1.0 } else { -1.0 } * (1.0 - k as f32 / 30.0);
        }
        // 200 ms selection around the click.
        let c = find_manual(&x, 19200, 28800);
        assert!(c.iter().any(|&(a, b)| a <= 24005 && b >= 24025), "{c:?}");
        repair(&mut x, &c);
        let err: f32 = (24000..24030).map(|i| (x[i] - clean[i]).abs()).fold(0.0, f32::max);
        assert!(err < 0.05, "residual {err}");
    }
}
