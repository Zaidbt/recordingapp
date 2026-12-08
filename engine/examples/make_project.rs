//! Create a ready-to-open project from an audio file (used for testing the app):
//! cargo run --release -p vox-engine --example make_project -- <project dir> <name> <audio file>
use std::path::PathBuf;
use vox_engine::project::{compute_gains, import_file};
use vox_engine::Project;

fn main() -> anyhow::Result<()> {
    let a: Vec<String> = std::env::args().collect();
    let dir = PathBuf::from(&a[1]);
    let mut p = Project::create(&dir, &a[2])?;
    let id = p.reserve_id();
    let src = import_file(&p.audio_dir(), id, &PathBuf::from(&a[3]), &mut |_, _| {})?;
    p.add_source(src, 0, false);
    p.auto();
    let g = compute_gains(&p.timeline, &p.params, &p.report.analysis);
    p.set_gains(g);
    p.save()?;
    println!("ok: {:.1} s, {:?}", p.len() as f32 / 48000.0, g);
    Ok(())
}
