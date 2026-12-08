//! Mouth-click detection check on a real voice with synthetic clicks added.
//! cargo run --release -p vox-engine --example declick_test -- voice.wav [out_prefix]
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
    let peak = x.iter().fold(0f32, |m, v| m.max(v.abs()));
    // Clean voice: what is detected here are false alarms.
    for s in [3.0f32, 5.0, 7.0, 9.0] {
        let c = declick::detect(&x, s);
        println!("sens {s}: {} detections on the clean take {:?}", c.len(), c.iter().take(8).map(|c| c.0 as f32 / 48000.0).collect::<Vec<_>>());
    }
    // Add mouth clicks: 0.3-2 ms damped bursts, every ~370 ms, everywhere.
    let mut y = x.clone();
    let mut seed = 7u32;
    let mut rnd = || {
        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
        (seed >> 8) as f32 / (1u32 << 24) as f32
    };
    let mut truth = Vec::new();
    let mut t = 9000usize;
    while t + 2000 < y.len() {
        let len = (15.0 + rnd() * 80.0) as usize;
        let amp = peak * (0.08 + 0.4 * rnd());
        let f = 2500.0 + 4000.0 * rnd();
        for i in 0..len {
            let env = (-(i as f32) / (len as f32 / 3.0)).exp();
            y[t + i] += amp * env * (2.0 * std::f32::consts::PI * f * i as f32 / 48000.0).sin() * if rnd() > 0.5 { 1.0 } else { 0.8 };
        }
        truth.push((t, t + len));
        t += 12000 + (rnd() * 12000.0) as usize;
    }
    for s in [3.0f32, 5.0, 7.0, 9.0] {
        let c = declick::detect(&y, s);
        let hit = truth.iter().filter(|(a, b)| c.iter().any(|(ca, cb)| *ca <= *b && *cb >= *a)).count();
        let fa = c.iter().filter(|(ca, cb)| !truth.iter().any(|(a, b)| *ca <= *b && *cb >= *a)).count();
        let mut z = y.clone();
        declick::repair(&mut z, &c);
        // Residual click energy after repair, relative to before.
        let (mut before, mut after) = (0f64, 0f64);
        for &(a, b) in &truth {
            for i in a..b {
                before += ((y[i] - x[i]) as f64).powi(2);
                after += ((z[i] - x[i]) as f64).powi(2);
            }
        }
        println!(
            "sens {s}: found {hit}/{} clicks, {fa} false alarms, click energy left {:.1} dB",
            truth.len(),
            10.0 * (after / before.max(1e-20)).log10()
        );
        if let Some(p) = a.get(2) {
            let sp = hound::WavSpec { channels: 1, sample_rate: 48000, bits_per_sample: 32, sample_format: hound::SampleFormat::Float };
            for (name, v) in [("clicky", &y), ("fixed", &z)] {
                let mut w = hound::WavWriter::create(format!("{p}_{name}_s{s}.wav"), sp)?;
                for &v in v.iter() {
                    w.write_sample(v)?;
                }
                w.finalize()?;
            }
        }
    }
    Ok(())
}
