//! Vox Studio desktop app: Tauri commands around the audio engine.

mod audio_in;
mod audio_out;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use tauri::{Manager, State};
use vox_engine::analysis::find_silences;
use vox_engine::project::{self, compute_gains, export_wav_with_music, import_file, prepare_source, Gains};
use vox_engine::{ExportOptions, Params, Project, SR};

use audio_in::{InputDevice, InputEngine};
use audio_out::{Live, LiveCfg, Player};

type R<T> = Result<T, String>;

fn err<E: std::fmt::Display>(e: E) -> String {
    e.to_string()
}

#[derive(Serialize, Clone, Default)]
struct Job {
    label: String,
    progress: f32,
}

struct App {
    projects_dir: PathBuf,
    project: Arc<RwLock<Option<Project>>>,
    input: Mutex<Option<InputEngine>>,
    player: Mutex<Option<Player>>,
    live: Arc<Live>,
    job: Arc<Mutex<Option<Job>>>,
    message: Arc<Mutex<Option<String>>>,
    revision: Arc<AtomicU64>,
    gains_gen: Arc<AtomicU64>,
    /// A noise-print update was asked while another operation ran: it runs
    /// right after it, in the same job.
    nr_pending: Arc<AtomicBool>,
    /// Where the take being recorded goes, and how.
    rec_target: Mutex<Option<(usize, bool)>>,
}

impl App {
    fn bump(&self) {
        self.revision.fetch_add(1, Ordering::Relaxed);
    }

    fn sync_live(&self, p: &Project) {
        self.live.update(|c| {
            c.params = p.params.clone();
            c.analysis = p.report.analysis.clone();
            c.gain_db = p.gain_db;
            c.bypass_gain_db = p.bypass_gain_db;
            c.music = p.music.clone();
        });
    }

    fn stop_player(&self) {
        *self.player.lock() = None;
    }

    fn set_message(&self, m: impl Into<String>) {
        *self.message.lock() = Some(m.into());
    }

    /// Recompute the loudness gains in the background (debounced).
    fn schedule_gains(&self, delay_ms: u64) {
        GainsScheduler::from(self).schedule(delay_ms);
    }

    /// Run a long task on a worker thread with a progress label.
    fn run_job<F>(&self, label: &str, f: F) -> R<()>
    where
        F: FnOnce(&mut dyn FnMut(&str, f32)) -> Result<String, String> + Send + 'static,
    {
        {
            let mut j = self.job.lock();
            if j.is_some() {
                return Err("Une opération est déjà en cours, patiente un instant.".into());
            }
            *j = Some(Job { label: label.into(), progress: 0.0 });
        }
        let (job, msg, rev) = (self.job.clone(), self.message.clone(), self.revision.clone());
        let (pending, proj, live) = (self.nr_pending.clone(), self.project.clone(), self.live.clone());
        let sched = GainsScheduler::from(self);
        std::thread::spawn(move || {
            let j2 = job.clone();
            let mut prog = move |l: &str, p: f32| {
                if let Some(j) = j2.lock().as_mut() {
                    j.label = l.to_string();
                    j.progress = p;
                }
            };
            let mut r = f(&mut prog);
            // Noise settings changed while this ran: apply them now.
            while pending.swap(false, Ordering::SeqCst) {
                let done = sync_nr(&proj, &live, &mut prog);
                sched.schedule(0);
                r = match (r, done) {
                    (Ok(_), Ok(())) => Ok("Bruit de fond retiré sur tout l'audio ✔".into()),
                    (Err(e), _) | (_, Err(e)) => Err(e),
                };
            }
            *job.lock() = None;
            *msg.lock() = Some(match r {
                Ok(m) => m,
                Err(e) => format!("Erreur : {e}"),
            });
            rev.fetch_add(1, Ordering::Relaxed);
        });
        Ok(())
    }
}

/// Bring the noise-print files of every source up to date (heavy part runs
/// without the project lock). Re-measures the voice afterwards.
fn sync_nr(proj: &Arc<RwLock<Option<Project>>>, live: &Live, prog: &mut dyn FnMut(&str, f32)) -> Result<(), String> {
    let mut g = loop {
        let plan = {
            let g = proj.read();
            g.as_ref().ok_or("aucun projet")?.nr_plan()
        };
        if plan.is_empty() {
            return Ok(());
        }
        let built = plan.run(prog).map_err(err)?;
        let mut g = proj.write();
        let p = g.as_mut().ok_or("projet fermé")?;
        // The noise print or its settings changed meanwhile (the user learned
        // the noise again): these files are stale, rebuild with the new ones.
        if p.nr_key() != plan.key {
            continue;
        }
        // Only sources still in the project and still out of date.
        let built: Vec<_> = built
            .into_iter()
            .filter(|b| p.timeline.sources.get(&b.meta.id).is_some_and(|s| s.meta.nr_key != b.meta.nr_key))
            .collect();
        p.replace_sources(built);
        if p.nr_plan().is_empty() {
            break g;
        }
    };
    let p = g.as_mut().ok_or("projet fermé")?;
    prog("Analyse de la voix", 0.98);
    p.after_nr();
    p.save().map_err(err)?;
    p.cleanup_files();
    live.update(|c| {
        c.params = p.params.clone();
        c.analysis = p.report.analysis.clone();
    });
    Ok(())
}

// ---------------------------------------------------------------- projects

#[derive(Serialize)]
struct ProjectEntry {
    name: String,
    path: String,
    seconds: f32,
    modified: u64,
}

#[derive(Serialize)]
struct Home {
    projects_dir: String,
    projects: Vec<ProjectEntry>,
}

