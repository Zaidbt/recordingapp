use std::f32::consts::PI;

use vox_engine::dsp::{Limiter, SR};
use vox_engine::io::resample;
use vox_engine::project::{compute_gains, export_wav, prepare_source};
use vox_engine::source::{read_f32_file, F32Writer};
use vox_engine::{ExportOptions, Project};

/// A crude "voice": harmonic tone bursts (syllables) separated by pauses, plus noise.
fn fake_voice(seconds: f32, sr: u32) -> Vec<f32> {
    let n = (seconds * sr as f32) as usize;
    let mut seed = 12345u32;
    (0..n)
        .map(|i| {
            let t = i as f32 / sr as f32;
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            let noise = (seed >> 9) as f32 / (1u32 << 23) as f32 - 0.5;
            let phrase = (t % 4.0) < 2.6; // 2.6 s of speech, 1.4 s pause
            let syll = ((t * 4.0 * PI).sin()).max(0.0);
            let tone: f32 = (1..8).map(|h| (2.0 * PI * 140.0 * h as f32 * t).sin() / h as f32).sum();
            (if phrase { 0.08 * syll * tone } else { 0.0 }) + 0.002 * noise
        })
        .collect()
}

fn project_with(seconds: f32, sr: u32) -> (tempfile::TempDir, Project) {
    let dir = tempfile::tempdir().unwrap();
    let mut p = Project::create(dir.path(), "test").unwrap();
    let take = dir.path().join("take.f32");
    let mut w = F32Writer::create(&take).unwrap();
    w.write(&fake_voice(seconds, sr)).unwrap();
    w.finish().unwrap();
    let id = p.reserve_id();
    let src = prepare_source(&p.audio_dir(), id, "take", &take, sr, &mut |_, _| {}).unwrap();
    p.add_source(src, 0, false);
    (dir, p)
}

#[test]
fn resampler_keeps_a_sine_clean() {
    let x: Vec<f32> = (0..44100).map(|i| (2.0 * PI * 1000.0 * i as f32 / 44100.0).sin() * 0.5).collect();
    let mut y = Vec::new();
    resample(&x, 44100, 48000, &mut |c| {
        y.extend_from_slice(c);
        Ok(())
    })
    .unwrap();
    assert!((y.len() as i64 - 48000).abs() <= 1);
    let mut err = 0f32;
    for (i, v) in y.iter().enumerate().skip(200).take(47000) {
        let ideal = (2.0 * PI * 1000.0 * i as f32 / 48000.0).sin() * 0.5;
        err = err.max((v - ideal).abs());
    }
    assert!(err < 2e-3, "max error {err}");
}

#[test]
fn limiter_never_exceeds_ceiling() {
    let mut l = Limiter::default();
    let ceil = 0.5;
    for i in 0..48000 {
        let x = (i as f32 * 0.05).sin() * if i % 5000 < 300 { 3.0 } else { 0.4 };
        assert!(l.process(x, ceil).abs() <= ceil + 1e-6);
    }
}

#[test]
fn edits_undo_redo_and_persistence() {
    let (dir, mut p) = project_with(8.0, 48000);
    let len = p.len();
    assert_eq!(len, 8 * SR as usize);
    p.delete(48000, 96000);
    assert_eq!(p.len(), len - 48000);
    p.crop(0, 48000 * 3);
    assert_eq!(p.len(), 48000 * 3);
    assert!(p.undo());
    assert_eq!(p.len(), len - 48000);
    assert!(p.redo());
    assert_eq!(p.len(), 48000 * 3);
    p.save().unwrap();
    let q = Project::open(dir.path()).unwrap();
    assert_eq!(q.len(), 48000 * 3);
    assert_eq!(q.timeline.clips, p.timeline.clips);
}

#[test]
fn punch_and_roll_replaces_the_end() {
    let (dir, mut p) = project_with(6.0, 48000);
    let take = dir.path().join("take2.f32");
    let mut w = F32Writer::create(&take).unwrap();
    w.write(&fake_voice(2.0, 44100)).unwrap();
    w.finish().unwrap();
    let id = p.reserve_id();
    let src = prepare_source(&p.audio_dir(), id, "take2", &take, 44100, &mut |_, _| {}).unwrap();
    assert_eq!(src.source.len(), 96000); // resampled to 48 kHz
    p.add_source(src, 48000 * 4, true);
    assert_eq!(p.len(), 48000 * 6);
}

