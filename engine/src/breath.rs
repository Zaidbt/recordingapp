//! Breath finder: locates the inhales ("hhah") between phrases so they can be
//! turned down or muted in one click.
//!
//! Every 10 ms frame gets a level, a voicing score (autocorrelation at speech
//! pitch) and a coarse spectrum. A breath is a run of unvoiced but audible
//! frames, 0.12-1.2 s long, clearly quieter than the voice, without much
//! hiss on top (unlike "s" / "ch"), and not stuck between two voiced sounds
//! (which would be a consonant inside a word).
//!
//! With an example (the user selects one breath), candidates are instead
//! matched against the spectrum of that example: "find all like this one".

use rustfft::num_complex::Complex32;
use rustfft::FftPlanner;

use crate::timeline::Timeline;

const SR: f32 = 48_000.0;
pub const HOP: usize = 480; // 10 ms
const WIN: usize = 1024;
const PWIN: usize = 1920; // 40 ms for voicing
const DEC: usize = 6; // 48k -> 8k for voicing
const NB: usize = 16; // log bands 100 Hz - 16 kHz

#[derive(Clone, Copy, Default)]
struct Frame {
    lvl: f32,
    voicing: f32,
    centroid: f32,
    bands: [f32; NB], // linear power
}

fn band_edges() -> [usize; NB + 1] {
    let mut e = [0usize; NB + 1];
    for (i, v) in e.iter_mut().enumerate() {
        let f = 100.0 * (160.0f32).powf(i as f32 / NB as f32);
        *v = ((f / SR * WIN as f32).round() as usize).clamp(2, WIN / 2);
    }
    e
}

fn voicing(x: &[f32]) -> f32 {
    // Box-car decimation to 8 kHz, then max normalised autocorrelation 70-400 Hz.
    let d: Vec<f32> = x.chunks_exact(DEC).map(|c| c.iter().sum::<f32>() / DEC as f32).collect();
    let mean = d.iter().sum::<f32>() / d.len() as f32;
    let d: Vec<f32> = d.iter().map(|v| v - mean).collect();
    let (lo, hi) = (20usize, 115usize);
    let n = d.len() - hi;
    let mut best = 0f32;
    let e0: f32 = d[..n].iter().map(|v| v * v).sum();
    if e0 < 1e-12 {
        return 0.0;
    }
    for l in lo..=hi {
        let mut num = 0f32;
        let mut el = 0f32;
        for i in 0..n {
            num += d[i] * d[i + l];
            el += d[i + l] * d[i + l];
        }
        let r = num / (e0 * el).sqrt().max(1e-12);
        best = best.max(r);
    }
    best
}

fn analyse(tl: &Timeline) -> Vec<Frame> {
    let total = tl.len();
    let nfr = total / HOP;
    let mut planner = FftPlanner::<f32>::new();
    let fft = planner.plan_fft_forward(WIN);
    let win: Vec<f32> = (0..WIN).map(|i| 0.5 - 0.5 * (2.0 * std::f32::consts::PI * i as f32 / WIN as f32).cos()).collect();
    let wsum: f32 = win.iter().map(|w| w * w).sum();
    let edges = band_edges();
    let mut buf = vec![Complex32::new(0.0, 0.0); WIN];
    let mut out = Vec::with_capacity(nfr);
    // Process in chunks with margins so every analysis window is available.
    const CH: usize = HOP * 2000; // 20 s
    const MARGIN: usize = PWIN;
    let mut dry = vec![0f32; CH + 2 * MARGIN];
    let mut wet = vec![0f32; CH + 2 * MARGIN];
    let mut f0 = 0;
    while f0 < nfr {
        let f1 = (f0 + CH / HOP).min(nfr);
        let base = (f0 * HOP) as isize - MARGIN as isize;
        let start = base.max(0) as usize;
        let pad = (start as isize - base) as usize;
        dry.iter_mut().for_each(|v| *v = 0.0);
        let len = (CH + 2 * MARGIN - pad).min(total - start);
        tl.render(start, &mut dry[pad..pad + len], &mut wet[pad..pad + len]);
        for f in f0..f1 {
            let c = (f * HOP + HOP / 2) as isize - base; // centre in buffer
            let w0 = (c - WIN as isize / 2) as usize;
            for i in 0..WIN {
                buf[i] = Complex32::new(dry[w0 + i] * win[i], 0.0);
            }
            fft.process(&mut buf);
            let mut fr = Frame::default();
            let mut tot = 0f32;
            let mut cen = 0f32;
            for b in 0..NB {
                let mut e = 0f32;
                for k in edges[b]..edges[b + 1] {
                    let p = buf[k].norm_sqr();
                    e += p;
                    cen += p * k as f32 * SR / WIN as f32;
                }
                fr.bands[b] = e;
                tot += e;
            }
            // Power relative to a full-scale sine (~dBFS of the window's RMS).
            fr.lvl = 10.0 * (2.0 * tot / (wsum * WIN as f32) + 1e-14).log10();
            fr.centroid = cen / tot.max(1e-20);
            let p0 = (c - PWIN as isize / 2) as usize;
            fr.voicing = voicing(&dry[p0..p0 + PWIN]);
            out.push(fr);
        }
        f0 = f1;
    }
    out
}