#[tauri::command]
fn home(app: State<App>) -> R<Home> {
    std::fs::create_dir_all(&app.projects_dir).map_err(err)?;
    let mut projects = Vec::new();
    for e in std::fs::read_dir(&app.projects_dir).map_err(err)?.flatten() {
        let p = e.path();
        if let Some((name, seconds)) = project::peek(&p) {
            let modified = std::fs::metadata(p.join("project.json"))
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
                .unwrap_or(0);
            projects.push(ProjectEntry { name, path: p.to_string_lossy().into(), seconds, modified });
        }
    }
    projects.sort_by(|a, b| b.modified.cmp(&a.modified));
    Ok(Home { projects_dir: app.projects_dir.to_string_lossy().into(), projects })
}

fn safe_folder_name(name: &str) -> String {
    let s: String = name
        .chars()
        .map(|c| if c.is_alphanumeric() || c == ' ' || c == '-' || c == '_' { c } else { '_' })
        .collect();
    let s = s.trim().to_string();
    if s.is_empty() {
        "Projet".into()
    } else {
        s
    }
}

#[tauri::command]
fn create_project(app: State<App>, name: String) -> R<ProjectView> {
    let base = safe_folder_name(&name);
    let mut dir = app.projects_dir.join(&base);
    let mut i = 2;
    while dir.exists() {
        dir = app.projects_dir.join(format!("{base} ({i})"));
        i += 1;
    }
    let p = Project::create(&dir, name.trim()).map_err(err)?;
    load_project(&app, p)
}

#[tauri::command]
fn open_project(app: State<App>, path: String) -> R<ProjectView> {
    let p = Project::open(Path::new(&path)).map_err(err)?;
    load_project(&app, p)
}

fn load_project(app: &App, p: Project) -> R<ProjectView> {
    app.stop_player();
    app.sync_live(&p);
    let needs_gains = !p.loudness_valid && !p.is_empty();
    let needs_nr = !p.nr_plan().is_empty();
    *app.project.write() = Some(p);
    if needs_nr {
        // Noise-print files missing or made by an older version: rebuild them.
        let _ = start_nr_job(app, "Nettoyage mis à jour ✔");
    } else if needs_gains {
        app.schedule_gains(0);
    }
    app.bump();
    project_view(app)
}

#[tauri::command]
fn close_project(app: State<App>) -> R<()> {
    app.stop_player();
    if let Some(inp) = app.input.lock().as_mut() {
        let _ = inp.stop_recording();
    }
    *app.project.write() = None;
    app.bump();
    Ok(())
}

#[derive(Serialize)]
struct ProjectView {
    name: String,
    path: String,
    len: usize,
    sample_rate: u32,
    edit_points: Vec<usize>,
    params: Params,
    report: vox_engine::analysis::Report,
    gain_db: f32,
    lufs: f32,
    loudness_valid: bool,
    auto_enabled: bool,
    can_undo: bool,
    can_redo: bool,
    revision: u64,
    noise: Option<NoiseInfo>,
    /// Ranges with a changed volume: [start, end, gain] (0 = muted).
    gain_regions: Vec<(usize, usize, f32)>,
    music: Option<MusicView>,
    clicks: Vec<usize>,
}

#[derive(Serialize)]
struct MusicView {
    name: String,
    seconds: f32,
    volume_db: f32,
    duck_db: f32,
    looped: bool,
}

#[derive(Serialize)]
struct NoiseInfo {
    seconds: f32,
    manual: bool,
    applied: bool,
}

fn project_view(app: &App) -> R<ProjectView> {
    let g = app.project.read();
    let p = g.as_ref().ok_or("aucun projet ouvert")?;
    Ok(ProjectView {
        name: p.name.clone(),
        path: p.dir.to_string_lossy().into(),
        len: p.len(),
        sample_rate: SR,
        edit_points: p.timeline.edit_points().to_vec(),
        params: p.params.clone(),
        report: p.report.clone(),
        gain_db: p.gain_db,
        lufs: p.lufs,
        loudness_valid: p.loudness_valid,
        auto_enabled: p.auto_enabled,
        can_undo: p.can_undo(),
        can_redo: p.can_redo(),
        revision: app.revision.load(Ordering::Relaxed),
        gain_regions: p.timeline.gain_regions(),
        clicks: p.click_marks(),
        music: p.music.as_ref().map(|m| MusicView {
            name: m.settings.name.clone(),
            seconds: m.settings.frames as f32 / SR as f32,
            volume_db: m.settings.volume_db,
            duck_db: m.settings.duck_db,
            looped: m.settings.looped,
        }),
        noise: p.noise_profile.as_ref().map(|n| NoiseInfo { seconds: n.seconds, manual: n.manual, applied: p.nr_plan().is_empty() }),
    })
}

#[tauri::command]
fn get_project(app: State<App>) -> R<ProjectView> {
    project_view(&app)
}

#[tauri::command]
fn peaks(app: State<App>, start: usize, end: usize, columns: usize) -> R<Vec<f32>> {
    let tl = {
        let g = app.project.read();
        g.as_ref().ok_or("aucun projet")?.timeline.clone()
    };
    Ok(tl.peaks(start, end, columns.min(8192)).into_iter().flatten().collect())
}

// ---------------------------------------------------------------- input / recording

#[tauri::command]
fn list_inputs() -> Vec<InputDevice> {
    audio_in::list_inputs()
}

#[derive(Serialize)]
struct InputInfo {
    name: String,
    channels: u16,
    sample_rate: u32,
}

