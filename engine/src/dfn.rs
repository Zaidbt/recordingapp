//! "IA pro": DeepFilterNet 3 speech enhancement (48 kHz full band).
//! Unlike a noise print, it knows what a voice is, so it also removes the
//! noise *under* the voice.

use anyhow::{anyhow, Result};
use df::tract::{DfParams, DfTract, RuntimeParams};
use ndarray::{ArrayView2, ArrayViewMut2};

/// Enhance `x` (48 kHz mono). `atten_db`: the most noise is lowered
/// (>= 40 = no limit). The output is aligned with the input.
pub fn enhance(x: &[f32], atten_db: f32, progress: &mut dyn FnMut(f32)) -> Result<Vec<f32>> {
    let lim = if atten_db >= 40.0 { 100.0 } else { atten_db.max(1.0) };
    let rp = RuntimeParams::default_with_ch(1).with_atten_lim(lim);
    let mut m = DfTract::new(DfParams::default(), &rp).map_err(|e| anyhow!("IA pro : {e}"))?;
    let hop = m.hop_size;
    let delay = m.fft_size - m.hop_size + m.lookahead * m.hop_size;
    // The model is trained on normal levels: bring quiet takes up (and back).
    let mut a: Vec<f32> = x.iter().step_by(7).map(|v| v.abs()).collect();
    let g = if a.is_empty() {
        1.0
    } else {
        let k = a.len() * 995 / 1000;
        let k = k.min(a.len() - 1);
        let (_, p, _) = a.select_nth_unstable_by(k, |p, q| p.partial_cmp(q).unwrap());
        (0.5 / p.max(1e-6)).clamp(1.0, 1000.0)
    };
    let n = x.len();
    let total = (n + delay).div_ceil(hop) * hop;
    let mut out = vec![0f32; total];
    let mut inb = vec![0f32; hop];
    for (i, o) in out.chunks_exact_mut(hop).enumerate() {
        for (k, v) in inb.iter_mut().enumerate() {
            *v = x.get(i * hop + k).map_or(0.0, |s| s * g);
        }
        let ai = ArrayView2::from_shape((1, hop), &inb[..]).unwrap();
        let bo = ArrayViewMut2::from_shape((1, hop), o).unwrap();
        m.process(ai, bo).map_err(|e| anyhow!("IA pro : {e}"))?;
        if i % 500 == 0 {
            progress((i * hop) as f32 / total as f32);
        }
    }
    progress(1.0);
    Ok(out[delay..delay + n].iter().map(|v| v / g).collect())
}