/// Spectral shape (dB, mean removed) of `n` summed frames, minus the room noise.
fn shape_db(bands: &[f32; NB], n: usize, bg: &[f32; NB]) -> [f32; NB] {
    let mut s = [0f32; NB];
    for i in 0..NB {
        let v = (bands[i] - bg[i] * n as f32).max(bands[i] * 0.05);
        s[i] = 10.0 * (v + 1e-14).log10();
    }
    let m = s.iter().sum::<f32>() / NB as f32;
    s.iter_mut().for_each(|v| *v -= m);
    s
}

struct Run {
    s: usize,
    e: usize,
    peak: f32,
    centroid: f32,
    shape: [f32; NB],
    voiced_before: bool,
    voiced_after: bool,
}

fn percentile(mut v: Vec<f32>, p: f32) -> f32 {
    if v.is_empty() {
        return f32::NAN;
    }
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v[((v.len() - 1) as f32 * p).round() as usize]
}

const VOICED: f32 = 0.55;

fn runs(fr: &[Frame], speech: f32, floor: f32, bg: &[f32; NB]) -> Vec<Run> {
    let active_thr = (floor + 9.0).max(speech - 48.0);
    let voiced = |f: &Frame| f.voicing > VOICED && f.lvl > active_thr + 6.0;
    let active = |f: &Frame| !voiced(f) && f.lvl > active_thr;
    let mut out = Vec::new();
    let mut i = 0;
    while i < fr.len() {
        if !active(&fr[i]) {
            i += 1;
            continue;
        }
        let s = i;
        let mut e = i + 1;
        let mut gap = 0;
        let mut j = i + 1;
        while j < fr.len() && !voiced(&fr[j]) {
            if active(&fr[j]) {
                e = j + 1;
                gap = 0;
            } else {
                gap += 1;
                if gap > 4 {
                    break;
                }
            }
            j += 1;
        }
        let mut bands = [0f32; NB];
        let mut peak = f32::MIN;
        let mut cw = 0f32;
        let mut cs = 0f32;
        for f in &fr[s..e] {
            for b in 0..NB {
                bands[b] += f.bands[b];
            }
            peak = peak.max(f.lvl);
            let w = 10f32.powf(f.lvl / 10.0);
            cs += f.centroid * w;
            cw += w;
        }
        let near = |a: usize, b: usize| fr[a.min(fr.len())..b.min(fr.len())].iter().any(|f| voiced(f));
        out.push(Run {
            s,
            e,
            peak,
            centroid: cs / cw.max(1e-20),
            shape: shape_db(&bands, e - s, bg),
            voiced_before: near(s.saturating_sub(6), s),
            voiced_after: near(e, e + 3),
        });
        i = j.max(e);
    }
    out
}

/// Levels of the voice (median of voiced frames) and of the room (quiet frames).
fn levels(fr: &[Frame]) -> Option<(f32, f32)> {
    let floor = percentile(fr.iter().map(|f| f.lvl).collect(), 0.1);
    let speech = percentile(fr.iter().filter(|f| f.voicing > VOICED && f.lvl > floor + 15.0).map(|f| f.lvl).collect(), 0.5);
    if speech.is_nan() {
        None
    } else {
        Some((speech, floor))
    }
}

