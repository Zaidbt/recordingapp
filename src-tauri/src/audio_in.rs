//! Microphone input: always-on level meters + gap-free recording to disk.
//!
//! The audio callback never blocks: it pushes samples into a lock-free ring
//! buffer; a writer thread drains it to a file and flushes every 0.5 s, so a
//! crash loses at most half a second of a recording.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{Sample, SizedSample};
use parking_lot::Mutex;
use serde::Serialize;
use vox_engine::source::F32Writer;

#[derive(Serialize, Clone)]
pub struct InputDevice {
    pub name: String,
    pub channels: u16,
    pub sample_rate: u32,
    pub is_default: bool,
}

pub fn list_inputs() -> Vec<InputDevice> {
    let host = cpal::default_host();
    let default = host.default_input_device().and_then(|d| d.name().ok()).unwrap_or_default();
    let mut out = Vec::new();
    if let Ok(devs) = host.input_devices() {
        for d in devs {
            let Ok(name) = d.name() else { continue };
            let Ok(cfg) = d.default_input_config() else { continue };
            out.push(InputDevice {
                is_default: name == default,
                name,
                channels: cfg.channels(),
                sample_rate: cfg.sample_rate().0,
            });
        }
    }
    out
}

/// Live peaks of the take being recorded (one min/max pair per 10 ms).
pub const LIVE_BLOCK_MS: u32 = 10;

struct Shared {
    levels: Vec<AtomicU32>,
    clipped: AtomicBool,
    channel: AtomicI32,
    recording: AtomicBool,
    producer: Mutex<Option<rtrb::Producer<f32>>>,
    rec_samples: AtomicU64,
    live: Mutex<Vec<[f32; 2]>>,
    error: Mutex<Option<String>>,
}

pub struct Take {
    pub path: PathBuf,
    pub sample_rate: u32,
    pub samples: usize,
}

pub struct InputEngine {
    pub device: InputDevice,
    shared: Arc<Shared>,
    stop_tx: mpsc::Sender<()>,
    thread: Option<JoinHandle<()>>,
    writer: Option<JoinHandle<Result<usize>>>,
    take_path: Option<PathBuf>,
}

fn store_max(a: &AtomicU32, v: f32) {
    // Non-negative floats keep their order as u32 bit patterns.
    a.fetch_max(v.to_bits(), Ordering::Relaxed);
}

fn build_stream<T>(
    dev: &cpal::Device,
    cfg: &cpal::StreamConfig,
    shared: Arc<Shared>,
) -> Result<cpal::Stream>
where
    T: SizedSample,
    f32: cpal::FromSample<T>,
{
    let ch = cfg.channels as usize;
    let err_shared = shared.clone();
    let mut peaks = vec![0f32; ch];
    let stream = dev.build_input_stream(
        cfg,
        move |data: &[T], _| {
            peaks.iter_mut().for_each(|p| *p = 0.0);
            let rec = shared.recording.load(Ordering::Relaxed);
            let sel = shared.channel.load(Ordering::Relaxed);
            let mut prod = if rec { shared.producer.try_lock() } else { None };
            for frame in data.chunks_exact(ch) {
                let mut mix = 0.0f32;
                for (c, s) in frame.iter().enumerate() {
                    let v: f32 = f32::from_sample(*s);
                    let a = v.abs();
                    if a > peaks[c] {
                        peaks[c] = a;
                    }
                    mix += v;
                }
                if let Some(Some(p)) = prod.as_deref_mut() {
                    let v = if sel >= 0 && (sel as usize) < ch {
                        f32::from_sample(frame[sel as usize])
                    } else {
                        mix / ch as f32
                    };
                    let _ = p.push(v); // ring holds 20 s: never full in practice
                }
            }
            for (c, p) in peaks.iter().enumerate() {
                store_max(&shared.levels[c], *p);
                if *p >= 0.999 {
                    shared.clipped.store(true, Ordering::Relaxed);
                }
            }
        },
        move |e| {
            *err_shared.error.lock() = Some(e.to_string());
        },
        None,
    )?;
    Ok(stream)
}

