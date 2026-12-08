//! Non-destructive timeline: an ordered list of clips (pieces of sources).
//! A voice-over is linear, so clips simply play one after the other.
//! Cutting only changes this list: instant, even on hour-long recordings.

use std::collections::HashMap;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::source::Source;

/// Short fade at every edit point so cuts never click (4 ms).
pub const FADE: usize = 192;

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct Clip {
    pub source: u32,
    pub start: usize,
    pub end: usize,
}

impl Clip {
    pub fn len(&self) -> usize {
        self.end - self.start
    }
    pub fn is_empty(&self) -> bool {
        self.end <= self.start
    }
}

#[derive(Clone, Default)]
pub struct Timeline {
    pub clips: Vec<Clip>,
    offsets: Vec<usize>,
    pub sources: HashMap<u32, Arc<Source>>,
}

fn contiguous(a: &Clip, b: &Clip) -> bool {
    a.source == b.source && a.end == b.start
}

impl Timeline {
    pub fn new(clips: Vec<Clip>, sources: HashMap<u32, Arc<Source>>) -> Self {
        let mut t = Self { clips, offsets: Vec::new(), sources };
        t.reindex();
        t
    }

    pub fn set_clips(&mut self, clips: Vec<Clip>) {
        self.clips = clips;
        self.reindex();
    }

    fn reindex(&mut self) {
        // Drop empty clips, clamp to source length, merge contiguous neighbours.
        let mut out: Vec<Clip> = Vec::with_capacity(self.clips.len());
        for c in self.clips.drain(..) {
            let Some(src) = self.sources.get(&c.source) else { continue };
            let c = Clip { end: c.end.min(src.len()), ..c };
            if c.is_empty() {
                continue;
            }
            if let Some(last) = out.last_mut() {
                if contiguous(last, &c) {
                    last.end = c.end;
                    continue;
                }
            }
            out.push(c);
        }
        self.clips = out;
        self.offsets.clear();
        let mut o = 0;
        for c in &self.clips {
            self.offsets.push(o);
            o += c.len();
        }
        self.offsets.push(o);
    }

    pub fn len(&self) -> usize {
        *self.offsets.last().unwrap_or(&0)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Timeline position where each clip starts (edit points), plus the end.
    pub fn edit_points(&self) -> &[usize] {
        &self.offsets
    }

    /// Index of the clip containing timeline position `t` (t < len).
    fn locate(&self, t: usize) -> usize {
        self.offsets.partition_point(|&o| o <= t).saturating_sub(1).min(self.clips.len().saturating_sub(1))
    }

    /// Fill `dry` / `wet` (signal for the chain and its AI-denoised version)
    /// from position `start`. Returns the number of samples written.
    pub fn render(&self, start: usize, dry: &mut [f32], wet: &mut [f32]) -> usize {
        self.render3(start, None, dry, wet)
    }

    /// Like `render`, plus the untouched original recording in `orig`.
    pub fn render3(&self, start: usize, orig: Option<&mut [f32]>, raw: &mut [f32], clean: &mut [f32]) -> usize {
        self.render_with(start, orig, raw, clean, false)
    }

    /// The original recording and its AI-denoised version, before any noise print.
    pub fn render_base(&self, start: usize, raw: &mut [f32], clean: &mut [f32]) -> usize {
        self.render_with(start, None, raw, clean, true)
    }

    fn render_with(&self, start: usize, mut orig: Option<&mut [f32]>, raw: &mut [f32], clean: &mut [f32], base: bool) -> usize {
        let total = self.len();
        if start >= total {
            return 0;
        }
        let mut n = raw.len().min(clean.len()).min(total - start);
        if let Some(o) = orig.as_deref() {
            n = n.min(o.len());
        }
        let mut ci = self.locate(start);
        let mut t = start;
        let mut w = 0;
        while w < n && ci < self.clips.len() {
            let c = self.clips[ci];
            let off = self.offsets[ci];
            let clen = c.len();
            let in_clip = t - off;
            let take = (clen - in_clip).min(n - w);
            let src = &self.sources[&c.source];
            let (sr, sc, so) = if base { (src.raw(), src.clean(), src.raw()) } else { (src.dry(), src.wet(), src.raw()) };
            let fade_in = ci == 0 || !contiguous(&self.clips[ci - 1], &c);
            let fade_out = ci + 1 == self.clips.len() || !contiguous(&c, &self.clips[ci + 1]);
            let f = FADE.min(clen / 2).max(1);
            for k in 0..take {
                let j = in_clip + k;
                let s = c.start + j;
                let mut g = 1.0f32;
                if fade_in && j < f {
                    g = (j as f32 + 0.5) / f as f32;
                }
                if fade_out && clen - j <= f {
                    g = g.min((clen - j) as f32 / f as f32);
                }
                raw[w + k] = sr[s] * g;
                clean[w + k] = sc[s] * g;
                if let Some(o) = orig.as_deref_mut() {
                    o[w + k] = so[s] * g;
                }
            }
            w += take;
            t += take;
            ci += 1;
        }
        n
    }

    /// min/max of the raw signal over the timeline range [a, b).
    pub fn minmax(&self, a: usize, b: usize) -> [f32; 2] {
        let b = b.min(self.len());
        if a >= b {
            return [0.0, 0.0];
        }
        let mut ci = self.locate(a);
        let mut lo = f32::MAX;
        let mut hi = f32::MIN;
        while ci < self.clips.len() && self.offsets[ci] < b {
            let c = self.clips[ci];
            let off = self.offsets[ci];
            let s0 = c.start + a.saturating_sub(off);
            let s1 = c.start + (b - off).min(c.len());
            if s1 > s0 {
                let m = self.sources[&c.source].minmax(s0, s1);
                lo = lo.min(m[0]);
                hi = hi.max(m[1]);
            }
            ci += 1;
        }
        if lo > hi {
            [0.0, 0.0]
        } else {
            [lo, hi]
        }
    }

    /// Waveform overview: `columns` min/max pairs over [start, end).
    pub fn peaks(&self, start: usize, end: usize, columns: usize) -> Vec<[f32; 2]> {
        let end = end.min(self.len());
        if columns == 0 || end <= start {
            return vec![[0.0, 0.0]; columns];
        }
        let span = (end - start) as f64;
        (0..columns)
            .map(|i| {
                let a = start + (span * i as f64 / columns as f64) as usize;
                let b = start + (span * (i + 1) as f64 / columns as f64) as usize;
                self.minmax(a, b.max(a + 1))
            })
            .collect()
    }

    /// Clips covering the timeline range [a, b) (used for delete / copy).
    pub fn slice(&self, a: usize, b: usize) -> Vec<Clip> {
        let b = b.min(self.len());
        let mut out = Vec::new();
        if a >= b {
            return out;
        }
        for (i, c) in self.clips.iter().enumerate() {
            let off = self.offsets[i];
            let s = a.max(off);
            let e = b.min(off + c.len());
            if e > s {
                out.push(Clip { source: c.source, start: c.start + (s - off), end: c.start + (e - off) });
            }
        }
        out
    }

    /// New clip list with [a, b) removed.
    pub fn without(&self, a: usize, b: usize) -> Vec<Clip> {
        let mut out = self.slice(0, a);
        out.extend(self.slice(b, self.len()));
        out
    }

    /// New clip list with `ins` inserted at timeline position `at`.
    pub fn with_inserted(&self, at: usize, ins: &[Clip]) -> Vec<Clip> {
        let at = at.min(self.len());
        let mut out = self.slice(0, at);
        out.extend_from_slice(ins);
        out.extend(self.slice(at, self.len()));
        out
    }
}
