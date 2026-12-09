//! Process a take like the app does, with a noise print learned on a chosen span (development check).
//! cargo run --release -p vox-engine --example take_chain -- in.wav out.wav <noise_a_s> <noise_b_s> <nr_db> <sens>
use std::path::PathBuf;
use vox_engine::project::{compute_gains, export_wav, import_file};
use vox_engine::{ExportOptions, Project};

fn main() -> anyhow::Result<()> {
    let a: Vec<String> = std::env::args().collect();
    let f = |i: usize| -> f32 { a[i].parse().unwrap() };
    let dir = std::env::temp_dir().join(format!("vox_take_{}", std::process::id()));
    let mut p = Project::create(&dir, "t")?;
    let id = p.reserve_id();
    let src = import_file(&p.audio_dir(), id, &PathBuf::from(&a[1]), &mut |_, _| {})?;
    p.add_source(src, 0, false);
    p.auto();
    p.learn_noise(Some(((f(3) * 48000.0) as usize, (f(4) * 48000.0) as usize)));
    p.params.nr_db = f(5);
    p.params.nr_sens = f(6);
    if a.len() > 7 {
        p.params.pro_db = f(7);
    }
    p.nr_locked = true;
    let built = p.nr_plan().run(&mut |_, _| {})?;
    p.replace_sources(built);
    p.after_nr();
    let g = compute_gains(&p.timeline, &p.params, &p.report.analysis);
    p.gain_db = g.gain_db;
    p.bypass_gain_db = g.bypass_gain_db;
    eprintln!("params {:?}\ngains {g:?}", p.params);
    let opt = ExportOptions { channels: 1, bits: 24, processed: true, range: None };
    export_wav(&p.timeline, p.chain(), &PathBuf::from(&a[2]), &opt, &mut |_| {})?;
    let s = p.timeline.sources.values().next().unwrap();
    let out = PathBuf::from(&a[2]);
    for (n, x) in [("dry", s.dry()), ("wet", s.wet()), ("clean", s.clean())] {
        std::fs::write(out.with_extension(format!("{n}.f32")), bytemuck::cast_slice(x))?;
    }
    std::fs::remove_dir_all(&dir).ok();
    Ok(())
}