#[tauri::command]
fn select_input(app: State<App>, name: String, channel: i32) -> R<InputInfo> {
    let mut g = app.input.lock();
    if let Some(cur) = g.as_ref() {
        if cur.device.name == name {
            cur.set_channel(channel);
            return Ok(InputInfo { name: cur.device.name.clone(), channels: cur.device.channels, sample_rate: cur.device.sample_rate });
        }
        if cur.is_recording() {
            return Err("Arrête l'enregistrement avant de changer d'entrée.".into());
        }
    }
    *g = None;
    let e = InputEngine::open(&name, channel).map_err(err)?;
    let info = InputInfo { name: e.device.name.clone(), channels: e.device.channels, sample_rate: e.device.sample_rate };
    *g = Some(e);
    Ok(info)
}

#[tauri::command]
fn record_start(app: State<App>, at: usize, replace_after: bool) -> R<()> {
    app.stop_player();
    let dir = {
        let g = app.project.read();
        g.as_ref().ok_or("ouvre un projet d'abord")?.dir.clone()
    };
    let mut g = app.input.lock();
    let inp = g.as_mut().ok_or("choisis une entrée audio (ta carte son) d'abord")?;
    let stamp = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let path = dir.join("takes").join(format!("take_{stamp}_{}hz.f32", inp.device.sample_rate));
    inp.start_recording(path).map_err(err)?;
    *app.rec_target.lock() = Some((at, replace_after));
    app.bump();
    Ok(())
}

#[tauri::command]
fn record_stop(app: State<App>) -> R<()> {
    let take = {
        let mut g = app.input.lock();
        let inp = g.as_mut().ok_or("pas d'entrée audio")?;
        inp.stop_recording().map_err(err)?
    };
    let Some(take) = take else { return Ok(()) };
    let (at, replace) = app.rec_target.lock().take().unwrap_or((usize::MAX, false));
    if take.samples < (take.sample_rate as usize / 4) {
        let _ = std::fs::remove_file(&take.path);
        app.set_message("Prise trop courte, ignorée.");
        app.bump();
        return Ok(());
    }
    let (proj, live) = (app.project.clone(), app.live.clone());
    let (audio_dir, id) = {
        let mut g = proj.write();
        let p = g.as_mut().ok_or("aucun projet")?;
        (p.audio_dir(), p.reserve_id())
    };
    let sched = GainsScheduler::from(&*app);
    app.run_job("Traitement de la prise", move |prog| {
        let name = format!("Prise {id}");
        let src = prepare_source(&audio_dir, id, &name, &take.path, take.sample_rate, prog).map_err(err)?;
        let secs = src.source.len() as f32 / SR as f32;
        {
            let mut g = proj.write();
            let p = g.as_mut().ok_or("projet fermé")?;
            p.add_source(src, at, replace);
            prog("Analyse de la voix", 0.95);
            if p.auto_enabled {
                p.auto();
            } else {
                p.reanalyze();
            }
            p.save().map_err(err)?;
            live.update(|c| {
                c.params = p.params.clone();
                c.analysis = p.report.analysis.clone();
            });
        }
        let _ = std::fs::remove_file(&take.path);
        sync_nr(&proj, &live, prog)?;
        sched.schedule(0);
        Ok(format!("Prise ajoutée ({secs:.1} s), nettoyée et analysée."))
    })
}

/// Lets worker threads trigger a loudness recompute.
#[derive(Clone)]
struct GainsScheduler {
    project: Arc<RwLock<Option<Project>>>,
    gains_gen: Arc<AtomicU64>,
    live: Arc<Live>,
    revision: Arc<AtomicU64>,
}

impl From<&App> for GainsScheduler {
    fn from(a: &App) -> Self {
        Self { project: a.project.clone(), gains_gen: a.gains_gen.clone(), live: a.live.clone(), revision: a.revision.clone() }
    }
}

impl GainsScheduler {
    fn schedule(&self, delay_ms: u64) {
        let gen = self.gains_gen.fetch_add(1, Ordering::SeqCst) + 1;
        let me = self.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(delay_ms));
            if me.gains_gen.load(Ordering::SeqCst) != gen {
                return;
            }
            let (tl, params, analysis) = {
                let g = me.project.read();
                let Some(p) = g.as_ref() else { return };
                (p.timeline.clone(), p.params.clone(), p.report.analysis.clone())
            };
            let gains: Gains = compute_gains(&tl, &params, &analysis);
            if me.gains_gen.load(Ordering::SeqCst) != gen {
                return;
            }
            let mut g = me.project.write();
            if let Some(p) = g.as_mut() {
                p.set_gains(gains);
                let _ = p.save();
                me.live.update(|c| {
                    c.gain_db = p.gain_db;
                    c.bypass_gain_db = p.bypass_gain_db;
                });
                me.revision.fetch_add(1, Ordering::Relaxed);
            }
        });
    }
}

// ---------------------------------------------------------------- polling

#[derive(Serialize)]
struct Poll {
    revision: u64,
    levels: Vec<f32>,
    clipped: bool,
    input_error: Option<String>,
    recording: bool,
    rec_seconds: f32,
    live_peaks: Vec<f32>,
    playing: bool,
    play_pos: usize,
    job: Option<Job>,
    message: Option<String>,
}

