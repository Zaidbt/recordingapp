//! Compare noise-print thresholds on a file (development check).
//! cargo run --release -p vox-engine --example nr_compare -- <audio> <out dir> <noise_start_s> <noise_end_s>
use std::path::PathBuf;
use vox_engine::noiseprint::{learn, reduce_vec};
use vox_engine::project::import_file;
use vox_engine::Project;

fn main() -> anyhow::Result<()> {
    let a: Vec<String> = std::env::args().collect();
    let out = PathBuf::from(&a[2]);
    std::fs::create_dir_all(&out)?;
    let (ns, ne): (f32, f32) = (a[3].parse()?, a[4].parse()?);
    let dir = std::env::temp_dir().join(format!("vox_nrc_{}", std::process::id()));
    let mut p = Project::create(&dir, "n")?;
    let id = p.reserve_id();
    let src = import_file(&p.audio_dir(), id, &PathBuf::from(&a[1]), &mut |_, _| {})?;
    p.add_source(src, 0, false);
    let prof = learn(&p.timeline, Some(((ns * 48000.0) as usize, (ne * 48000.0) as usize))).unwrap();
    let s = p.timeline.sources.values().next().unwrap().clone();
    let raw = s.raw().to_vec();
    let cases: Vec<(String, f32, f32)> = [(0.0, 30.0), (3.0, 30.0), (6.0, 30.0), (9.0, 30.0), (12.0, 30.0), (6.0, 40.0), (12.0, 40.0)]
        .iter()
        .map(|&(s, r)| (format!("s{s}_r{r}"), s, r))
        .collect();
    let w = |name: &str, x: &[f32]| std::fs::write(out.join(format!("{name}.f32")), bytemuck::cast_slice(x));
    w("raw", &raw)?;
    for (name, sens, red) in cases {
        let y = reduce_vec(&raw, &prof.thresholds(false, sens), red);
        w(&name, &y)?;
    }
    // AI-denoised signal (what the chain mostly plays at denoise 98 %).
    let clean = s.clean().to_vec();
    w("clean", &clean)?;
    for sens in [6.0f32, 12.0] {
        let y = reduce_vec(&clean, &prof.thresholds(true, sens), 30.0);
        w(&format!("clean_wetprof_s{sens}"), &y)?;
        let y = reduce_vec(&clean, &prof.thresholds(false, sens), 30.0);
        w(&format!("clean_rawprof_s{sens}"), &y)?;
    }
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}
