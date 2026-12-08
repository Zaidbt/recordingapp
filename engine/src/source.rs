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
}

pub struct Source {
    pub meta: SourceMeta,
    raw: Mmap,
    clean: Mmap,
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
        let mut s = Self { meta, raw, clean, peaks: Vec::new() };
        let n = s.raw().len().min(s.clean().len());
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
