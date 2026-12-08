//! List detected mouth clicks: cargo run --example declick_list -- file.wav sens
use vox_engine::declick;
fn main() -> anyhow::Result<()> {
    let a: Vec<String> = std::env::args().collect();
    let mut r = hound::WavReader::open(&a[1])?;
    let spec = r.spec();
    let ch = spec.channels as usize;
    let scale = (1i64 << (spec.bits_per_sample - 1)) as f32;
    let all: Vec<f32> = match spec.sample_format {
        hound::SampleFormat::Int => r.samples::<i32>().map(|s| s.unwrap() as f32 / scale).collect(),
        hound::SampleFormat::Float => r.samples::<f32>().map(|s| s.unwrap()).collect(),
    };
    let x: Vec<f32> = all.chunks(ch).map(|f| f[0]).collect();
    for (s, e) in declick::detect(&x, a[2].parse()?) {
        println!("{} {}", s, e);
    }
    Ok(())
}
