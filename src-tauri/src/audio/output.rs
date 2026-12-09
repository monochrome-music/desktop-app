use super::mixer::Mixer;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, SampleFormat, SizedSample, StreamConfig};
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender};
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub enum OutCmd {
    Reopen,
}

pub fn spawn(mixer: Arc<Mutex<Mixer>>, events: Sender<Value>) -> Sender<OutCmd> {
    let (tx, rx) = crossbeam_channel::unbounded();
    let _ = std::thread::Builder::new().name("audio-out".into()).spawn(move || run(mixer, events, rx));
    tx
}

fn device_key(d: &cpal::Device) -> String {
    d.id().map(|i| i.to_string()).unwrap_or_default()
}

struct Choice {
    config: StreamConfig,
    format: SampleFormat,
    range: (u32, u32),
}

fn rank(f: SampleFormat) -> u8 {
    match f {
        SampleFormat::F32 => 0,
        SampleFormat::I32 => 1,
        SampleFormat::I24 => 2,
        SampleFormat::F64 => 3,
        SampleFormat::I16 => 4,
        SampleFormat::U16 => 5,
        _ => 9,
    }
}

fn choose(dev: &cpal::Device, want: Option<u32>) -> Option<Choice> {
    let def = dev.default_output_config().ok()?;
    let def_rate = def.sample_rate();
    let mut lo = u32::MAX;
    let mut hi = 0;
    let mut best: Option<(u8, cpal::SupportedStreamConfigRange)> = None;
    let target = want.unwrap_or(def_rate);
    if let Ok(ranges) = dev.supported_output_configs() {
        for r in ranges {
            if r.channels() < 1 {
                continue;
            }
            lo = lo.min(r.min_sample_rate());
            hi = hi.max(r.max_sample_rate());
            if target < r.min_sample_rate() || target > r.max_sample_rate() {
                continue;
            }
            let score = rank(r.sample_format()) * 4 + if r.channels() == 2 { 0 } else if r.channels() > 2 { 1 } else { 2 };
            if best.as_ref().map(|(s, _)| score < *s).unwrap_or(true) {
                best = Some((score, r));
            }
        }
    }
    if lo == u32::MAX {
        lo = def_rate;
        hi = def_rate;
    }
    if let Some((_, r)) = best {
        let fmt = r.sample_format();
        if rank(fmt) < 9 {
            let ch = r.channels();
            return Some(Choice {
                config: StreamConfig { channels: ch, sample_rate: target, buffer_size: cpal::BufferSize::Default },
                format: fmt,
                range: (lo, hi),
            });
        }
    }
    Some(Choice { config: def.config(), format: def.sample_format(), range: (lo, hi) })
}

fn build<T>(
    dev: &cpal::Device,
    config: &StreamConfig,
    mixer: Arc<Mutex<Mixer>>,
    broken: Arc<AtomicBool>,
) -> Result<cpal::Stream, String>
where
    T: SizedSample + FromSample<f32>,
{
    let ch = config.channels as usize;
    let mut scratch: Vec<f32> = Vec::new();
    let b2 = broken.clone();
    dev.build_output_stream::<T, _, _>(
        config.clone(),
        move |data: &mut [T], info: &cpal::OutputCallbackInfo| {
            let frames = data.len() / ch.max(1);
            if scratch.len() < frames * 2 {
                scratch.resize(frames * 2, 0.0);
            }
            let ts = info.timestamp();
            let lat = ts.playback.duration_since(ts.callback).as_secs_f64();
            {
                let mut m = mixer.lock();
                m.device_latency = lat;
                m.render(&mut scratch, frames);
            }
            for f in 0..frames {
                let l = scratch[f * 2];
                let r = scratch[f * 2 + 1];
                let o = &mut data[f * ch..f * ch + ch];
                if ch == 1 {
                    o[0] = T::from_sample((l + r) * 0.5);
                } else {
                    o[0] = T::from_sample(l);
                    o[1] = T::from_sample(r);
                    for s in o.iter_mut().skip(2) {
                        *s = T::from_sample(0.0f32);
                    }
                }
            }
        },
        move |e: cpal::Error| {
            match e.kind() {
                cpal::ErrorKind::Xrun | cpal::ErrorKind::DeviceChanged => {}
                _ => b2.store(true, Ordering::Relaxed),
            }
        },
        None,
    )
    .map_err(|e| e.to_string())
}

