//! Playback through the processing chain, in real time.
//! A render thread runs the chain ~80 ms ahead into a lock-free ring; the
//! audio callback only copies samples out. Settings changes apply live.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

use anyhow::{anyhow, Result};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, SizedSample};
use parking_lot::Mutex;
use vox_engine::{Analysis, Chain, Params, Timeline};

/// Settings shared with the render thread.
#[derive(Clone)]
pub struct LiveCfg {
    pub params: Params,
    pub analysis: Analysis,
    pub gain_db: f32,
    pub bypass_gain_db: f32,
    pub bypass: bool,
}

pub struct Live {
    pub cfg: Mutex<LiveCfg>,
    pub version: AtomicU64,
}

impl Live {
    pub fn update(&self, f: impl FnOnce(&mut LiveCfg)) {
        f(&mut self.cfg.lock());
        self.version.fetch_add(1, Ordering::Relaxed);
    }
}

pub struct Player {
    stop: Arc<AtomicBool>,
    pub finished: Arc<AtomicBool>,
    played: Arc<AtomicU64>,
    from: usize,
    dev_sr: u32,
    thread: Option<JoinHandle<()>>,
}

fn build<T>(
    dev: &cpal::Device,
    cfg: &cpal::StreamConfig,
    mut cons: rtrb::Consumer<f32>,
    played: Arc<AtomicU64>,
) -> Result<cpal::Stream>
where
    T: SizedSample + FromSample<f32>,
{
    let ch = cfg.channels as usize;
    let s = dev.build_output_stream(
        cfg,
        move |out: &mut [T], _| {
            let mut n = 0u64;
            for frame in out.chunks_exact_mut(ch) {
                let v = match cons.pop() {
                    Ok(v) => {
                        n += 1;
                        v
                    }
                    Err(_) => 0.0,
                };
                for s in frame.iter_mut() {
                    *s = T::from_sample(v);
                }
            }
            played.fetch_add(n, Ordering::Relaxed);
        },
        |e| eprintln!("output stream error: {e}"),
        None,
    )?;
    Ok(s)
}