#[tauri::command]
fn poll(app: State<App>, live_from: usize) -> Poll {
    let (levels, clipped, input_error, recording, rec_seconds, live_peaks) = match app.input.lock().as_ref() {
        Some(i) => {
            let (l, c) = i.take_levels();
            (l, c, i.error(), i.is_recording(), i.recorded_seconds(), i.live_peaks(live_from).into_iter().flatten().collect())
        }
        None => (vec![], false, None, false, 0.0, vec![]),
    };
    let (playing, play_pos) = {
        let mut g = app.player.lock();
        match g.as_ref() {
            Some(p) if p.is_finished() => {
                let pos = p.position();
                *g = None;
                (false, pos)
            }
            Some(p) => (true, p.position()),
            None => (false, 0),
        }
    };
    Poll {
        revision: app.revision.load(Ordering::Relaxed),
        levels,
        clipped,
        input_error,
        recording,
        rec_seconds,
        live_peaks,
        playing,
        play_pos,
        job: app.job.lock().clone(),
        message: app.message.lock().take(),
    }
}

// ---------------------------------------------------------------- playback

#[tauri::command]
fn play(app: State<App>, from: usize, to: Option<usize>) -> R<()> {
    app.stop_player();
    let tl = {
        let g = app.project.read();
        g.as_ref().ok_or("aucun projet")?.timeline.clone()
    };
    if tl.is_empty() {
        return Err("Rien à écouter : enregistre ou importe d'abord.".into());
    }
    let from = if from >= tl.len() { 0 } else { from };
    let to = to.unwrap_or(tl.len());
    let p = Player::start(tl, from, to, app.live.clone(), None, true).map_err(err)?;
    *app.player.lock() = Some(p);
    Ok(())
}

#[tauri::command]
fn stop(app: State<App>) -> usize {
    let mut g = app.player.lock();
    let pos = g.as_ref().map(|p| p.position()).unwrap_or(0);
    *g = None;
    pos
}

#[tauri::command]
fn set_bypass(app: State<App>, bypass: bool) {
    app.live.update(|c| c.bypass = bypass);
}

// ---------------------------------------------------------------- processing settings

#[tauri::command]
fn set_params(app: State<App>, params: Params, manual: bool) -> R<()> {
    let nr_changed;
    {
        let mut g = app.project.write();
        let p = g.as_mut().ok_or("aucun projet")?;
        let dc_changed = p.params.declick != params.declick || p.params.pro_db != params.pro_db;
        let print_changed = p.params.nr_db != params.nr_db || p.params.nr_sens != params.nr_sens;
        if print_changed && manual {
            p.nr_locked = true;
        }
        nr_changed = print_changed || dc_changed;
        p.params = params;
        if manual {
            p.auto_enabled = false;
        }
        p.loudness_valid = false;
        p.save().map_err(err)?;
        app.sync_live(p);
    }
    if nr_changed {
        start_nr_job(&app, "Mise à jour du retrait de bruit.")?;
    } else {
        app.schedule_gains(350);
    }
    app.bump();
    Ok(())
}

fn start_nr_job(app: &App, done: &'static str) -> R<()> {
    if app.job.lock().is_some() {
        // Runs as soon as the current operation ends (never lost).
        app.nr_pending.store(true, Ordering::SeqCst);
        app.set_message("Le retrait du bruit sera appliqué juste après l'opération en cours.");
        return Ok(());
    }
    let (proj, live) = (app.project.clone(), app.live.clone());
    let sched = GainsScheduler::from(app);
    app.run_job("Nettoyage (clics, bruit de fond)", move |prog| {
        sync_nr(&proj, &live, prog)?;
        sched.schedule(0);
        let clicks = proj.read().as_ref().map(|p| p.click_marks().len()).unwrap_or(0);
        Ok(if clicks > 0 { format!("{done} · {clicks} clics de bouche réparés") } else { done.into() })
    })
}

/// Learn the room noise on [start, end) (a passage without voice), or
/// automatically on the pauses when no range is given, then remove it.
#[tauri::command]
fn learn_noise(app: State<App>, start: Option<usize>, end: Option<usize>, apply: Option<bool>) -> R<String> {
    app.stop_player();
    let range = match (start, end) {
        (Some(a), Some(b)) if b > a => Some((a, b)),
        _ => None,
    };
    if let Some((a, b)) = range {
        if b - a < SR as usize * 3 / 10 {
            return Err("Sélectionne au moins 0,3 s de bruit seul (un passage où tu ne parles pas).".into());
        }
    }
    let msg = {
        let mut g = app.project.write();
        let p = g.as_mut().ok_or("aucun projet")?;
        if !p.learn_noise(range) {
            return Err("Impossible d'apprendre le bruit ici (passage trop court ou silencieux).".into());
        }
        p.save().map_err(err)?;
        let secs = p.noise_profile.as_ref().map(|n| n.seconds).unwrap_or(0.0);
        if range.is_some() {
            format!("Bruit appris sur ta sélection ({secs:.1} s).")
        } else {
            format!("Bruit appris automatiquement sur les pauses ({secs:.1} s).")
        }
    };
    app.sync_live(app.project.read().as_ref().unwrap());
    if apply.unwrap_or(true) {
        start_nr_job(&app, "Bruit de fond retiré sur tout l'audio ✔")?;
    }
    app.bump();
    Ok(msg)
}

/// What the noise-reduction window draws: the learned noise per frequency.
#[derive(Serialize)]
struct NoiseView {
    /// Frequencies (Hz) of the points, log-spaced 40 Hz - 20 kHz.
    freqs: Vec<f32>,
    /// Average noise level (dB) and its peaks (95th percentile, dB).
    mean_db: Vec<f32>,
    peak_db: Vec<f32>,
    seconds: f32,
    manual: bool,
    nr_db: f32,
    sens: f32,
    applied: bool,
    locked: bool,
}

