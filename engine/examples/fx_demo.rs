//! Render every voice effect on an audio file (listening check):
//! cargo run --release -p vox-engine --example fx_demo -- <audio> <out dir> [start_s] [len_s]
use std::path::PathBuf;
use vox_engine::fx::Effect;
use vox_engine::project::{import_file, render_effect};
use vox_engine::Project;

fn main() -> anyhow::Result<()> {
    let a: Vec<String> = std::env::args().collect();
    let out = PathBuf::from(&a[2]);
    std::fs::create_dir_all(&out)?;
    let start: f32 = a.get(3).map(|s| s.parse().unwrap()).unwrap_or(0.0);
    let dur: f32 = a.get(4).map(|s| s.parse().unwrap()).unwrap_or(8.0);
    let dir = std::env::temp_dir().join(format!("vox_fx_{}", std::process::id()));
    let mut p = Project::create(&dir, "fx")?;
    let id = p.reserve_id();
    let src = import_file(&p.audio_dir(), id, &PathBuf::from(&a[1]), &mut |_, _| {})?;
    p.add_source(src, 0, false);
    let (s, e) = ((start * 48000.0) as usize, ((start + dur) * 48000.0) as usize);
    for fx in Effect::ALL {
        let t = std::time::Instant::now();
        let (end, y) = render_effect(&p.timeline, s, e, fx);
        let name = serde_json::to_string(&fx)?.replace('"', "");
        let peak = y.iter().fold(0f32, |m, v| m.max(v.abs()));
        let rms = (y.iter().map(|v| v * v).sum::<f32>() / y.len() as f32).sqrt();
        println!("{name:14} {:6.2?} len {:.2}s (replaces {:.2}s) peak {:.2} rms {:.1} dB nan {}", t.elapsed(), y.len() as f32 / 48000.0, (end - s) as f32 / 48000.0, peak, 20.0 * rms.log10(), y.iter().any(|v| !v.is_finite()));
        let spec = hound::WavSpec { channels: 1, sample_rate: 48000, bits_per_sample: 16, sample_format: hound::SampleFormat::Int };
        let mut w = hound::WavWriter::create(out.join(format!("{name}.wav")), spec)?;
        for v in &y {
            w.write_sample((v.clamp(-1.0, 1.0) * 32767.0) as i16)?;
        }
        w.finalize()?;
    }
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}
