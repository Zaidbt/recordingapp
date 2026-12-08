//! A source = one recorded take or imported file, stored as two memory-mapped
//! 48 kHz mono f32 files: the raw signal and its AI-denoised version.
//! Memory-mapping keeps hours of audio cheap: the OS pages it in on demand.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use memmap2::Mmap;
use serde::{Deserialize, Serialize};

pub const PEAK_BLOCK: usize = 256;

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct SourceMeta {
    pub id: u32,
    pub name: String,
    pub len: usize,
    pub raw_file: String,
    pub clean_file: String,
    /// Noise-print version of the raw audio and its AI-denoised version
    /// (present when noise-print reduction is on).
    #[serde(default)]
    pub nr_file: Option<String>,
    #[serde(default)]
    pub nr_clean_file: Option<String>,
    /// Settings the noise-print files were made with.
    #[serde(default)]
    pub nr_key: Option<String>,
    /// Already processed audio (a voice effect): the noise print is not applied.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub baked: bool,
    /// Mouth clicks repaired in the cleaned files (start samples in the source).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub clicks: Vec<u32>,
}

pub struct Source {
    pub meta: SourceMeta,
    raw: Mmap,
    clean: Mmap,
    nr: Option<(Mmap, Mmap)>,
    /// min/max of the raw signal per PEAK_BLOCK samples.
    pub peaks: Vec<[f32; 2]>,
}

fn map(path: &Path) -> Result<Mmap> {
    let f = File::open(path).with_context(|| format!("open {}", path.display()))?;
    // SAFETY: files are written once, then only read; never modified while mapped.
    unsafe { Mmap::map(&f) }.with_context(|| format!("mmap {}", path.display()))
}

impl Source {
    pub fn open(dir: &Path, meta: SourceMeta) -> Result<Self> {
        let raw = map(&dir.join(&meta.raw_file))?;
        let clean = map(&dir.join(&meta.clean_file))?;
        let nr = match (&meta.nr_file, &meta.nr_clean_file) {
            (Some(a), Some(b)) => match (map(&dir.join(a)), map(&dir.join(b))) {
                (Ok(x), Ok(y)) => Some((x, y)),
                _ => None,
            },
            _ => None,
        };
        let mut meta = meta;
        if nr.is_none() {
            meta.nr_file = None;
            meta.nr_clean_file = None;
            meta.nr_key = None;
        }
        let mut s = Self { meta, raw, clean, nr, peaks: Vec::new() };
        let mut n = s.raw().len().min(s.clean().len());
        if s.nr.is_some() {
            n = n.min(s.dry().len()).min(s.wet().len());
        }
        s.meta.len = n;
        s.peaks = compute_peaks(&s.raw()[..n]);
        Ok(s)
    }

    #[inline]
    pub fn raw(&self) -> &[f32] {
        bytemuck::cast_slice(&self.raw[..self.raw.len() / 4 * 4])
    }

    #[inline]
    pub fn clean(&self) -> &[f32] {
        bytemuck::cast_slice(&self.clean[..self.clean.len() / 4 * 4])
    }

    /// Signal fed to the chain: noise-print cleaned if available, else raw.
    #[inline]
    pub fn dry(&self) -> &[f32] {
        match &self.nr {
            Some((d, _)) => bytemuck::cast_slice(&d[..d.len() / 4 * 4]),
            None => self.raw(),
        }
    }

    /// AI-denoised version of `dry()`.
    #[inline]
    pub fn wet(&self) -> &[f32] {
        match &self.nr {
            Some((_, w)) => bytemuck::cast_slice(&w[..w.len() / 4 * 4]),
            None => self.clean(),
        }
    }

    /// All files this source uses (for cleaning up unused ones).
    pub fn files(&self) -> Vec<String> {
        let m = &self.meta;
        let mut v = vec![m.raw_file.clone()];
        if m.clean_file != m.raw_file {
            v.push(m.clean_file.clone());
        }
        v.extend(m.nr_file.clone());
        v.extend(m.nr_clean_file.clone());
        v
    }

    pub fn len(&self) -> usize {
        self.meta.len
    }

    pub fn is_empty(&self) -> bool {
        self.meta.len == 0
    }

    /// min/max of the raw signal over [a, b).
    pub fn minmax(&self, a: usize, b: usize) -> [f32; 2] {
        let b = b.min(self.len());
        if a >= b {
            return [0.0, 0.0];
        }
        let raw = self.raw();
        let mut lo = f32::MAX;
        let mut hi = f32::MIN;
        let mut i = a;
        while i < b {
            if i % PEAK_BLOCK == 0 && i + PEAK_BLOCK <= b {
                let p = self.peaks[i / PEAK_BLOCK];
                lo = lo.min(p[0]);
                hi = hi.max(p[1]);
                i += PEAK_BLOCK;
            } else {
                let v = raw[i];
                lo = lo.min(v);
                hi = hi.max(v);
                i += 1;
            }
        }
        [lo, hi]
    }
}

pub fn compute_peaks(x: &[f32]) -> Vec<[f32; 2]> {
    x.chunks(PEAK_BLOCK)
        .map(|c| {
            let mut lo = f32::MAX;
            let mut hi = f32::MIN;
            for &v in c {
                lo = lo.min(v);
                hi = hi.max(v);
            }
            [lo, hi]
        })
        .collect()
}

/// Streaming writer of 48 kHz mono f32 little-endian samples.
pub struct F32Writer {
    w: BufWriter<File>,
    pub path: PathBuf,
    pub count: usize,
}

impl F32Writer {
    pub fn create(path: &Path) -> Result<Self> {
        if let Some(d) = path.parent() {
            std::fs::create_dir_all(d)?;
        }
        let f = File::create(path).with_context(|| format!("create {}", path.display()))?;
        Ok(Self { w: BufWriter::with_capacity(1 << 20, f), path: path.to_path_buf(), count: 0 })
    }

    pub fn write(&mut self, x: &[f32]) -> Result<()> {
        self.w.write_all(bytemuck::cast_slice(x))?;
        self.count += x.len();
        Ok(())
    }

    /// Push buffered samples to the OS: what is flushed survives a crash.
    pub fn flush(&mut self) -> Result<()> {
        self.w.flush()?;
        Ok(())
    }

    pub fn finish(mut self) -> Result<usize> {
        self.w.flush()?;
        self.w.get_ref().sync_all().ok();
        Ok(self.count)
    }
}

/// Read a raw f32 file fully (used for small files and tests).
pub fn read_f32_file(path: &Path) -> Result<Vec<f32>> {
    let b = std::fs::read(path)?;
    Ok(b.chunks_exact(4).map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect())
}
