//! A project = a folder with project.json, the audio sources and exports.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::analysis::{self, Report};
use crate::chain::{Analysis, Chain, Params};
use crate::dsp::Limiter;
use crate::io;
use crate::declick;
use crate::music::{MusicMix, MusicSettings, MusicTrack};
use crate::noiseprint::{self, NoiseProfile};
use crate::source::{F32Writer, Source, SourceMeta};
use crate::timeline::{Clip, Timeline};

pub const SR: u32 = 48_000;

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
struct ProjectFile {
    version: u32,
    name: String,
    next_id: u32,
    sources: Vec<SourceMeta>,
    clips: Vec<Clip>,
    params: Params,
    report: Report,
    gain_db: f32,
    bypass_gain_db: f32,
    loudness_valid: bool,
    auto_enabled: bool,
    lufs: f32,
    noise_profile: Option<NoiseProfile>,
    #[serde(default)]
    nr_locked: bool,
    #[serde(default)]
    music: Option<MusicSettings>,
}

impl Default for ProjectFile {
    fn default() -> Self {
        Self {
            version: 1,
            name: String::new(),
            next_id: 1,
            sources: vec![],
            clips: vec![],
            params: Params::default(),
            report: Report::default(),
            gain_db: 0.0,
            bypass_gain_db: 0.0,
            loudness_valid: false,
            auto_enabled: true,
            lufs: 0.0,
            noise_profile: None,
            nr_locked: false,
            music: None,
        }
    }
}

pub struct Project {
    pub dir: PathBuf,
    pub name: String,
    next_id: u32,
    pub timeline: Arc<Timeline>,
    pub params: Params,
    pub report: Report,
    /// Loudness gain that brings the processed voice to the target LUFS.
    pub gain_db: f32,
    /// Gain that level-matches the unprocessed original for A/B comparison.
    pub bypass_gain_db: f32,
    pub loudness_valid: bool,
    /// Loudness reached with the current gains (LUFS).
    pub lufs: f32,
    /// When on, settings are re-derived automatically after each new take.
    pub auto_enabled: bool,
    /// Learned room-noise spectrum (noise print).
    pub noise_profile: Option<NoiseProfile>,
    /// The user chose the noise-reduction strength / threshold: Auto keeps them.
    pub nr_locked: bool,
    /// Background music under the voice.
    pub music: Option<Arc<MusicTrack>>,
    undo: Vec<Vec<Clip>>,
    redo: Vec<Vec<Clip>>,
}

/// A source being created outside the project lock (recording / import).
pub struct PreparedSource {
    pub source: Source,
}

impl Project {
    pub fn create(dir: &Path, name: &str) -> Result<Self> {
        if dir.join("project.json").exists() {
            bail!("un projet existe déjà ici");
        }
        std::fs::create_dir_all(dir.join("audio"))?;
        let p = Self {
            dir: dir.to_path_buf(),
            name: name.to_string(),
            next_id: 1,
            timeline: Arc::new(Timeline::default()),
            params: Params::default(),
            report: Report::default(),
            gain_db: 0.0,
            bypass_gain_db: 0.0,
            loudness_valid: false,
            lufs: 0.0,
            auto_enabled: true,
            noise_profile: None,
            nr_locked: false,
            music: None,
            undo: vec![],
            redo: vec![],
        };
        p.save()?;
        Ok(p)
    }

    pub fn open(dir: &Path) -> Result<Self> {
        let txt = std::fs::read_to_string(dir.join("project.json")).context("project.json introuvable")?;
        let f: ProjectFile = serde_json::from_str(&txt)?;
        let audio = dir.join("audio");
        let mut sources = HashMap::new();
        for m in f.sources {
            match Source::open(&audio, m.clone()) {
                Ok(s) => {
                    sources.insert(m.id, Arc::new(s));
                }
                Err(e) => eprintln!("source {} illisible: {e:#}", m.name),
            }
        }
        let p = Self {
            dir: dir.to_path_buf(),
            name: f.name,
            next_id: f.next_id,
            timeline: Arc::new(Timeline::new(f.clips, sources)),
            params: f.params,
            report: f.report,
            gain_db: f.gain_db,
            bypass_gain_db: f.bypass_gain_db,
            loudness_valid: f.loudness_valid,
            lufs: f.lufs,
            auto_enabled: f.auto_enabled,
            noise_profile: f.noise_profile,
            nr_locked: f.nr_locked,
            music: f.music.and_then(|m| match MusicTrack::open(&audio, m) {
                Ok(t) => Some(t),
                Err(e) => {
                    eprintln!("musique illisible: {e:#}");
                    None
                }
            }),
            undo: vec![],
            redo: vec![],
        };
        p.cleanup_files();
        Ok(p)
    }