#[tauri::command]
fn noise_view(app: State<App>) -> R<Option<NoiseView>> {
    let g = app.project.read();
    let p = g.as_ref().ok_or("aucun projet")?;
    let Some(prof) = p.noise_profile.as_ref() else { return Ok(None) };
    use vox_engine::noiseprint::{BINS, N};
    let pts = 160;
    let to_db = |v: &[f32], f: f32| {
        let k = ((f / SR as f32 * N as f32).round() as usize).clamp(1, BINS - 1);
        // Average a few bins around (smoother curve).
        let lo = k.saturating_sub(k / 20).max(1);
        let hi = (k + k / 20).min(BINS - 1);
        let m = v[lo..=hi].iter().sum::<f32>() / (hi - lo + 1) as f32;
        10.0 * (m + 1e-20).log10()
    };
    let freqs: Vec<f32> = (0..pts).map(|i| 40.0 * (500f32).powf(i as f32 / (pts - 1) as f32)).collect();
    let peak_src = if prof.p95.len() == BINS { &prof.p95 } else { &prof.power };
    Ok(Some(NoiseView {
        mean_db: freqs.iter().map(|&f| to_db(&prof.power, f)).collect(),
        peak_db: freqs.iter().map(|&f| to_db(peak_src, f)).collect(),
        freqs,
        seconds: prof.seconds,
        manual: prof.manual,
        nr_db: p.params.nr_db,
        sens: p.params.nr_sens,
        applied: p.nr_plan().is_empty(),
        locked: p.nr_locked,
    }))
}

/// Listen to 12 s from `at` with the given settings, without applying them:
/// mode "before" (no noise print), "after", or "removed" (only what would be
/// taken out: you should hear no voice in it).
#[tauri::command]
fn noise_preview(app: State<App>, mode: String, at: usize, nr_db: f32, sens: f32) -> R<()> {
    app.stop_player();
    let (tl, prof, dir) = {
        let g = app.project.read();
        let p = g.as_ref().ok_or("aucun projet")?;
        (p.timeline.clone(), p.noise_profile.clone().ok_or("apprends d'abord le bruit")?, p.audio_dir())
    };
    let len = tl.len();
    if len == 0 {
        return Err("Rien à écouter.".into());
    }
    let sr = SR as usize;
    let want = 12 * sr;
    let a = at.min(len.saturating_sub(want));
    let pre = a.min(sr / 2); // lead-in so the reduction is settled
    let n = (a + want).min(len) - (a - pre);
    let mut raw = vec![0f32; n];
    let mut clean = vec![0f32; n];
    tl.render_base(a - pre, &mut raw, &mut clean);
    use vox_engine::noiseprint::reduce_vec;
    let (dry, wet) = if mode == "before" {
        (raw.clone(), clean.clone())
    } else {
        (reduce_vec(&raw, &prof.thresholds(false, sens), nr_db), reduce_vec(&clean, &prof.thresholds(true, sens), nr_db))
    };
    let cut = |v: &[f32]| v[pre..].to_vec();
    let (raw, clean, dry, wet) = (cut(&raw), cut(&clean), cut(&dry), cut(&wet));
    let n = raw.len();
    let (r_raw, r_clean, r_dry, r_wet, bypass) = if mode == "removed" {
        let res: Vec<f32> = raw.iter().zip(&dry).map(|(x, y)| x - y).collect();
        (res.clone(), res.clone(), res.clone(), res, Some(true))
    } else {
        (raw, clean, dry, wet, None)
    };
    // Write the excerpt as a temporary source (nr_* files are cleaned up later).
    static COUNT: AtomicU64 = AtomicU64::new(0);
    let k = COUNT.fetch_add(1, Ordering::Relaxed);
    let name = |what: &str| format!("nr_preview_{k}_{what}.f32");
    let write = |file: &str, x: &[f32]| -> R<()> {
        let mut w = vox_engine::source::F32Writer::create(&dir.join(file)).map_err(err)?;
        w.write(x).map_err(err)?;
        w.finish().map_err(err)?;
        Ok(())
    };
    let (fr, fc, fd, fw) = (name("raw"), name("clean"), name("dry"), name("wet"));
    write(&fr, &r_raw)?;
    write(&fc, &r_clean)?;
    write(&fd, &r_dry)?;
    write(&fw, &r_wet)?;
    // Remove the previous preview files (unused now).
    if k > 0 {
        for w in ["raw", "clean", "dry", "wet"] {
            let _ = std::fs::remove_file(dir.join(format!("nr_preview_{}_{w}.f32", k - 1)));
        }
    }
    let meta = vox_engine::source::SourceMeta {
        id: u32::MAX,
        name: "preview".into(),
        len: 0,
        raw_file: fr,
        clean_file: fc,
        nr_file: Some(fd),
        nr_clean_file: Some(fw),
        nr_key: None,
        baked: false,
        clicks: vec![],
    };
    let src = Arc::new(vox_engine::source::Source::open(&dir, meta).map_err(err)?);
    let mut sources = std::collections::HashMap::new();
    sources.insert(u32::MAX, src);
    let ptl = Arc::new(vox_engine::Timeline::new(vec![vox_engine::Clip::new(u32::MAX, 0, n)], sources));
    let p = Player::start(ptl, 0, n, app.live.clone(), bypass, false).map_err(err)?;
    *app.player.lock() = Some(p);
    Ok(())
}

