//! End-to-end check without the UI:
//! cargo run --release -p vox-engine --example process_file -- input.wav output.wav
//! Imports a file, runs Auto, shortens long pauses, exports, and prints measurements.

use std::path::PathBuf;
use std::time::Instant;

use vox_engine::project::{self, compute_gains, export_wav, import_file};
use vox_engine::{ExportOptions, Project};

fn frame_db(x: &[f32]) -> Vec<f32> {
    x.chunks(1024).map(|c| 10.0 * (c.iter().map(|v| v * v).sum::<f32>() / c.len() as f32 + 1e-12).log10()).collect()
}

fn pct(mut v: Vec<f32>, p: f32) -> f32 {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v[((v.len() - 1) as f32 * p) as usize]
}

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let input = PathBuf::from(&args[1]);
    let output = PathBuf::from(&args[2]);
    let dir = std::env::temp_dir().join(format!("vox_demo_{}", std::process::id()));
    let mut p = Project::create(&dir, "demo")?;
    let t0 = Instant::now();
    let id = p.reserve_id();
    let src = import_file(&p.audio_dir(), id, &input, &mut |_, _| {})?;
    println!("import + denoise: {:.2?} for {:.1} s of audio", t0.elapsed(), src.source.len() as f32 / 48000.0);

    // RNNoise alignment check: best cross-correlation lag between raw and clean.
    {
        let (r, c) = (src.source.raw(), src.source.clean());
        let n = r.len().min(48000 * 8);
        let mut best = (f32::MIN, 0i32);
        for lag in -960i32..=960 {
            let mut s = 0.0;
            for i in 2000..n - 2000 {
                s += r[i] * c[(i as i32 + lag) as usize];
            }
            if s > best.0 {
                best = (s, lag);
            }
        }
        println!("raw/clean alignment lag: {} samples (0 = aligned)", best.1);
    }

    p.add_source(src, 0, false);
    let t1 = Instant::now();
    p.auto();
    println!("analysis: {:.2?}  {:#?}", t1.elapsed(), p.report);
    println!("auto params: {:#?}", p.params);
    if std::env::var("NO_NR").is_err() {
        let t = Instant::now();
        let plan = p.nr_plan();
        let built = plan.run(&mut |_, _| {})?;
        p.replace_sources(built);
        p.after_nr();
        println!("noise print: -{:.1} dB / sens {} ({:.2?})", p.params.nr_db, p.params.nr_sens, t.elapsed());
    } else {
        p.params.nr_db = 0.0;
    }
    let before = p.len();
    let (n, secs) = if std::env::var("KEEP_PAUSES").is_ok() { (0, 0.0) } else { p.shorten_silences(0.8, 0.45, -32.0) };
    println!("pauses shortened: {n}, removed {secs:.2} s ({:.1} -> {:.1} s)", before as f32 / 48e3, p.len() as f32 / 48e3);

    let t2 = Instant::now();
    let g = compute_gains(&p.timeline, &p.params, &p.report.analysis);
    p.gain_db = g.gain_db;
    p.bypass_gain_db = g.bypass_gain_db;
    println!("loudness gains: {g:?} ({:.2?})", t2.elapsed());

    let t3 = Instant::now();
    let opt = ExportOptions { channels: 1, bits: 24, processed: true, range: None };
    export_wav(&p.timeline, p.chain(), &output, &opt, &mut |_| {})?;
    println!("export: {:.2?}", t3.elapsed());
    let raw_out = output.with_file_name("raw_reference.wav");
    export_wav(&p.timeline, p.chain(), &raw_out, &ExportOptions { processed: false, ..opt }, &mut |_| {})?;

    for (label, f) in [("original (edited)", &raw_out), ("processed", &output)] {
        let mut r = hound::WavReader::open(f)?;
        let x: Vec<f32> = r.samples::<i32>().map(|s| s.unwrap() as f32 / 8_388_608.0).collect();
        let mut m = ebur128::EbuR128::new(1, 48000, ebur128::Mode::I | ebur128::Mode::TRUE_PEAK)?;
        m.add_frames_f32(&x)?;
        let db = frame_db(&x);
        println!(
            "{label:>18}: {:.1} LUFS, true peak {:.1} dBTP, noise floor {:.1} dB, voice {:.1} dB, SNR {:.1} dB",
            m.loudness_global()?,
            20.0 * m.true_peak(0)?.log10(),
            pct(db.clone(), 0.08),
            pct(db.clone(), 0.75),
            pct(db.clone(), 0.75) - pct(db, 0.08)
        );
        // First 3 s are room noise only (test files start with a pause).
        let seg = &x[24000..48000 * 3 - 24000];
        let nl = 10.0 * (seg.iter().map(|v| v * v).sum::<f32>() / seg.len() as f32 + 1e-12).log10();
        println!("{:>18}  room noise alone (0.5-2.5 s): {nl:.1} dB", "");
    }
    let _ = project::SR;
    std::fs::remove_dir_all(&dir).ok();
    Ok(())
}