impl Player {
    /// Play [from, to) of `tl` through the chain described by `live`.
    /// `force_bypass`: Some(true) plays the original whatever the A/B switch says.
    pub fn start(tl: Arc<Timeline>, from: usize, to: usize, live: Arc<Live>, force_bypass: Option<bool>) -> Result<Self> {
        let host = cpal::default_host();
        let dev = host.default_output_device().ok_or_else(|| anyhow!("aucune sortie audio"))?;
        let supported = dev.default_output_config()?;
        let fmt = supported.sample_format();
        let cfg: cpal::StreamConfig = supported.config();
        let dev_sr = cfg.sample_rate.0;
        let stop = Arc::new(AtomicBool::new(false));
        let finished = Arc::new(AtomicBool::new(false));
        let played = Arc::new(AtomicU64::new(0));
        let (ready_tx, ready_rx) = mpsc::channel::<Result<()>>();
        let (st, fin, pl) = (stop.clone(), finished.clone(), played.clone());
        let to = to.min(tl.len());
        let thread = std::thread::spawn(move || {
            let ring = (dev_sr as usize / 10).max(4096); // ~100 ms
            let (mut prod, cons) = rtrb::RingBuffer::<f32>::new(ring);
            let stream = match fmt {
                cpal::SampleFormat::F32 => build::<f32>(&dev, &cfg, cons, pl),
                cpal::SampleFormat::I16 => build::<i16>(&dev, &cfg, cons, pl),
                cpal::SampleFormat::I32 => build::<i32>(&dev, &cfg, cons, pl),
                cpal::SampleFormat::U16 => build::<u16>(&dev, &cfg, cons, pl),
                f => Err(anyhow!("format de sortie non supporté: {f:?}")),
            };
            let stream = match stream.and_then(|s| s.play().map(|_| s).map_err(Into::into)) {
                Ok(s) => s,
                Err(e) => {
                    let _ = ready_tx.send(Err(e));
                    return;
                }
            };
            let _ = ready_tx.send(Ok(()));

            let (mut chain, mut ver) = {
                let c = live.cfg.lock();
                let mut ch = Chain::new(&c.params, &c.analysis, c.gain_db, c.bypass_gain_db);
                ch.bypass = force_bypass.unwrap_or(c.bypass);
                (ch, live.version.load(Ordering::Relaxed))
            };
            const BLOCK: usize = 1024;
            let mut orig = vec![0f32; BLOCK];
            let mut raw = vec![0f32; BLOCK];
            let mut clean = vec![0f32; BLOCK];
            let mut pos = from;
            // Streaming cubic resampler 48 kHz -> device rate.
            let step = 48_000.0 / dev_sr as f64;
            let mut hist: Vec<f32> = vec![0.0; 3];
            let mut t = 1.0f64;
            let mut produced_total = 0u64;
            let mut done_rendering = false;
            while !st.load(Ordering::Relaxed) {
                let v = live.version.load(Ordering::Relaxed);
                if v != ver {
                    let c = live.cfg.lock();
                    chain.configure(&c.params, &c.analysis, c.gain_db, c.bypass_gain_db);
                    chain.bypass = force_bypass.unwrap_or(c.bypass);
                    ver = v;
                }
                if !done_rendering && prod.slots() >= (BLOCK as f64 / step) as usize + 8 {
                    let n = if pos < to { {
                        let m = BLOCK.min(to - pos);
                        tl.render3(pos, Some(&mut orig[..m]), &mut raw[..m], &mut clean[..m])
                    } } else { 0 };
                    if n == 0 {
                        done_rendering = true;
                        continue;
                    }
                    pos += n;
                    for i in 0..n {
                        hist.push(chain.process(orig[i], raw[i], clean[i]));
                    }
                    // hist[k] is input sample k; produce outputs while 4 points are available.
                    while (t.floor() as usize) + 2 < hist.len() {
                        let i = t.floor() as usize;
                        let f = (t - i as f64) as f32;
                        let (y0, y1, y2, y3) = (hist[i - 1], hist[i], hist[i + 1], hist[i + 2]);
                        let c1 = 0.5 * (y2 - y0);
                        let c2 = y0 - 2.5 * y1 + 2.0 * y2 - 0.5 * y3;
                        let c3 = 0.5 * (y3 - y0) + 1.5 * (y1 - y2);
                        let _ = prod.push(((c3 * f + c2) * f + c1) * f + y1);
                        produced_total += 1;
                        t += step;
                    }
                    let keep_from = (t.floor() as usize).saturating_sub(1);
                    hist.drain(..keep_from);
                    t -= keep_from as f64;
                } else if done_rendering {
                    if pl_done(&fin, produced_total, &prod) {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                } else {
                    std::thread::sleep(Duration::from_millis(4));
                }
            }
            drop(stream);
        });
        ready_rx.recv().map_err(|_| anyhow!("la lecture n'a pas démarré"))??;
        Ok(Self { stop, finished, played, from, dev_sr, thread: Some(thread) })
    }

    /// Current playback position on the timeline (48 kHz samples).
    pub fn position(&self) -> usize {
        let p = self.played.load(Ordering::Relaxed) as f64 * 48_000.0 / self.dev_sr as f64;
        self.from + p as usize
    }

    pub fn is_finished(&self) -> bool {
        self.finished.load(Ordering::Relaxed)
    }
}

fn pl_done(fin: &AtomicBool, _produced: u64, prod: &rtrb::Producer<f32>) -> bool {
    // Finished once the callback has drained the ring.
    if prod.slots() == prod.buffer().capacity() {
        fin.store(true, Ordering::Relaxed);
        true
    } else {
        false
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}