fn open(
    host: &cpal::Host,
    want: Option<u32>,
    mixer: &Arc<Mutex<Mixer>>,
    broken: &Arc<AtomicBool>,
) -> Option<(cpal::Stream, String, u32)> {
    let dev = host.default_output_device()?;
    let key = device_key(&dev);
    let mut attempts: Vec<Option<u32>> = vec![want];
    if want.is_some() {
        attempts.push(None);
    }
    for w in attempts {
        let Some(c) = choose(&dev, w) else { continue };
        let sr = c.config.sample_rate;
        {
            let mut m = mixer.lock();
            m.device_rates = c.range;
            m.set_sample_rate(sr as f64);
        }
        let r = match c.format {
            SampleFormat::F32 => build::<f32>(&dev, &c.config, mixer.clone(), broken.clone()),
            SampleFormat::F64 => build::<f64>(&dev, &c.config, mixer.clone(), broken.clone()),
            SampleFormat::I32 => build::<i32>(&dev, &c.config, mixer.clone(), broken.clone()),
            SampleFormat::I24 => build::<cpal::I24>(&dev, &c.config, mixer.clone(), broken.clone()),
            SampleFormat::I16 => build::<i16>(&dev, &c.config, mixer.clone(), broken.clone()),
            SampleFormat::U16 => build::<u16>(&dev, &c.config, mixer.clone(), broken.clone()),
            SampleFormat::U8 => build::<u8>(&dev, &c.config, mixer.clone(), broken.clone()),
            SampleFormat::I8 => build::<i8>(&dev, &c.config, mixer.clone(), broken.clone()),
            _ => Err("unsupported sample format".into()),
        };
        match r {
            Ok(s) => {
                if s.play().is_ok() {
                    return Some((s, key, sr));
                }
            }
            Err(e) => eprintln!("audio output build failed: {e}"),
        }
    }
    None
}

fn run(mixer: Arc<Mutex<Mixer>>, events: Sender<Value>, rx: Receiver<OutCmd>) {
    let host = cpal::default_host();
    let broken = Arc::new(AtomicBool::new(false));
    let mut want: Option<u32> = None;
    let mut cur: Option<(cpal::Stream, String, u32)> = None;
    let mut last_check = Instant::now();
    let mut fail_backoff = Duration::from_millis(500);
    loop {
        if cur.is_none() || broken.swap(false, Ordering::Relaxed) {
            drop(cur.take());
            cur = open(&host, want, &mixer, &broken);
            match &cur {
                Some((_, _, sr)) => {
                    fail_backoff = Duration::from_millis(500);
                    let _ = events.send(json!({ "type": "device", "sampleRate": sr }));
                }
                None => {
                    let _ = events.send(json!({ "type": "device", "error": "no output device" }));
                    std::thread::sleep(fail_backoff);
                    fail_backoff = (fail_backoff * 2).min(Duration::from_secs(5));
                    continue;
                }
            }
        }
        let pending = mixer.lock().want_rate.take();
        if let Some(r) = pending {
            if cur.as_ref().map(|c| c.2 != r).unwrap_or(true) {
                want = Some(r);
                cur = None;
                continue;
            }
        }
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(OutCmd::Reopen) => {
                cur = None;
            }
            Err(RecvTimeoutError::Disconnected) => return,
            Err(RecvTimeoutError::Timeout) => {}
        }
        if last_check.elapsed() > Duration::from_secs(2) {
            last_check = Instant::now();
            let now = host.default_output_device().map(|d| device_key(&d));
            if let (Some(n), Some(c)) = (now, cur.as_ref()) {
                if n != c.1 {
                    cur = None;
                }
            }
        }
    }
}