    /// Delete audio files no source uses any more (old noise-print versions).
    pub fn cleanup_files(&self) {
        let mut used: std::collections::HashSet<String> = self.timeline.sources.values().flat_map(|s| s.files()).collect();
        if let Some(m) = &self.music {
            used.insert(m.settings.file.clone());
        }
        if let Ok(rd) = std::fs::read_dir(self.audio_dir()) {
            for e in rd.flatten() {
                let name = e.file_name().to_string_lossy().to_string();
                if (name.starts_with("nr_") || name.starts_with("music_")) && !used.contains(&name) {
                    let _ = std::fs::remove_file(e.path());
                }
            }
        }
    }

    /// Settings fingerprint of the cleaned files (de-click + noise print;
    /// None = both off, the chain reads the original files).
    pub fn nr_key(&self) -> Option<String> {
        let nr = match &self.noise_profile {
            Some(prof) if self.params.nr_db > 0.05 => Some(format!("{:.1}_{:.2}_{:x}", self.params.nr_db, self.params.nr_sens, prof.hash())),
            _ => None,
        };
        let dc = (self.params.declick > 0.05).then(|| format!("{:.1}", self.params.declick));
        let pro = (self.params.pro_db > 0.5).then(|| format!("{:.0}", self.params.pro_db));
        if nr.is_none() && dc.is_none() && pro.is_none() {
            return None;
        }
        // "v5": algorithm version (a new one rebuilds the files).
        Some(format!(
            "v5_nr{}_dc{}_pro{}",
            nr.unwrap_or_else(|| "off".into()),
            dc.unwrap_or_else(|| "off".into()),
            pro.unwrap_or_else(|| "off".into())
        ))
    }

    /// Learn the noise print: on [a, b) if given, else automatically on the pauses.
    pub fn learn_noise(&mut self, range: Option<(usize, usize)>) -> bool {
        match noiseprint::learn(&self.timeline, range) {
            Some(p) => {
                self.noise_profile = Some(p);
                if self.params.nr_db <= 0.05 {
                    self.params.nr_db = 14.0;
                }
                true
            }
            None => false,
        }
    }

    /// What needs (re)building for the noise-print reduction to be up to date.
    pub fn nr_plan(&self) -> NrPlan {
        let key = self.nr_key();
        let todo = self
            .timeline
            .sources
            .values()
            .filter(|s| !s.meta.baked && s.meta.nr_key != key)
            .cloned()
            .collect();
        NrPlan {
            audio_dir: self.audio_dir(),
            key,
            profile: if self.params.nr_db > 0.05 { self.noise_profile.clone() } else { None },
            declick: self.params.declick,
            pro_db: self.params.pro_db,
            nr_db: self.params.nr_db,
            sens: self.params.nr_sens,
            todo,
        }
    }

    /// Swap in sources rebuilt by `build_nr`.
    pub fn replace_sources(&mut self, built: Vec<Source>) {
        if built.is_empty() {
            return;
        }
        let mut t = (*self.timeline).clone();
        for s in built {
            t.sources.insert(s.meta.id, Arc::new(s));
        }
        self.timeline = Arc::new(t);
        self.loudness_valid = false;
    }

    pub fn save(&self) -> Result<()> {
        let mut metas: Vec<SourceMeta> = self.timeline.sources.values().map(|s| s.meta.clone()).collect();
        metas.sort_by_key(|m| m.id);
        let f = ProjectFile {
            version: 1,
            name: self.name.clone(),
            next_id: self.next_id,
            sources: metas,
            clips: self.timeline.clips.clone(),
            params: self.params.clone(),
            report: self.report.clone(),
            gain_db: self.gain_db,
            bypass_gain_db: self.bypass_gain_db,
            loudness_valid: self.loudness_valid,
            auto_enabled: self.auto_enabled,
            lufs: self.lufs,
            noise_profile: self.noise_profile.clone(),
            nr_locked: self.nr_locked,
            music: self.music.as_ref().map(|m| m.settings.clone()),
        };
        let tmp = self.dir.join("project.json.tmp");
        std::fs::write(&tmp, serde_json::to_string_pretty(&f)?)?;
        std::fs::rename(&tmp, self.dir.join("project.json"))?;
        Ok(())
    }

