//! AI noise reduction (RNNoise neural network, pure-Rust port).
//! Runs once per source; the strength is then a real-time mix of raw/clean.

use anyhow::Result;
use nnnoiseless::DenoiseState;

use crate::source::F32Writer;

const FRAME: usize = DenoiseState::FRAME_SIZE; // 480 samples = 10 ms at 48 kHz

/// Delay introduced by RNNoise, compensated so raw and clean stay aligned.
pub const DELAY: usize = FRAME;

/// Denoise `input` (48 kHz mono) and write exactly `input.len()` aligned samples.
pub fn denoise(input: &[f32], out: &mut F32Writer, progress: &mut dyn FnMut(f32)) -> Result<()> {
    let mut st = DenoiseState::new();
    let mut inb = [0f32; FRAME];
    let mut outb = [0f32; FRAME];
    let mut to_skip = DELAY;
    let mut written = 0usize;
    let total = input.len();
    let mut pos = 0usize;
    let mut chunk = Vec::with_capacity(1 << 16);
    while written < total {
        for i in 0..FRAME {
            let idx = pos + i;
            inb[i] = if idx < total { input[idx] * 32768.0 } else { 0.0 };
        }
        pos += FRAME;
        st.process_frame(&mut outb, &inb);
        let mut start = 0;
        if to_skip > 0 {
            start = to_skip.min(FRAME);
            to_skip -= start;
        }
        for &v in &outb[start..] {
            if written < total {
                chunk.push(v / 32768.0);
                written += 1;
            }
        }
        if chunk.len() >= 1 << 16 {
            out.write(&chunk)?;
            chunk.clear();
            progress(written as f32 / total.max(1) as f32);
        }
    }
    out.write(&chunk)?;
    progress(1.0);
    Ok(())
}