/// Apply the noise print with these settings to the whole project (and to
/// every future take of it).
#[tauri::command]
fn apply_noise(app: State<App>, nr_db: f32, sens: f32) -> R<()> {
    app.stop_player();
    {
        let mut g = app.project.write();
        let p = g.as_mut().ok_or("aucun projet")?;
        if p.noise_profile.is_none() {
            return Err("Apprends d'abord le bruit : sélectionne 1 à 3 s sans voix.".into());
        }
        p.params.nr_db = nr_db.clamp(0.0, 40.0);
        p.params.nr_sens = sens.clamp(0.0, 12.0);
        p.nr_locked = true;
        p.save().map_err(err)?;
        app.sync_live(p);
    }
    start_nr_job(&app, "Bruit de fond retiré sur tout l'audio ✔")?;
    app.bump();
    Ok(())
}

/// Re-apply the noise print (after a failed or interrupted update).
#[tauri::command]
fn apply_nr(app: State<App>) -> R<()> {
    app.stop_player();
    start_nr_job(&app, "Bruit de fond retiré ✔")?;
    app.bump();
    Ok(())
}

#[tauri::command]
fn run_auto(app: State<App>) -> R<()> {
    let (proj, live) = (app.project.clone(), app.live.clone());
    let sched = GainsScheduler::from(&*app);
    app.run_job("Analyse automatique", move |prog| {
        prog("Analyse de la voix", 0.3);
        let mut g = proj.write();
        let p = g.as_mut().ok_or("aucun projet")?;
        if p.is_empty() {
            return Err("rien à analyser".into());
        }
        p.auto_enabled = true;
        p.auto();
        p.save().map_err(err)?;
        live.update(|c| {
            c.params = p.params.clone();
            c.analysis = p.report.analysis.clone();
        });
        drop(g);
        sync_nr(&proj, &live, prog)?;
        sched.schedule(0);
        Ok("Réglages automatiques appliqués.".into())
    })
}

// ---------------------------------------------------------------- editing

fn edit(app: &App, f: impl FnOnce(&mut Project) -> String) -> R<String> {
    app.stop_player();
    let msg = {
        let mut g = app.project.write();
        let p = g.as_mut().ok_or("aucun projet")?;
        let m = f(p);
        p.save().map_err(err)?;
        m
    };
    app.schedule_gains(800);
    app.bump();
    Ok(msg)
}

#[tauri::command]
fn delete_range(app: State<App>, start: usize, end: usize) -> R<String> {
    edit(&app, |p| {
        p.delete(start, end);
        format!("{:.2} s supprimées", (end - start) as f32 / SR as f32)
    })
}

/// Mute [start, end), or give it its sound back if it is already muted.
#[tauri::command]
fn toggle_mute(app: State<App>, start: usize, end: usize) -> R<String> {
    edit(&app, |p| {
        if p.timeline.mean_gain(start, end) < 0.5 {
            p.set_gain(start, end, 1.0);
            "Son rétabli sur la sélection".into()
        } else {
            p.set_gain(start, end, 0.0);
            format!("{:.2} s rendues muettes", (end - start) as f32 / SR as f32)
        }
    })
}

/// Find the breaths (automatically, or like the example in [start, end))
/// and turn them down by `reduce_db` (>= 60 = mute). One undo step.
#[tauri::command]
fn find_breaths(app: State<App>, start: Option<usize>, end: Option<usize>, reduce_db: f32) -> R<()> {
    app.stop_player();
    let example = match (start, end) {
        (Some(a), Some(b)) if b > a + SR as usize / 10 => Some((a, b)),
        _ => None,
    };
    let tl = {
        let g = app.project.read();
        let p = g.as_ref().ok_or("aucun projet")?;
        if p.is_empty() {
            return Err("Enregistre d'abord un peu de voix.".into());
        }
        p.timeline.clone()
    };
    let proj = app.project.clone();
    let sched = GainsScheduler::from(&*app);
    app.run_job("Recherche des respirations", move |prog| {
        prog("Recherche des respirations", 0.1);
        let found = vox_engine::breath::find(&tl, example);
        let mut g = proj.write();
        let p = g.as_mut().ok_or("projet fermé")?;
        if !Arc::ptr_eq(&p.timeline, &tl) {
            return Err("le projet a changé pendant la recherche, relance-la.".into());
        }
        if found.is_empty() {
            return Ok(if example.is_some() {
                "Aucun son ressemblant à ta sélection trouvé.".into()
            } else {
                "Aucune respiration trouvée. Astuce : sélectionne une respiration et relance pour chercher celles qui lui ressemblent.".into()
            });
        }
        let gain = if reduce_db >= 60.0 { 0.0 } else { 10f32.powf(-reduce_db / 20.0) };
        p.set_gains_ranges(&found, gain);
        p.save().map_err(err)?;
        drop(g);
        sched.schedule(300);
        let what = if gain == 0.0 { "rendues muettes".to_string() } else { format!("baissées de {reduce_db:.0} dB") };
        Ok(format!("{} respirations {what} (en gris sur l'onde). Ctrl+Z pour annuler.", found.len()))
    })
}

/// The teleprompter text, saved next to the project.
#[tauri::command]
fn get_script(app: State<App>) -> R<String> {
    let g = app.project.read();
    let p = g.as_ref().ok_or("aucun projet")?;
    Ok(std::fs::read_to_string(p.dir.join("script.txt")).unwrap_or_default())
}

#[tauri::command]
fn set_script(app: State<App>, text: String) -> R<()> {
    let g = app.project.read();
    let p = g.as_ref().ok_or("aucun projet")?;
    std::fs::write(p.dir.join("script.txt"), text).map_err(err)
}