    pub fn audio_dir(&self) -> PathBuf {
        self.dir.join("audio")
    }

    pub fn reserve_id(&mut self) -> u32 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    pub fn analysis(&self) -> &Analysis {
        &self.report.analysis
    }

    pub fn len(&self) -> usize {
        self.timeline.len()
    }

    pub fn is_empty(&self) -> bool {
        self.timeline.is_empty()
    }

    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }

    fn apply_clips(&mut self, clips: Vec<Clip>, record_undo: bool) {
        if record_undo {
            self.undo.push(self.timeline.clips.clone());
            if self.undo.len() > 300 {
                self.undo.remove(0);
            }
            self.redo.clear();
        }
        let mut t = (*self.timeline).clone();
        t.set_clips(clips);
        self.timeline = Arc::new(t);
        self.loudness_valid = false;
    }

    pub fn undo(&mut self) -> bool {
        let Some(c) = self.undo.pop() else { return false };
        self.redo.push(self.timeline.clips.clone());
        self.apply_clips(c, false);
        true
    }

    pub fn redo(&mut self) -> bool {
        let Some(c) = self.redo.pop() else { return false };
        self.undo.push(self.timeline.clips.clone());
        self.apply_clips(c, false);
        true
    }

    /// Delete the timeline range [a, b).
    pub fn delete(&mut self, a: usize, b: usize) {
        if b > a {
            let c = self.timeline.without(a, b);
            self.apply_clips(c, true);
        }
    }

    /// Set the volume of [a, b) (0 = mute, 1 = normal).
    pub fn set_gain(&mut self, a: usize, b: usize, gain: f32) {
        if b > a {
            let c = self.timeline.with_gain(a, b, gain);
            self.apply_clips(c, true);
        }
    }

    /// Turn down every range at once (one undo step).
    pub fn set_gains_ranges(&mut self, ranges: &[(usize, usize)], gain: f32) {
        if !ranges.is_empty() {
            let c = self.timeline.with_gains(ranges, gain);
            self.apply_clips(c, true);
        }
    }

    /// Replace [a, b) with already-processed audio (a voice effect, whose
    /// reverb tail may run past `b`). One undo step.
    pub fn insert_baked(&mut self, a: usize, b: usize, samples: &[f32], name: &str) -> Result<()> {
        let id = self.reserve_id();
        let dir = self.audio_dir();
        let file = format!("fx_{id:04}.f32");
        let mut w = F32Writer::create(&dir.join(&file))?;
        w.write(samples)?;
        w.finish()?;
        let meta = SourceMeta {
            id,
            name: name.to_string(),
            len: 0,
            raw_file: file.clone(),
            clean_file: file,
            nr_file: None,
            nr_clean_file: None,
            nr_key: None,
            baked: true,
            clicks: vec![],
        };
        let src = Arc::new(Source::open(&dir, meta)?);
        let mut t = (*self.timeline).clone();
        t.sources.insert(id, src.clone());
        let mut clips = t.slice(0, a);
        clips.push(Clip::new(id, 0, src.len()));
        clips.extend(t.slice(b, t.len()));
        self.timeline = Arc::new(t);
        self.apply_clips(clips, true);
        Ok(())
    }

    /// Keep only [a, b).
    pub fn crop(&mut self, a: usize, b: usize) {
        if b > a {
            let c = self.timeline.slice(a, b);
            self.apply_clips(c, true);
        }
    }

    /// Add a freshly recorded / imported source at timeline position `at`.
    /// With `replace_after`, everything after `at` is dropped first
    /// ("punch & roll": go back before a mistake and record over it).
    pub fn add_source(&mut self, src: PreparedSource, at: usize, replace_after: bool) {
        let s = Arc::new(src.source);
        let clip = Clip::new(s.meta.id, 0, s.len());
        let mut t = (*self.timeline).clone();
        t.sources.insert(s.meta.id, s);
        self.timeline = Arc::new(t);
        let base = if replace_after { self.timeline.slice(0, at) } else { self.timeline.clips.clone() };
        let tl = Timeline::new(base, self.timeline.sources.clone());
        let at = at.min(tl.len());
        let clips = tl.with_inserted(at, &[clip]);
        self.apply_clips(clips, true);
    }

    /// Shorten every pause longer than `max_s` seconds down to `keep_s`.
    /// Returns (number of pauses shortened, seconds removed).
    pub fn shorten_silences(&mut self, max_s: f32, keep_s: f32, rel_db: f32) -> (usize, f32) {
        let min_len = (max_s * SR as f32) as usize;
        let keep = (keep_s * SR as f32) as usize;
        let sil = analysis::find_silences(&self.timeline, &self.report.analysis, min_len, rel_db);
        let mut tl = (*self.timeline).clone();
        let mut removed = 0usize;
        let mut count = 0;
        for &(s, e) in sil.iter().rev() {
            // Leave the start and end of the file alone (only trim to `keep`).
            let (a, b) = (s + keep / 2, e - keep / 2);
            if b > a {
                let clips = tl.without(a, b);
                tl.set_clips(clips);
                removed += b - a;
                count += 1;
            }
        }
        if count > 0 {
            self.apply_clips(tl.clips.clone(), true);
        }
        (count, removed as f32 / SR as f32)
    }

    /// Re-analyse the voice (after recording / import / big edits).
    pub fn reanalyze(&mut self) {
        self.report = analysis::analyze(&self.timeline);
        self.loudness_valid = false;
    }

    /// Apply the automatic settings (noise print included, unless the user
    /// taught one on a selection).
    pub fn auto(&mut self) {
        self.reanalyze();
        let a = &self.report.analysis;
        let snr = a.speech_db - a.noise_db;
        if !self.noise_profile.as_ref().map(|p| p.manual).unwrap_or(false) {
            self.noise_profile = noiseprint::learn(&self.timeline, None);
        }
        let mut p = analysis::auto_params(&self.report, &self.params);
        if self.nr_locked && self.noise_profile.is_some() {
            // Keep the strength / threshold the user chose (auto_params keeps them).
            self.params = p;
            self.loudness_valid = false;
            return;
        }
        p.nr_db = if self.noise_profile.is_none() {
            0.0
        } else if snr < 30.0 {
            18.0
        } else if snr < 40.0 {
            14.0
        } else if snr < 50.0 {
            10.0
        } else {
            6.0
        };
        p.nr_sens = 6.0;
        self.params = p;
        self.loudness_valid = false;
    }

    /// After the noise print changed the audio: re-measure, and re-derive the
    /// automatic settings (keeping the noise-print ones) when Auto is on.
    pub fn after_nr(&mut self) {
        self.reanalyze();
        if self.auto_enabled {
            self.params = analysis::auto_params(&self.report, &self.params);
        }
    }

    pub fn set_gains(&mut self, g: Gains) {
        self.gain_db = g.gain_db;
        self.bypass_gain_db = g.bypass_gain_db;
        self.lufs = g.lufs;
        self.loudness_valid = true;
    }

    /// Repaired mouth clicks, as timeline positions (for the waveform).
    pub fn click_marks(&self) -> Vec<usize> {
        let tl = &self.timeline;
        let mut out = Vec::new();
        for (i, c) in tl.clips.iter().enumerate() {
            let Some(src) = tl.sources.get(&c.source) else { continue };
            let off = tl.edit_points()[i];
            for &k in &src.meta.clicks {
                let k = k as usize;
                if k >= c.start && k < c.end {
                    out.push(off + k - c.start);
                }
            }
        }
        out.sort_unstable();
        out
    }

    /// Replace (or remove) the background music. Unused files are deleted.
    pub fn set_music(&mut self, settings: Option<MusicSettings>) -> Result<()> {
        self.music = match settings {
            Some(m) => Some(MusicTrack::open(&self.audio_dir(), m)?),
            None => None,
        };
        self.save()?;
        self.cleanup_files();
        Ok(())
    }

    /// Change the music's volume / ducking / loop without re-importing it.
    pub fn set_music_mix(&mut self, volume_db: f32, duck_db: f32, looped: bool) -> Result<()> {
        let Some(m) = &self.music else { return Ok(()) };
        let mut s = m.settings.clone();
        s.volume_db = volume_db.clamp(-40.0, 6.0);
        s.duck_db = duck_db.clamp(0.0, 30.0);
        s.looped = looped;
        self.music = Some(MusicTrack::open(&self.audio_dir(), s)?);
        self.save()
    }

    pub fn chain(&self) -> Chain {
        Chain::new(&self.params, &self.report.analysis, self.gain_db, self.bypass_gain_db)
    }
}