/// Sample range of a run, widened to include the soft start and end of the
/// breath (down to just above the room noise), never into a voiced sound.
fn to_samples(r: &Run, fr: &[Frame], floor: f32, len: usize) -> (usize, usize) {
    let quiet = |f: &Frame| f.lvl < floor + 4.0 || f.voicing > VOICED;
    let mut s = r.s;
    while s > 0 && r.s - s < 15 && !quiet(&fr[s - 1]) {
        s -= 1;
    }
    let mut e = r.e;
    while e < fr.len() && e - r.e < 15 && !quiet(&fr[e]) {
        e += 1;
    }
    // Small safety margin for the inaudible tails (but never onto a voice).
    let voiced = |f: &Frame| f.voicing > VOICED && f.lvl > floor + 6.0;
    for _ in 0..3 {
        if s > 0 && !voiced(&fr[s - 1]) {
            s -= 1;
        }
    }
    for _ in 0..5 {
        if e < fr.len() && !voiced(&fr[e]) && !fr[(e + 1).min(fr.len() - 1)..(e + 3).min(fr.len())].iter().any(voiced) {
            e += 1;
        }
    }
    let voiced_after = fr[e.min(fr.len())..(e + 3).min(fr.len())].iter().any(|f| f.voicing > VOICED);
    // Leave the first 10 ms of the next word alone.
    let b = (e * HOP).saturating_sub(if voiced_after { HOP } else { 0 }).min(len);
    (s * HOP, b)
}

/// Find the breaths on the timeline. With `example` (a range containing one
/// breath), find the sounds that look like it instead of using the rules.
/// Returns sorted timeline ranges [start, end).
pub fn find(tl: &Timeline, example: Option<(usize, usize)>) -> Vec<(usize, usize)> {
    let fr = analyse(tl);
    let Some((speech, floor)) = levels(&fr) else { return Vec::new() };
    // Room-noise spectrum (quietest frames), removed before comparing shapes.
    let mut bg = [0f32; NB];
    let quiet: Vec<&Frame> = fr.iter().filter(|f| f.lvl < floor + 2.0).collect();
    for f in &quiet {
        for k in 0..NB {
            bg[k] += f.bands[k] / quiet.len() as f32;
        }
    }
    let rs = runs(&fr, speech, floor, &bg);
    let len = tl.len();
    let picked: Vec<&Run> = match example {
        None => rs
            .iter()
            .filter(|r| {
                let d = r.e - r.s;
                // Inhales start out of silence (a voiced sound just before
                // = the tail of a word); one right before a word must be
                // longer than a consonant ("f", "h"…).
                let min = if r.voiced_after { 20 } else { 15 };
                (min..=120).contains(&d) && r.peak < speech - 4.0 && r.centroid < 5500.0 && !r.voiced_before
            })
            .collect(),
        Some((a, b)) => {
            let (fa, fb) = (a / HOP, (b / HOP).min(fr.len()));
            if fb <= fa {
                return Vec::new();
            }
            // Template: the sound found inside the example (the run that
            // overlaps it most), else the example's audible frames.
            let ov = |r: &Run| r.e.min(fb).saturating_sub(r.s.max(fa));
            let (tpl, peak) = match rs.iter().filter(|r| ov(r) > 0).max_by_key(|r| ov(r)) {
                Some(r) => (r.shape, r.peak),
                None => {
                    let thr = percentile(fr[fa..fb].iter().map(|f| f.lvl).collect(), 0.9) - 15.0;
                    let mut bands = [0f32; NB];
                    let mut peak = f32::MIN;
                    let mut n = 0;
                    for f in fr[fa..fb].iter().filter(|f| f.lvl > thr) {
                        for k in 0..NB {
                            bands[k] += f.bands[k];
                        }
                        peak = peak.max(f.lvl);
                        n += 1;
                    }
                    (shape_db(&bands, n, &bg), peak)
                }
            };
            rs.iter()
                .filter(|r| {
                    let d = r.e - r.s;
                    let overlaps = r.s < fb && r.e > fa;
                    let dist = (r.shape.iter().zip(&tpl).map(|(x, y)| (x - y) * (x - y)).sum::<f32>() / NB as f32).sqrt();
                    overlaps
                        || ((8..=150).contains(&d)
                            && dist < 4.5
                            && r.peak > peak - 15.0
                            && r.peak < (peak + 12.0).min(speech - 3.0)
                            && !(r.voiced_before && r.voiced_after))
                })
                .collect()
        }
    };
    let mut out: Vec<(usize, usize)> = picked.iter().map(|r| to_samples(r, &fr, floor, len)).filter(|(a, b)| b > a).collect();
    if let Some((a, b)) = example {
        // Always include what the user pointed at.
        out.push((a, b.min(len)));
    }
    out.sort();
    let mut merged: Vec<(usize, usize)> = Vec::new();
    for (a, b) in out {
        match merged.last_mut() {
            Some(l) if a <= l.1 => l.1 = l.1.max(b),
            _ => merged.push((a, b)),
        }
    }
    merged
}