/// Apply a voice effect (telephone, radio, giant…) to [start, end).
#[tauri::command]
fn apply_effect(app: State<App>, start: usize, end: usize, effect: vox_engine::fx::Effect, label: String) -> R<()> {
    app.stop_player();
    if end <= start + SR as usize / 20 {
        return Err("Sélectionne d'abord le passage à transformer.".into());
    }
    let tl = {
        let g = app.project.read();
        g.as_ref().ok_or("aucun projet")?.timeline.clone()
    };
    let proj = app.project.clone();
    let sched = GainsScheduler::from(&*app);
    app.run_job("Effet de voix", move |prog| {
        prog(&format!("Effet « {label} »"), 0.2);
        let (to, samples) = vox_engine::project::render_effect(&tl, start, end, effect);
        let mut g = proj.write();
        let p = g.as_mut().ok_or("projet fermé")?;
        if !Arc::ptr_eq(&p.timeline, &tl) {
            return Err("le projet a changé pendant le calcul, relance l'effet.".into());
        }
        p.insert_baked(start, to, &samples, &label).map_err(err)?;
        p.save().map_err(err)?;
        drop(g);
        sched.schedule(300);
        Ok(format!("Effet « {label} » appliqué. Ctrl+Z pour revenir à ta voix normale."))
    })
}

#[tauri::command]
fn repair_click(app: State<App>, start: usize, end: usize) -> R<()> {
    app.stop_player();
    if end <= start + 16 {
        return Err("Sélectionne d'abord autour du clic (même grossièrement).".into());
    }
    if end - start > SR as usize * 3 {
        return Err("Sélection trop longue : prends juste autour du clic (moins de 3 s).".into());
    }
    let tl = {
        let g = app.project.read();
        g.as_ref().ok_or("aucun projet")?.timeline.clone()
    };
    let proj = app.project.clone();
    let sched = GainsScheduler::from(&*app);
    app.run_job("Réparer clic", move |prog| {
        prog("Recherche du clic", 0.3);
        let (n, samples) = vox_engine::project::render_click_repair(&tl, start, end);
        if n == 0 {
            return Ok("Aucun clic trouvé dans la sélection.".into());
        }
        let mut g = proj.write();
        let p = g.as_mut().ok_or("projet fermé")?;
        if !Arc::ptr_eq(&p.timeline, &tl) {
            return Err("le projet a changé pendant le calcul, relance.".into());
        }
        let to = start + samples.len();
        p.insert_baked(start, to, &samples, "Clic réparé").map_err(err)?;
        p.save().map_err(err)?;
        drop(g);
        sched.schedule(300);
        Ok(format!("{n} clic(s) réparé(s). Ctrl+Z pour annuler."))
    })
}

#[tauri::command]
fn crop(app: State<App>, start: usize, end: usize) -> R<String> {
    edit(&app, |p| {
        p.crop(start, end);
        "Seule la sélection est conservée".into()
    })
}

#[tauri::command]
fn undo(app: State<App>) -> R<String> {
    edit(&app, |p| if p.undo() { "Annulé".into() } else { String::new() })
}

#[tauri::command]
fn redo(app: State<App>) -> R<String> {
    edit(&app, |p| if p.redo() { "Rétabli".into() } else { String::new() })
}

#[tauri::command]
fn preview_silences(app: State<App>, max_s: f32, threshold_db: f32) -> R<Vec<usize>> {
    let g = app.project.read();
    let p = g.as_ref().ok_or("aucun projet")?;
    let s = find_silences(&p.timeline, &p.report.analysis, (max_s * SR as f32) as usize, threshold_db);
    Ok(s.into_iter().flat_map(|(a, b)| [a, b]).collect())
}

#[tauri::command]
fn shorten_silences(app: State<App>, max_s: f32, keep_s: f32, threshold_db: f32) -> R<String> {
    edit(&app, |p| {
        let (n, secs) = p.shorten_silences(max_s, keep_s, threshold_db);
        if n == 0 {
            "Aucune pause trop longue trouvée.".into()
        } else {
            format!("{n} pauses raccourcies, {secs:.1} s gagnées")
        }
    })
}

// ---------------------------------------------------------------- import / export

#[tauri::command]
fn import_audio(app: State<App>, path: String, at: usize) -> R<()> {
    app.stop_player();
    let (proj, live) = (app.project.clone(), app.live.clone());
    let sched = GainsScheduler::from(&*app);
    let (audio_dir, id) = {
        let mut g = proj.write();
        let p = g.as_mut().ok_or("aucun projet")?;
        (p.audio_dir(), p.reserve_id())
    };
    app.run_job("Import", move |prog| {
        let src = import_file(&audio_dir, id, Path::new(&path), prog).map_err(err)?;
        let secs = src.source.len() as f32 / SR as f32;
        let mut g = proj.write();
        let p = g.as_mut().ok_or("projet fermé")?;
        p.add_source(src, at, false);
        prog("Analyse de la voix", 0.95);
        if p.auto_enabled {
            p.auto();
        } else {
            p.reanalyze();
        }
        p.save().map_err(err)?;
        live.update(|c| {
            c.params = p.params.clone();
            c.analysis = p.report.analysis.clone();
        });
        drop(g);
        sync_nr(&proj, &live, prog)?;
        sched.schedule(0);
        Ok(format!("Fichier importé ({secs:.1} s)."))
    })
}

#[derive(Deserialize)]
struct ExportReq {
    path: String,
    channels: u16,
    bits: u16,
    processed: bool,
    start: Option<usize>,
    end: Option<usize>,
}

#[tauri::command]
fn default_export_path(app: State<App>) -> R<String> {
    let g = app.project.read();
    let p = g.as_ref().ok_or("aucun projet")?;
    let d = p.dir.join("exports");
    std::fs::create_dir_all(&d).map_err(err)?;
    Ok(d.join(format!("{}.wav", safe_folder_name(&p.name))).to_string_lossy().into())
}