/// Integrated loudness of the timeline through the chain (LUFS).
/// Long projects are measured on 24 evenly spread 10-second excerpts.
fn measure(tl: &Timeline, chain: &Chain, mode: Mode) -> f64 {
    let mut m = ebur128::EbuR128::new(1, SR, ebur128::Mode::I).expect("ebur128");
    let total = tl.len();
    let seg = 10 * SR as usize;
    let ranges: Vec<(usize, usize)> = if total <= 5 * 60 * SR as usize {
        vec![(0, total)]
    } else {
        (0..24).map(|i| {
            let s = (total - seg) * i / 23;
            (s, s + seg)
        }).collect()
    };
    let mut orig = vec![0f32; 1 << 14];
    let mut raw = vec![0f32; 1 << 14];
    let mut clean = vec![0f32; 1 << 14];
    let mut out = vec![0f32; 1 << 14];
    for (a, b) in ranges {
        let mut ch = chain.clone();
        let mut pos = a;
        while pos < b {
            let want = (b - pos).min(raw.len());
            let n = tl.render3(pos, Some(&mut orig[..want]), &mut raw[..want], &mut clean[..want]);
            if n == 0 {
                break;
            }
            for i in 0..n {
                out[i] = match mode {
                    Mode::Pre => ch.process_pre(raw[i], clean[i]),
                    Mode::Full => ch.process(orig[i], raw[i], clean[i]),
                    Mode::Raw => orig[i],
                };
            }
            m.add_frames_f32(&out[..n]).ok();
            pos += n;
        }
    }
    m.loudness_global().unwrap_or(-70.0)
}