impl InputEngine {
    /// Open the device and start metering (not recording yet).
    pub fn open(name: &str, channel: i32) -> Result<Self> {
        let host = cpal::default_host();
        let dev = host
            .input_devices()?
            .find(|d| d.name().map(|n| n == name).unwrap_or(false))
            .or_else(|| host.default_input_device())
            .ok_or_else(|| anyhow!("aucune entrée audio trouvée"))?;
        let dname = dev.name().unwrap_or_default();
        let supported = dev.default_input_config()?;
        let fmt = supported.sample_format();
        let cfg: cpal::StreamConfig = supported.config();
        let device = InputDevice {
            name: dname,
            channels: cfg.channels,
            sample_rate: cfg.sample_rate.0,
            is_default: false,
        };
        let shared = Arc::new(Shared {
            levels: (0..cfg.channels).map(|_| AtomicU32::new(0)).collect(),
            clipped: AtomicBool::new(false),
            channel: AtomicI32::new(channel),
            recording: AtomicBool::new(false),
            producer: Mutex::new(None),
            rec_samples: AtomicU64::new(0),
            live: Mutex::new(Vec::new()),
            error: Mutex::new(None),
        });
        let (stop_tx, stop_rx) = mpsc::channel::<()>();
        let (ready_tx, ready_rx) = mpsc::channel::<Result<()>>();
        let sh = shared.clone();
        // cpal streams are not Send: the stream lives on its own thread.
        let thread = std::thread::spawn(move || {
            let stream = match fmt {
                cpal::SampleFormat::F32 => build_stream::<f32>(&dev, &cfg, sh),
                cpal::SampleFormat::I16 => build_stream::<i16>(&dev, &cfg, sh),
                cpal::SampleFormat::I32 => build_stream::<i32>(&dev, &cfg, sh),
                cpal::SampleFormat::U16 => build_stream::<u16>(&dev, &cfg, sh),
                cpal::SampleFormat::F64 => build_stream::<f64>(&dev, &cfg, sh),
                f => Err(anyhow!("format audio non supporté: {f:?}")),
            };
            match stream {
                Ok(s) => {
                    if let Err(e) = s.play() {
                        let _ = ready_tx.send(Err(e.into()));
                        return;
                    }
                    let _ = ready_tx.send(Ok(()));
                    let _ = stop_rx.recv();
                    drop(s);
                }
                Err(e) => {
                    let _ = ready_tx.send(Err(e));
                }
            }
        });
        ready_rx.recv().map_err(|_| anyhow!("l'entrée audio n'a pas démarré"))??;
        Ok(Self { device, shared, stop_tx, thread: Some(thread), writer: None, take_path: None })
    }

    pub fn set_channel(&self, ch: i32) {
        self.shared.channel.store(ch, Ordering::Relaxed);
    }

    /// Peak level per channel since the last call (dBFS), and whether it clipped.
    pub fn take_levels(&self) -> (Vec<f32>, bool) {
        let v = self
            .shared
            .levels
            .iter()
            .map(|a| {
                let p = f32::from_bits(a.swap(0, Ordering::Relaxed));
                20.0 * (p + 1e-9).log10()
            })
            .collect();
        (v, self.shared.clipped.swap(false, Ordering::Relaxed))
    }

    pub fn error(&self) -> Option<String> {
        self.shared.error.lock().clone()
    }

    pub fn is_recording(&self) -> bool {
        self.writer.is_some()
    }

    pub fn recorded_seconds(&self) -> f32 {
        self.shared.rec_samples.load(Ordering::Relaxed) as f32 / self.device.sample_rate as f32
    }

    /// Live take peaks from block index `from`.
    pub fn live_peaks(&self, from: usize) -> Vec<[f32; 2]> {
        let l = self.shared.live.lock();
        if from >= l.len() {
            Vec::new()
        } else {
            l[from..].to_vec()
        }
    }

    pub fn start_recording(&mut self, path: PathBuf) -> Result<()> {
        if self.writer.is_some() {
            return Ok(());
        }
        let sr = self.device.sample_rate;
        let (prod, mut cons) = rtrb::RingBuffer::<f32>::new(sr as usize * 20);
        let mut w = F32Writer::create(&path)?;
        self.shared.live.lock().clear();
        self.shared.rec_samples.store(0, Ordering::Relaxed);
        *self.shared.producer.lock() = Some(prod);
        self.shared.recording.store(true, Ordering::Relaxed);
        let shared = self.shared.clone();
        let block = (sr * LIVE_BLOCK_MS / 1000) as usize;
        self.writer = Some(std::thread::spawn(move || -> Result<usize> {
            let mut buf = Vec::with_capacity(1 << 14);
            let mut last_flush = Instant::now();
            let mut acc: Vec<f32> = Vec::with_capacity(block);
            loop {
                buf.clear();
                let n = cons.slots();
                if n > 0 {
                    if let Ok(chunk) = cons.read_chunk(n) {
                        let (a, b) = chunk.as_slices();
                        buf.extend_from_slice(a);
                        buf.extend_from_slice(b);
                        chunk.commit_all();
                    }
                    w.write(&buf)?;
                    shared.rec_samples.fetch_add(buf.len() as u64, Ordering::Relaxed);
                    let mut live = shared.live.lock();
                    for &v in &buf {
                        acc.push(v);
                        if acc.len() == block {
                            let lo = acc.iter().cloned().fold(f32::MAX, f32::min);
                            let hi = acc.iter().cloned().fold(f32::MIN, f32::max);
                            live.push([lo, hi]);
                            acc.clear();
                        }
                    }
                } else if cons.is_abandoned() {
                    break;
                } else {
                    std::thread::sleep(Duration::from_millis(15));
                }
                if last_flush.elapsed() > Duration::from_millis(500) {
                    w.flush()?;
                    last_flush = Instant::now();
                }
            }
            w.finish()
        }));
        self.take_path = Some(path);
        Ok(())
    }

    /// Stop recording; returns the finished take (file at the device rate).
    pub fn stop_recording(&mut self) -> Result<Option<Take>> {
        let Some(writer) = self.writer.take() else { return Ok(None) };
        self.shared.recording.store(false, Ordering::Relaxed);
        // Dropping the producer lets the writer drain the ring and finish.
        *self.shared.producer.lock() = None;
        let samples = writer.join().map_err(|_| anyhow!("le thread d'écriture a planté"))??;
        let path = self.take_path.take().unwrap();
        Ok(Some(Take { path, sample_rate: self.device.sample_rate, samples }))
    }
}

impl Drop for InputEngine {
    fn drop(&mut self) {
        let _ = self.stop_recording();
        let _ = self.stop_tx.send(());
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}
