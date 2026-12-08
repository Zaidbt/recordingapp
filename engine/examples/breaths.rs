//! List the breaths found in an audio file (detection check):
//! cargo run --release -p vox-engine --example breaths -- <audio file> [example_start_s example_end_s]
use std::path::PathBuf;
use std::time::Instant;
use vox_engine::project::import_file;
use vox_engine::{breath, Project};

fn main() -> anyhow::Result<()> {
    let a: Vec<String> = std::env::args().collect();
    let dir = tempfile_dir();
    let mut p = Project::create(&dir, "b")?;
    let id = p.reserve_id();
    let src = import_file(&p.audio_dir(), id, &PathBuf::from(&a[1]), &mut |_, _| {})?;
    p.add_source(src, 0, false);
    let ex = if a.len() > 3 { Some(((a[2].parse::<f32>()? * 48000.0) as usize, (a[3].parse::<f32>()? * 48000.0) as usize)) } else { None };
    let t = Instant::now();
    let r = breath::find(&p.timeline, ex);
    println!("{} breaths in {:.1} s of audio ({:.2?})", r.len(), p.len() as f32 / 48000.0, t.elapsed());
    for (s, e) in &r {
        println!("{:7.2} - {:7.2}  ({:.0} ms)", *s as f32 / 48000.0, *e as f32 / 48000.0, (e - s) as f32 / 48.0);
    }
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

fn tempfile_dir() -> PathBuf {
    std::env::temp_dir().join(format!("vox_breaths_{}", std::process::id()))
}