#[derive(Clone, Copy)]
enum Mode {
    Pre,
    Full,
    Raw,
}

/// Result of the loudness computation.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
pub struct Gains {
    pub gain_db: f32,
    pub bypass_gain_db: f32,
    /// Loudness actually reached (can stay a bit under the target when the
    /// voice is very peaky: the limiter is never pushed more than 3 dB).
    pub lufs: f32,
}

/// Compute the loudness gains for given settings (runs without the project lock).
pub fn compute_gains(tl: &Timeline, p: &Params, a: &Analysis) -> Gains {
    if tl.len() < SR as usize / 2 {
        return Gains::default();
    }
    let pre = measure(tl, &Chain::new(p, a, 0.0, 0.0), Mode::Pre);
    if pre < -69.0 {
        return Gains::default();
    }
    let t = p.target_lufs as f64;
    let base = (t - pre) as f32;
    let (lo, hi) = (base - 6.0, base + 3.0);
    // The limiter makes loudness grow slower than the gain: secant search.
    let mut g0 = base;
    let mut l0 = measure(tl, &Chain::new(p, a, g0, 0.0), Mode::Full);
    let (mut best_g, mut best_l) = (g0, l0);
    let mut g1 = (g0 + (t - l0) as f32).clamp(lo, hi);
    for _ in 0..4 {
        if (t - best_l).abs() < 0.1 || (g1 - g0).abs() < 0.05 {
            break;
        }
        let l1 = measure(tl, &Chain::new(p, a, g1, 0.0), Mode::Full);
        if (t - l1).abs() < (t - best_l).abs() {
            (best_g, best_l) = (g1, l1);
        }
        let slope = ((l1 - l0) / (g1 - g0) as f64).clamp(0.2, 1.0);
        let g2 = (g1 + ((t - l1) / slope) as f32).clamp(lo, hi);
        (g0, l0, g1) = (g1, l1, g2);
    }
    let raw = measure(tl, &Chain::new(p, a, 0.0, 0.0), Mode::Raw);
    Gains {
        gain_db: best_g.clamp(-60.0, 60.0),
        bypass_gain_db: ((t - raw) as f32).clamp(-60.0, 60.0),
        lufs: best_l as f32,
    }
}