#[tauri::command]
fn export(app: State<App>, req: ExportReq) -> R<()> {
    let proj = app.project.clone();
    app.run_job("Export", move |prog| {
        // Make sure the loudness is up to date for exactly these settings.
        let (tl, params, analysis, music) = {
            let g = proj.read();
            let p = g.as_ref().ok_or("aucun projet")?;
            (p.timeline.clone(), p.params.clone(), p.report.analysis.clone(), p.music.clone())
        };
        prog("Calcul du volume final", 0.0);
        let gains = compute_gains(&tl, &params, &analysis);
        let chain = vox_engine::Chain::new(&params, &analysis, gains.gain_db, gains.bypass_gain_db);
        let range = match (req.start, req.end) {
            (Some(a), Some(b)) if b > a => Some((a, b)),
            _ => None,
        };
        let opt = ExportOptions { channels: req.channels.clamp(1, 2), bits: if req.bits == 16 { 16 } else { 24 }, processed: req.processed, range };
        let mut path = PathBuf::from(&req.path);
        if path.extension().is_none() {
            path.set_extension("wav");
        }
        export_wav_with_music(&tl, chain, music, &path, &opt, &mut |f| prog("Export WAV", f)).map_err(err)?;
        Ok(format!("Exporté : {}", path.display()))
    })
}

// ---------------------------------------------------------------- background music

/// Add (or replace) the background music.
#[tauri::command]
fn import_music(app: State<App>, path: String) -> R<()> {
    app.stop_player();
    let (proj, live) = (app.project.clone(), app.live.clone());
    let audio_dir = {
        let g = proj.read();
        g.as_ref().ok_or("aucun projet")?.audio_dir()
    };
    app.run_job("Ajout de la musique", move |prog| {
        let m = vox_engine::music::import(&audio_dir, &PathBuf::from(&path), prog).map_err(err)?;
        let name = m.name.clone();
        let mut g = proj.write();
        let p = g.as_mut().ok_or("projet fermé")?;
        // Keep the user's mix settings when replacing a music.
        let keep = p.music.as_ref().map(|o| (o.settings.volume_db, o.settings.duck_db, o.settings.looped));
        p.set_music(Some(m)).map_err(err)?;
        if let Some((v, d, l)) = keep {
            p.set_music_mix(v, d, l).map_err(err)?;
        }
        live.update(|c| c.music = p.music.clone());
        Ok(format!("Musique ajoutée : {name} 🎵"))
    })
}

#[tauri::command]
fn set_music_mix(app: State<App>, volume_db: f32, duck_db: f32, looped: bool) -> R<()> {
    let mut g = app.project.write();
    let p = g.as_mut().ok_or("aucun projet")?;
    p.set_music_mix(volume_db, duck_db, looped).map_err(err)?;
    app.sync_live(p);
    app.bump();
    Ok(())
}

#[tauri::command]
fn remove_music(app: State<App>) -> R<()> {
    let mut g = app.project.write();
    let p = g.as_mut().ok_or("aucun projet")?;
    p.set_music(None).map_err(err)?;
    app.sync_live(p);
    app.bump();
    Ok(())
}

#[tauri::command]
fn reveal(path: String) -> R<()> {
    let p = PathBuf::from(&path);
    let dir = if p.is_dir() { p } else { p.parent().map(|d| d.to_path_buf()).unwrap_or(p) };
    #[cfg(target_os = "windows")]
    let r = std::process::Command::new("explorer").arg(dir).spawn();
    #[cfg(target_os = "macos")]
    let r = std::process::Command::new("open").arg(dir).spawn();
    #[cfg(all(unix, not(target_os = "macos")))]
    let r = std::process::Command::new("xdg-open").arg(dir).spawn();
    r.map(|_| ()).map_err(err)
}

pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .setup(|app| {
            let docs = app.path().document_dir().unwrap_or_else(|_| std::env::temp_dir());
            let projects_dir = docs.join("Vox Studio");
            let _ = std::fs::create_dir_all(&projects_dir);
            app.manage(App {
                projects_dir,
                project: Arc::new(RwLock::new(None)),
                input: Mutex::new(None),
                player: Mutex::new(None),
                live: Arc::new(Live {
                    cfg: Mutex::new(LiveCfg {
                        params: Params::default(),
                        analysis: Default::default(),
                        gain_db: 0.0,
                        bypass_gain_db: 0.0,
                        bypass: false,
                        music: None,
                    }),
                    version: AtomicU64::new(0),
                }),
                job: Arc::new(Mutex::new(None)),
                message: Arc::new(Mutex::new(None)),
                revision: Arc::new(AtomicU64::new(1)),
                nr_pending: Arc::new(AtomicBool::new(false)),
            gains_gen: Arc::new(AtomicU64::new(0)),
                rec_target: Mutex::new(None),
            });
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            home,
            import_music,
            set_music_mix,
            remove_music,
            create_project,
            open_project,
            close_project,
            get_project,
            peaks,
            list_inputs,
            select_input,
            record_start,
            record_stop,
            poll,
            play,
            stop,
            set_bypass,
            set_params,
            run_auto,
            learn_noise,
            toggle_mute,
            find_breaths,
            apply_effect,
            repair_click,
            get_script,
            set_script,
            apply_nr,
            noise_view,
            noise_preview,
            apply_noise,
            delete_range,
            crop,
            undo,
            redo,
            preview_silences,
            shorten_silences,
            import_audio,
            default_export_path,
            export,
            reveal
        ])
        .run(tauri::generate_context!())
        .expect("error while running Vox Studio");
}
