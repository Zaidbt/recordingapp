use std::f32::consts::PI;

use vox_engine::dsp::{Limiter, SR};
use vox_engine::io::resample;
use vox_engine::project::{compute_gains, export_wav, prepare_source};
use vox_engine::source::{read_f32_file, F32Writer};
use vox_engine::{ExportOptions, Project};

/// A crude "voice": harmonic tone bursts (syllables) separated by pauses, plus noise.
fn fake_voice(seconds: f32, sr: u32) -> Vec<f32> {
    fake_voice_noise(seconds, sr, 0.002)
}

fn fake_voice_noise(seconds: f32, sr: u32, noise_amp: f32) -> Vec<f32> {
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
            (if phrase { 0.08 * syll * tone } else { 0.0 }) + noise_amp * noise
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

    // Turning it off (and the de-click) goes back to the original and removes the files.
    p.params.nr_db = 0.0;
    p.params.declick = 0.0;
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

#[test]
fn mute_keeps_length_and_undoes() {
    let (dir, mut p) = project_with(6.0, 48_000);
    let sr = 48_000usize;
    let len = p.len();
    p.set_gain(sr, 2 * sr, 0.0);
    assert_eq!(p.len(), len, "muting never changes the duration");
    assert_eq!(p.timeline.gain_regions(), vec![(sr, 2 * sr, 0.0)]);
    let mut d = vec![0f32; sr];
    let mut w = vec![0f32; sr];
    p.timeline.render(sr, &mut d, &mut w);
    // Silent after the 10 ms ramp, and before the ramp back up.
    assert!(d[500..].iter().all(|v| *v == 0.0));
    p.save().unwrap();
    drop(p);
    let mut p = Project::open(dir.path()).unwrap();
    assert_eq!(p.timeline.gain_regions().len(), 1, "mute is saved");
    assert!(p.timeline.mean_gain(sr, 2 * sr) < 0.01);
    p.set_gain(sr, 2 * sr, 1.0);
    assert!(p.undo(), "unmute can be undone");
    assert!(p.timeline.mean_gain(sr, 2 * sr) < 0.01);
    assert!(p.redo());
    assert!(p.timeline.gain_regions().is_empty());
    assert_eq!(p.timeline.clips.len(), 1, "unmuted clips merge back");
}

#[test]
fn breaths_between_phrases_are_found() {
    let sr = 48_000usize;
    let mut x = fake_voice(16.0, 48_000);
    // Add an inhale (filtered noise, 350 ms, 20 dB under the voice) at the end of each pause.
    let mut seed = 99u32;
    let mut lp = vox_engine::dsp::Biquad::identity();
    lp.set_lowpass(2500.0, 0.7);
    let mut hp = vox_engine::dsp::Biquad::identity();
    hp.set_highpass(500.0, 0.7);
    let mut truth = Vec::new();
    for k in 0..3 {
        let end = (4 * (k + 1)) * sr - sr / 20;
        let start = end - sr * 35 / 100;
        for i in start..end {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            let n = (seed >> 9) as f32 / (1u32 << 23) as f32 - 0.5;
            let t = (i - start) as f32 / (end - start) as f32;
            x[i] += 0.03 * (PI * t).sin() * hp.process(lp.process(n));
        }
        truth.push((start, end));
    }
    let dir = tempfile::tempdir().unwrap();
    let mut p = Project::create(dir.path(), "b").unwrap();
    let take = dir.path().join("take.f32");
    let mut w = F32Writer::create(&take).unwrap();
    w.write(&x).unwrap();
    w.finish().unwrap();
    let id = p.reserve_id();
    let src = prepare_source(&p.audio_dir(), id, "take", &take, 48_000, &mut |_, _| {}).unwrap();
    p.add_source(src, 0, false);
    let found = vox_engine::breath::find(&p.timeline, None);
    for (a, b) in &truth {
        assert!(found.iter().any(|(s, e)| s < b && e > a), "breath at {:.2} s not found: {found:?}", *a as f32 / sr as f32);
    }
    // Nothing inside the syllables.
    for (s, e) in &found {
        let mid = (s + e) / 2 % (4 * sr);
        assert!(mid > sr * 26 / 10, "false breath at {:.2} s", *s as f32 / sr as f32);
    }
    // "Like this one": learning from the first finds the others.
    let like = vox_engine::breath::find(&p.timeline, Some(truth[0]));
    assert!(truth.iter().all(|(a, b)| like.iter().any(|(s, e)| s < b && e > a)), "{like:?}");
}

#[test]
fn voice_effect_replaces_selection_with_tail_and_undoes() {
    use vox_engine::fx::Effect;
    use vox_engine::project::render_effect;
    let (dir, mut p) = project_with(10.0, 48_000);
    let sr = 48_000usize;
    let len = p.len();
    // Telephone: same length, no tail.
    let (to, y) = render_effect(&p.timeline, sr, 3 * sr, Effect::Telephone);
    assert_eq!((to, y.len()), (3 * sr, 2 * sr));
    p.insert_baked(sr, to, &y, "Téléphone").unwrap();
    assert_eq!(p.len(), len, "an effect never changes the duration in the middle");
    // Cathedral: the reverb rings over the next 3 s, still the same total length.
    let (to, y) = render_effect(&p.timeline, 5 * sr, 6 * sr, Effect::Cathedral);
    assert_eq!(to, 9 * sr);
    assert_eq!(y.len(), 4 * sr);
    p.insert_baked(5 * sr, to, &y, "Cathédrale").unwrap();
    assert_eq!(p.len(), len);
    // Effect audio is not touched again by the noise print.
    p.learn_noise(None);
    assert!(p.nr_plan().todo.iter().all(|s| !s.meta.baked));
    p.save().unwrap();
    drop(p);
    let mut p = Project::open(dir.path()).unwrap();
    assert_eq!(p.timeline.sources.values().filter(|s| s.meta.baked).count(), 2, "effects are saved");
    assert_eq!(p.len(), len);
    p.set_gain(0, sr, 0.5);
    assert!(p.undo());
    // Undo back to the voice without effects is possible within a session.
    let mut q = p;
    q.delete(sr, 2 * sr);
    assert!(q.undo());
    assert_eq!(q.len(), len);
}

#[test]
fn auto_keeps_the_users_noise_settings() {
    let (_dir, mut p) = project_with(8.0, 48_000);
    p.auto();
    assert!(p.learn_noise(Some((48_000 * 28 / 10, 48_000 * 39 / 10))));
    p.params.nr_db = 30.0;
    p.params.nr_sens = 12.0;
    p.nr_locked = true;
    // A new take with Auto on re-runs auto(): the user's choice must survive.
    p.auto();
    assert_eq!((p.params.nr_db, p.params.nr_sens), (30.0, 12.0));
    assert!(p.noise_profile.as_ref().unwrap().manual, "the learned print is kept");
}

#[test]
fn relearning_the_noise_cleans_a_new_take() {
    let (dir, mut p) = project_with(8.0, 48_000);
    let sr = 48_000usize;
    p.auto();
    assert!(p.learn_noise(Some((sr * 28 / 10, sr * 39 / 10))));
    p.nr_locked = true;
    let built = p.nr_plan().run(&mut |_, _| {}).unwrap();
    p.replace_sources(built);
    p.after_nr();
    // Second take, in a noisier moment (4x the noise), added at the end.
    let take = dir.path().join("take2.f32");
    let mut w = F32Writer::create(&take).unwrap();
    w.write(&fake_voice_noise(8.0, 48_000, 0.008)).unwrap();
    w.finish().unwrap();
    let id = p.reserve_id();
    let src = prepare_source(&p.audio_dir(), id, "take2", &take, 48_000, &mut |_, _| {}).unwrap();
    let at = p.len();
    p.add_source(src, at, false);
    p.auto();
    let built = p.nr_plan().run(&mut |_, _| {}).unwrap();
    p.replace_sources(built);
    p.after_nr();
    // The user learns the noise again, on a pause of the new take.
    assert!(p.learn_noise(Some((at + sr * 28 / 10, at + sr * 39 / 10))));
    let plan = p.nr_plan();
    assert!(!plan.is_empty(), "a new print must rebuild the sources");
    let built = plan.run(&mut |_, _| {}).unwrap();
    p.replace_sources(built);
    p.after_nr();
    let s2 = p.timeline.sources.get(&id).unwrap().clone();
    let (pa, pb) = (sr * 68 / 10, sr * 79 / 10);
    let want = p.params.nr_db - 2.0;
    for (name, b) in [("dry", s2.dry()), ("wet", s2.wet())] {
        let drop = level_db(&s2.raw()[pa..pb]) - level_db(&b[pa..pb]);
        assert!(drop > want, "{name}: noise of the new take only lowered by {drop:.1} dB");
    }
}

#[test]
fn background_music_is_mixed_in_stereo_and_ducks_under_the_voice() {
    let (dir, mut p) = project_with(8.0, 48_000);
    p.auto();
    // 3 s of a stereo music: 440 Hz left, 660 Hz right (it loops).
    let mpath = dir.path().join("music.wav");
    let spec = hound::WavSpec { channels: 2, sample_rate: 44_100, bits_per_sample: 16, sample_format: hound::SampleFormat::Int };
    let mut w = hound::WavWriter::create(&mpath, spec).unwrap();
    for i in 0..44_100 * 3 {
        let t = i as f32 / 44_100.0;
        w.write_sample(((2.0 * PI * 440.0 * t).sin() * 8000.0) as i16).unwrap();
        w.write_sample(((2.0 * PI * 660.0 * t).sin() * 8000.0) as i16).unwrap();
    }
    w.finalize().unwrap();
    let m = vox_engine::music::import(&p.audio_dir(), &mpath, &mut |_, _| {}).unwrap();
    p.set_music(Some(m)).unwrap();
    let g = compute_gains(&p.timeline, &p.params, &p.report.analysis);
    p.gain_db = g.gain_db;
    p.bypass_gain_db = g.bypass_gain_db;
    let out = dir.path().join("mix.wav");
    let opt = ExportOptions { channels: 2, bits: 24, processed: true, range: None };
    vox_engine::project::export_wav_with_music(&p.timeline, p.chain(), p.music.clone(), &out, &opt, &mut |_| {}).unwrap();
    let mut r = hound::WavReader::open(&out).unwrap();
    assert_eq!(r.spec().channels, 2);
    let x: Vec<f32> = r.samples::<i32>().map(|s| s.unwrap() as f32 / 8_388_608.0).collect();
    let frames = x.len() / 2;
    assert!((frames as i64 - p.len() as i64).abs() < 10, "same length as the voice");
    assert!(x.iter().all(|v| v.abs() <= 0.95), "the mix never clips");
    // L - R cancels the (centred) voice and keeps only the music.
    let side = |a: usize, b: usize| level_db(&(a..b).map(|i| x[2 * i] - x[2 * i + 1]).collect::<Vec<_>>());
    let sr = 48_000;
    let in_voice = side(sr / 2, sr * 2); // 0.5-2 s: speaking
    let in_pause = side(sr * 34 / 10, sr * 395 / 100); // end of the pause (2.6-4 s)
    assert!(in_pause > -60.0, "music audible in the pauses ({in_pause:.1} dB)");
    assert!(in_pause - in_voice > 4.0, "music dips under the voice: pause {in_pause:.1} dB, voice {in_voice:.1} dB");
    // Removing it deletes its file.
    p.set_music(None).unwrap();
    let left = std::fs::read_dir(p.audio_dir()).unwrap().filter(|e| e.as_ref().unwrap().file_name().to_string_lossy().starts_with("music_")).count();
    assert_eq!(left, 0);
}

#[test]
fn mouth_clicks_are_repaired_in_the_cleaned_files() {
    let dir = tempfile::tempdir().unwrap();
    let mut p = Project::create(dir.path(), "clicks").unwrap();
    let mut x = fake_voice(8.0, 48_000);
    // Three clicks: in a pause, inside a syllable, in another pause.
    let at = [48_000 * 3, 48_000 * 5 + 7_000, 48_000 * 7 + 12_000];
    for &t in &at {
        for i in 0..40 {
            x[t + i] += 0.25 * (-(i as f32) / 8.0).exp() * (2.0 * PI * 4000.0 * i as f32 / 48_000.0).sin();
        }
    }
    let take = dir.path().join("take.f32");
    let mut w = F32Writer::create(&take).unwrap();
    w.write(&x).unwrap();
    w.finish().unwrap();
    let id = p.reserve_id();
    let src = prepare_source(&p.audio_dir(), id, "take", &take, 48_000, &mut |_, _| {}).unwrap();
    p.add_source(src, 0, false);
    assert!(p.params.declick > 0.0, "on by default");
    let built = p.nr_plan().run(&mut |_, _| {}).unwrap();
    p.replace_sources(built);
    let s = p.timeline.sources.values().next().unwrap().clone();
    let marks = p.click_marks();
    for &t in &at {
        assert!(marks.iter().any(|&m| m.abs_diff(t) < 100), "click at {t} not found: {marks:?}");
        // The click is gone from the signal the chain reads.
        let peak = |y: &[f32]| y[t..t + 40].iter().fold(0f32, |m, v| m.max(v.abs()));
        assert!(peak(s.dry()) < 0.5 * peak(s.raw()), "click at {t} still there");
    }
    assert!(marks.len() <= 6, "few false alarms on the fake voice: {}", marks.len());
}

#[test]
fn ia_pro_cleans_the_wet_signal_and_stays_aligned() {
    let dir = tempfile::tempdir().unwrap();
    let mut p = Project::create(dir.path(), "test").unwrap();
    let take = dir.path().join("take.f32");
    let mut w = F32Writer::create(&take).unwrap();
    w.write(&fake_voice_noise(6.0, 48_000, 0.01)).unwrap();
    w.finish().unwrap();
    let id = p.reserve_id();
    let src = prepare_source(&p.audio_dir(), id, "take", &take, 48_000, &mut |_, _| {}).unwrap();
    p.add_source(src, 0, false);
    p.params.declick = 0.0;
    p.params.pro_db = 40.0;
    let plan = p.nr_plan();
    assert!(!plan.is_empty());
    let built = plan.run(&mut |_, _| {}).unwrap();
    p.replace_sources(built);
    let s = p.timeline.sources.get(&id).unwrap().clone();
    assert_eq!(s.wet().len(), s.raw().len());
    let sr = 48_000usize;
    let pause = (sr * 28 / 10, sr * 39 / 10);
    let drop = level_db(&s.raw()[pause.0..pause.1]) - level_db(&s.wet()[pause.0..pause.1]);
    assert!(drop > 15.0, "pause noise only lowered by {drop:.1} dB");
}