/// Render [a, b) of the timeline through the chain into `write`.
pub fn render_processed(
    tl: &Timeline,
    mut chain: Chain,
    a: usize,
    b: usize,
    write: &mut dyn FnMut(&[f32]) -> Result<()>,
) -> Result<()> {
    let b = b.min(tl.len());
    let mut orig = vec![0f32; 1 << 15];
    let mut raw = vec![0f32; 1 << 15];
    let mut clean = vec![0f32; 1 << 15];
    let mut out = vec![0f32; 1 << 15];
    let mut pos = a;
    let mut skip = Limiter::LATENCY;
    while pos < b {
        let want = (b - pos).min(raw.len());
        let n = tl.render3(pos, Some(&mut orig[..want]), &mut raw[..want], &mut clean[..want]);
        if n == 0 {
            break;
        }
        let mut o = 0;
        for i in 0..n {
            let y = chain.process(orig[i], raw[i], clean[i]);
            if skip > 0 {
                skip -= 1;
            } else {
                out[o] = y;
                o += 1;
            }
        }
        write(&out[..o])?;
        pos += n;
    }
    // Flush the limiter's look-ahead.
    let tail: Vec<f32> = (0..Limiter::LATENCY - skip).map(|_| chain.process(0.0, 0.0, 0.0)).collect();
    write(&tail)?;
    Ok(())
}

pub struct ExportOptions {
    pub channels: u16,
    pub bits: u16,
    pub processed: bool,
    pub range: Option<(usize, usize)>,
}

pub fn export_wav(
    tl: &Timeline,
    chain: Chain,
    path: &Path,
    opt: &ExportOptions,
    progress: &mut dyn FnMut(f32),
) -> Result<()> {
    export_wav_with_music(tl, chain, None, path, opt, progress)
}

/// Same, with the background music mixed under the processed voice.
pub fn export_wav_with_music(
    tl: &Timeline,
    chain: Chain,
    music: Option<Arc<MusicTrack>>,
    path: &Path,
    opt: &ExportOptions,
    progress: &mut dyn FnMut(f32),
) -> Result<()> {
    let (a, b) = opt.range.unwrap_or((0, tl.len()));
    let music = if opt.processed { music } else { None };
    let in_ch = if music.is_some() { 2 } else { 1 };
    let mut mix = MusicMix::new(music, a as i64, tl.len(), chain.ceiling_db());
    let mut st: Vec<f32> = Vec::new();
    // Render into a temporary f32 file to keep memory flat on long projects.
    let tmp = path.with_extension("render.tmp");
    {
        let mut w = F32Writer::create(&tmp)?;
        let total = (b - a).max(1);
        let mut done = 0usize;
        if opt.processed {
            render_processed(tl, chain, a, b, &mut |x| {
                done += x.len();
                progress(0.8 * (done as f32 / total as f32).min(1.0));
                if !mix.active() {
                    return w.write(x);
                }
                st.clear();
                for &v in x {
                    let (l, r) = mix.process(v);
                    st.push(l);
                    st.push(r);
                }
                w.write(&st)
            })?;
        } else {
            let mut orig = vec![0f32; 1 << 15];
            let mut raw = vec![0f32; 1 << 15];
            let mut clean = vec![0f32; 1 << 15];
            let mut pos = a;
            while pos < b {
                let want = (b - pos).min(raw.len());
                let n = tl.render3(pos, Some(&mut orig[..want]), &mut raw[..want], &mut clean[..want]);
                if n == 0 {
                    break;
                }
                w.write(&orig[..n])?;
                pos += n;
            }
        }
        w.finish()?;
    }
    let data = std::fs::File::open(&tmp)?;
    // SAFETY: temporary file written above, read-only from here.
    let map = unsafe { memmap2::Mmap::map(&data)? };
    let samples: &[f32] = if map.is_empty() { &[] } else { bytemuck::cast_slice(&map[..map.len() / 4 * 4]) };
    let mut pos = 0;
    let total = samples.len();
    io::write_wav(
        path,
        opt.channels,
        opt.bits,
        in_ch,
        total / in_ch,
        &mut |buf| {
            let n = (total - pos).min(buf.len());
            buf[..n].copy_from_slice(&samples[pos..pos + n]);
            pos += n;
            n
        },
        &mut |f| progress(0.8 + 0.2 * f),
    )?;
    drop(map);
    drop(data);
    std::fs::remove_file(&tmp).ok();
    progress(1.0);
    Ok(())
}