#[test]
fn auto_silences_and_export() {
    let (dir, mut p) = project_with(16.0, 48000);
    p.auto();
    assert!(p.report.analysis.speech_db > -40.0 && p.report.analysis.speech_db < -10.0);
    let before = p.len();
    let (n, secs) = p.shorten_silences(0.8, 0.4, -30.0);
    assert!(n >= 3, "pauses found: {n}");
    assert!(secs > 2.0 && p.len() < before);
    let g = compute_gains(&p.timeline, &p.params, &p.report.analysis);
    p.gain_db = g.gain_db;
    let out = dir.path().join("out.wav");
    let opt = ExportOptions { channels: 2, bits: 24, processed: true, range: None };
    export_wav(&p.timeline, p.chain(), &out, &opt, &mut |_| {}).unwrap();
    let r = hound::WavReader::open(&out).unwrap();
    assert_eq!(r.spec().channels, 2);
    assert_eq!(r.duration() as usize, p.len());
    let x: Vec<f32> = r.into_samples::<i32>().step_by(2).map(|s| s.unwrap() as f32 / 8_388_608.0).collect();
    let mut m = ebur128::EbuR128::new(1, 48000, ebur128::Mode::I).unwrap();
    m.add_frames_f32(&x).unwrap();
    let lufs = m.loudness_global().unwrap();
    assert!((lufs - g.lufs as f64).abs() < 0.5, "export {lufs} vs predicted {}", g.lufs);
    assert!(x.iter().all(|v| v.abs() <= 0.9));
    let _ = read_f32_file;
}

fn level_db(x: &[f32]) -> f32 {
    10.0 * (x.iter().map(|v| v * v).sum::<f32>() / x.len().max(1) as f32 + 1e-20).log10()
}

#[test]
fn noise_print_removes_room_noise_and_keeps_voice() {
    let (dir, mut p) = project_with(12.0, 48_000);
    let sr = 48_000usize;
    // 2.8-3.9 s is a pause in the fake voice: only room noise there.
    let (na, nb) = (sr * 28 / 10, sr * 39 / 10);
    assert!(!p.learn_noise(Some((na, na + 100))), "too short a selection must be refused");
    assert!(p.learn_noise(Some((na, nb))));
    assert!(p.noise_profile.as_ref().unwrap().manual);
    assert!(p.params.nr_db > 0.0);
    let plan = p.nr_plan();
    assert!(!plan.is_empty());
    let built = plan.run(&mut |_, _| {}).unwrap();
    p.replace_sources(built);
    p.after_nr();
    p.save().unwrap();
    assert!(p.nr_plan().is_empty(), "sources are up to date");

    let src = p.timeline.sources.values().next().unwrap().clone();
    assert_eq!(src.dry().len(), src.raw().len());
    // Another pause (6.8-7.9 s) was not used for learning: noise must drop a lot.
    let (pa, pb) = (sr * 68 / 10, sr * 79 / 10);
    let drop = level_db(&src.raw()[pa..pb]) - level_db(&src.dry()[pa..pb]);
    assert!(drop > 10.0, "room noise only lowered by {drop:.1} dB");
    // Voice (0.2-2.4 s) keeps its level.
    let (va, vb) = (sr / 5, sr * 24 / 10);
    let diff = (level_db(&src.raw()[va..vb]) - level_db(&src.dry()[va..vb])).abs();
    assert!(diff < 1.0, "voice level changed by {diff:.2} dB");

    // Persisted: reopening uses the cleaned files without rebuilding.
    drop_project(p);
    let mut p = Project::open(dir.path()).unwrap();
    assert!(p.nr_plan().is_empty());
    assert!(p.timeline.sources.values().next().unwrap().meta.nr_file.is_some());

    // Turning it off goes back to the original and removes the files.
    p.params.nr_db = 0.0;
    let built = p.nr_plan().run(&mut |_, _| {}).unwrap();
    p.replace_sources(built);
    p.save().unwrap();
    p.cleanup_files();
    let src = p.timeline.sources.values().next().unwrap().clone();
    assert!(src.meta.nr_file.is_none());
    assert_eq!(src.dry()[pa..pb], src.raw()[pa..pb]);
    let left = std::fs::read_dir(p.audio_dir()).unwrap().filter(|e| e.as_ref().unwrap().file_name().to_string_lossy().starts_with("nr_")).count();
    assert_eq!(left, 0, "unused noise-print files are deleted");
}

fn drop_project(p: Project) {
    drop(p);
}