/// Build a source from a mono f32 file at `in_sr` (a recording or a decoded
/// import): resample to 48 kHz if needed, then run the AI noise reduction.
pub fn prepare_source(
    audio_dir: &Path,
    id: u32,
    name: &str,
    input: &Path,
    in_sr: u32,
    progress: &mut dyn FnMut(&str, f32),
) -> Result<PreparedSource> {
    std::fs::create_dir_all(audio_dir)?;
    let raw_file = format!("src_{id:04}.raw.f32");
    let clean_file = format!("src_{id:04}.clean.f32");
    let raw_path = audio_dir.join(&raw_file);
    {
        let f = std::fs::File::open(input)?;
        if f.metadata()?.len() < 4 * 480 {
            bail!("enregistrement trop court");
        }
        // SAFETY: input file is complete and no longer written.
        let map = unsafe { memmap2::Mmap::map(&f)? };
        let x: &[f32] = bytemuck::cast_slice(&map[..map.len() / 4 * 4]);
        let mut w = F32Writer::create(&raw_path)?;
        let total = x.len() as f32 * SR as f32 / in_sr as f32;
        let mut done = 0usize;
        io::resample(x, in_sr, SR, &mut |c| {
            done += c.len();
            progress("Conversion", (done as f32 / total).min(1.0));
            w.write(c)
        })?;
        w.finish()?;
    }
    {
        let f = std::fs::File::open(&raw_path)?;
        // SAFETY: written above, read-only from now on.
        let map = unsafe { memmap2::Mmap::map(&f)? };
        let x: &[f32] = bytemuck::cast_slice(&map[..map.len() / 4 * 4]);
        let mut w = F32Writer::create(&audio_dir.join(&clean_file))?;
        crate::denoise::denoise(x, &mut w, &mut |f| progress("Réduction de bruit (IA)", f))?;
        w.finish()?;
    }
    let meta = SourceMeta { id, name: name.to_string(), len: 0, raw_file, clean_file, nr_file: None, nr_clean_file: None, nr_key: None, baked: false, clicks: vec![] };
    Ok(PreparedSource { source: Source::open(audio_dir, meta)? })
}

/// Decode an audio file (wav/mp3/m4a/flac/ogg) and prepare it as a source.
pub fn import_file(
    audio_dir: &Path,
    id: u32,
    path: &Path,
    progress: &mut dyn FnMut(&str, f32),
) -> Result<PreparedSource> {
    let tmp = audio_dir.join(format!("import_{id:04}.tmp.f32"));
    let sr = {
        let mut w = F32Writer::create(&tmp)?;
        let sr = io::decode_to_f32(path, &mut w, &mut |f| progress("Lecture du fichier", f))?;
        w.finish()?;
        sr
    };
    let name = path.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    let r = prepare_source(audio_dir, id, &name, &tmp, sr, progress);
    std::fs::remove_file(&tmp).ok();
    r
}


/// Name and duration (seconds) of the project in `dir`, without loading audio.
pub fn peek(dir: &Path) -> Option<(String, f32)> {
    let txt = std::fs::read_to_string(dir.join("project.json")).ok()?;
    let f: ProjectFile = serde_json::from_str(&txt).ok()?;
    let len: usize = f.clips.iter().map(|c| c.len()).sum();
    Some((f.name, len as f32 / SR as f32))
}

/// Work order for the noise-print reduction (built without the project lock).
pub struct NrPlan {
    pub audio_dir: PathBuf,
    pub key: Option<String>,
    pub profile: Option<NoiseProfile>,
    pub nr_db: f32,
    pub sens: f32,
    pub declick: f32,
    pub pro_db: f32,
    pub todo: Vec<Arc<Source>>,
}

impl NrPlan {
    pub fn is_empty(&self) -> bool {
        self.todo.is_empty()
    }

    /// Rebuild every source of the plan. Progress: (label, 0..1).
    pub fn run(&self, progress: &mut dyn FnMut(&str, f32)) -> Result<Vec<Source>> {
        let n = self.todo.len().max(1) as f32;
        let mut out = Vec::new();
        for (i, src) in self.todo.iter().enumerate() {
            let base = i as f32 / n;
            let mut meta = src.meta.clone();
            match &self.key {
                Some(key) => {
                    let stamp = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_millis())
                        .unwrap_or(0);
                    let nr_file = format!("nr_{:04}_{stamp}.dry.f32", meta.id);
                    let nr_clean_file = format!("nr_{:04}_{stamp}.wet.f32", meta.id);
                    // 1. Mouth clicks, found on the original and repaired at the
                    //    same places on both signals.
                    let clicks = if self.declick > 0.05 {
                        progress("Clics de bouche", base);
                        declick::detect_long(src.raw(), self.declick)
                    } else {
                        vec![]
                    };
                    // 2. Noise print (AI denoise already ran on the raw take: the
                    //    print removes what is left, from both signals).
                    let thr = self.profile.as_ref().map(|p| (p.thresholds(false, self.sens), p.thresholds(true, self.sens)));
                    // 3. "IA pro": the cleaned signal is DeepFilterNet's, from
                    //    the original take (the print is learned on RNNoise's).
                    let pro = if self.pro_db > 0.5 {
                        let mut v = src.raw().to_vec();
                        declick::repair(&mut v, &clicks);
                        Some(crate::dfn::enhance(&v, self.pro_db, &mut |f| progress("Nettoyage IA pro", base + 0.5 * f / n))?)
                    } else {
                        None
                    };
                    //    It replaces both signals: any raw left in the mix
                    //    would bring the noise back.
                    let (dry_in, wet_in): (&[f32], &[f32]) = match &pro {
                        Some(v) => (v, v),
                        None => (src.raw(), src.clean()),
                    };
                    for (k, (input, file)) in [(dry_in, &nr_file), (wet_in, &nr_clean_file)].into_iter().enumerate() {
                        // Its residual noise is close to RNNoise's: the print
                        // learned on the AI signal still fits, on top.
                        let wet_thr = pro.is_some() || k == 1;
                        let clicks: &[declick::Click] = if pro.is_some() { &[] } else { &clicks };
                        let fixed;
                        let x: &[f32] = if clicks.is_empty() {
                            input
                        } else {
                            let mut v = input.to_vec();
                            declick::repair(&mut v, &clicks);
                            fixed = v;
                            &fixed
                        };
                        let mut w = F32Writer::create(&self.audio_dir.join(file))?;
                        match &thr {
                            Some(t) => {
                                let th = if wet_thr { &t.1 } else { &t.0 };
                                noiseprint::reduce(x, th, self.nr_db, &mut w, &mut |f| {
                                    progress("Retrait du bruit de fond (empreinte)", base + (0.1 + 0.45 * (k as f32 + f)) / n)
                                })?;
                            }
                            None => {
                                for c in x.chunks(1 << 16) {
                                    w.write(c)?;
                                }
                            }
                        }
                        w.finish()?;
                    }
                    meta.nr_file = Some(nr_file);
                    meta.nr_clean_file = Some(nr_clean_file);
                    meta.nr_key = Some(key.clone());
                    meta.clicks = clicks.iter().map(|c| c.0 as u32).collect();
                }
                None => {
                    meta.nr_file = None;
                    meta.nr_clean_file = None;
                    meta.nr_key = None;
                    meta.clicks.clear();
                }
            }
            out.push(Source::open(&self.audio_dir, meta)?);
        }
        Ok(out)
    }
}

/// Manual click repair of [a, b): the repaired cleaned audio of the selection.
pub fn render_click_repair(tl: &Timeline, a: usize, b: usize) -> (usize, Vec<f32>) {
    let b = b.min(tl.len());
    let pad = 2048usize;
    let s = a.saturating_sub(pad);
    let e = (b + pad).min(tl.len());
    let mut dry = vec![0f32; e - s];
    let mut wet = vec![0f32; e - s];
    tl.render(s, &mut dry, &mut wet);
    let clicks = crate::declick::find_manual(&wet, a - s, b - s);
    crate::declick::repair(&mut wet, &clicks);
    (clicks.len(), wet[a - s..b - s].to_vec())
}

/// Render a voice effect on the timeline range [a, b), plus its tail mixed
/// over what follows. Returns (end of the replaced range, new audio).
/// Works on the cleaned voice (AI denoise + noise print already applied).
pub fn render_effect(tl: &Timeline, a: usize, b: usize, fx: crate::fx::Effect) -> (usize, Vec<f32>) {
    let len = tl.len();
    let b = b.min(len);
    let tail = fx.tail();
    let end = (b + tail).min(len);
    let mut dry = vec![0f32; end - a];
    let mut wet = vec![0f32; end - a];
    tl.render(a, &mut dry, &mut wet);
    let voice = b - a;
    let mut x = vec![0f32; voice + tail];
    x[..voice].copy_from_slice(&wet[..voice]);
    crate::fx::apply(fx, &mut x, voice);
    for i in voice..end - a {
        x[i] += wet[i];
    }
    // Past the end of the project, the tail fades out naturally; trim silence.
    if end == len {
        let keep = x.iter().rposition(|v| v.abs() > 1e-4).map(|i| i + 1).unwrap_or(voice).max(end - a);
        x.truncate(keep);
    }
    (end, x)
}
