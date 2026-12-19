use super::mixer::Mixer;
use super::output::OutCmd;
use super::pcm::{candidate_rates, source_precision, Converter, PcmFormat};
use crossbeam_channel::{Receiver, Sender, TryRecvError};
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Arc;
use wasapi::{
    calculate_period_100ns, initialize_mta, AudioClient, Device, DeviceEnumerator, DeviceEventCallbacks, DeviceState,
    Direction, DisconnectReason, EventCallbacks, Role, SampleType, StreamMode, WasapiError, WaveFormat,
};
use windows::core::{w, HRESULT};
use windows::Win32::Foundation::{E_INVALIDARG, E_OUTOFMEMORY};
use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
use windows::Win32::Media::Audio::{
    AUDCLNT_E_BUFFER_ERROR, AUDCLNT_E_BUFFER_SIZE_ERROR, AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED, AUDCLNT_E_CPUUSAGE_EXCEEDED,
    AUDCLNT_E_DEVICE_INVALIDATED, AUDCLNT_E_DEVICE_IN_USE, AUDCLNT_E_ENDPOINT_CREATE_FAILED,
    AUDCLNT_E_EXCLUSIVE_MODE_NOT_ALLOWED, AUDCLNT_E_INVALID_DEVICE_PERIOD, AUDCLNT_E_OUT_OF_ORDER,
    AUDCLNT_E_RESOURCES_INVALIDATED, AUDCLNT_E_SERVICE_NOT_RUNNING, AUDCLNT_E_UNSUPPORTED_FORMAT,
    ENDPOINT_HARDWARE_SUPPORT_VOLUME,
};
use windows::Win32::System::Com::{CoUninitialize, CLSCTX_ALL};
use windows::Win32::System::Threading::{AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW};

pub enum Exit {
    Closed,
    Disabled,
    Reopen,
    Failed(&'static str, String),
}

const DEFAULT_CHANGED: u8 = 1;
const LOST: u8 = 2;
const FORMAT_CHANGED: u8 = 3;
const SERVICE_DOWN: u8 = 4;
const SESSION_LOST: u8 = 5;

const E_NOTFOUND: HRESULT = HRESULT(0x8007_0490_u32 as i32);

fn hresult(e: &WasapiError) -> Option<HRESULT> {
    match e {
        WasapiError::Windows(w) | WasapiError::RegisterNotifications(w) => Some(w.code()),
        _ => None,
    }
}

fn classify(e: &WasapiError) -> &'static str {
    match hresult(e) {
        Some(h) if h == AUDCLNT_E_DEVICE_IN_USE => "busy",
        Some(h) if h == AUDCLNT_E_EXCLUSIVE_MODE_NOT_ALLOWED => "not-allowed",
        Some(h)
            if h == AUDCLNT_E_UNSUPPORTED_FORMAT
                || h == E_INVALIDARG
                || h == AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED
                || h == AUDCLNT_E_INVALID_DEVICE_PERIOD
                || h == AUDCLNT_E_BUFFER_SIZE_ERROR =>
        {
            "format"
        }
        Some(h)
            if h == AUDCLNT_E_DEVICE_INVALIDATED
                || h == AUDCLNT_E_ENDPOINT_CREATE_FAILED
                || h == AUDCLNT_E_SERVICE_NOT_RUNNING
                || h == AUDCLNT_E_RESOURCES_INVALIDATED
                || h == E_NOTFOUND =>
        {
            "unavailable"
        }
        Some(h) if h == AUDCLNT_E_CPUUSAGE_EXCEEDED || h == E_OUTOFMEMORY => "resources",
        Some(h) if h == AUDCLNT_E_BUFFER_ERROR || h == AUDCLNT_E_OUT_OF_ORDER => "stream",
        _ => match e {
            WasapiError::UnsupportedFormat | WasapiError::UnsupportedSubformat(_) => "format",
            WasapiError::EventTimeout => "stalled",
            WasapiError::DeviceNotFound(_) | WasapiError::IllegalDeviceState(_) => "unavailable",
            _ => "error",
        },
    }
}

fn fail(e: &WasapiError) -> Exit {
    Exit::Failed(classify(e), e.to_string())
}

fn is_lost(e: &WasapiError) -> bool {
    hresult(e).map(|h| h == AUDCLNT_E_DEVICE_INVALIDATED || h == AUDCLNT_E_RESOURCES_INVALIDATED).unwrap_or(false)
}

pub fn run(mixer: &Arc<Mutex<Mixer>>, events: &Sender<Value>, rx: &Receiver<OutCmd>) -> Exit {
    std::thread::scope(|s| {
        let h = std::thread::Builder::new().name("audio-exclusive".into()).spawn_scoped(s, || {
            let com = initialize_mta().is_ok();
            let mut idx = 0u32;
            let mmcss = unsafe { AvSetMmThreadCharacteristicsW(w!("Pro Audio"), &mut idx) }.ok();
            let r = session(mixer, events, rx);
            mixer.lock().exact = false;
            if let Some(h) = mmcss {
                let _ = unsafe { AvRevertMmThreadCharacteristics(h) };
            }
            if com {
                unsafe { CoUninitialize() };
            }
            r
        });
        match h {
            Ok(h) => h.join().unwrap_or_else(|_| {
                mixer.lock().exact = false;
                Exit::Failed("error", "exclusive thread panicked".into())
            }),
            Err(e) => Exit::Failed("error", e.to_string()),
        }
    })
}

struct HwVolume {
    ep: IAudioEndpointVolume,
    orig_db: f32,
    orig_mute: bool,
    range: (f32, f32),
    last: f64,
}

impl HwVolume {
    fn new(device: &Device) -> Option<Self> {
        unsafe {
            let ep: IAudioEndpointVolume = device.as_immdevice().Activate(CLSCTX_ALL, None).ok()?;
            if ep.QueryHardwareSupport().ok()? & ENDPOINT_HARDWARE_SUPPORT_VOLUME == 0 {
                return None;
            }
            let (mut lo, mut hi, mut step) = (0f32, 0f32, 0f32);
            ep.GetVolumeRange(&mut lo, &mut hi, &mut step).ok()?;
            let orig_db = ep.GetMasterVolumeLevel().ok()?;
            let orig_mute = ep.GetMute().ok()?.as_bool();
            Some(Self { ep, orig_db, orig_mute, range: (lo, hi), last: -1.0 })
        }
    }

    fn set(&mut self, g: f64) {
        if (g - self.last).abs() < 1e-4 {
            return;
        }
        self.last = g;
        unsafe {
            if g <= 1e-4 {
                let _ = self.ep.SetMute(true, std::ptr::null());
                return;
            }
            let db = (self.orig_db as f64 + 20.0 * g.min(1.0).log10()).clamp(self.range.0 as f64, self.range.1 as f64);
            let _ = self.ep.SetMasterVolumeLevel(db as f32, std::ptr::null());
            let _ = self.ep.SetMute(self.orig_mute, std::ptr::null());
        }
    }
}

impl Drop for HwVolume {
    fn drop(&mut self) {
        unsafe {
            let _ = self.ep.SetMasterVolumeLevel(self.orig_db, std::ptr::null());
            let _ = self.ep.SetMute(self.orig_mute, std::ptr::null());
        }
    }
}

fn wave_format(fmt: PcmFormat, rate: u32, ch: usize) -> WaveFormat {
    let kind = if fmt.is_float() { SampleType::Float } else { SampleType::Int };
    WaveFormat::new(fmt.store_bits(), fmt.valid_bits(), kind, rate as usize, ch, None)
}

fn init(client: &mut AudioClient, fmt: &WaveFormat, period: i64) -> Result<(), WasapiError> {
    client.initialize_client(fmt, Direction::Render, StreamMode::EventsExclusive { period_hns: period }, None)
}

fn open_stream(device: &Device, fmt: &WaveFormat) -> Result<AudioClient, WasapiError> {
    let mut client = device.get_iaudioclient()?;
    let (def, _) = client.get_device_period()?;
    let period = client.calculate_aligned_period_near(def.max(200_000), Some(128), fmt)?;
    match init(&mut client, fmt, period) {
        Ok(()) => Ok(client),
        Err(e) if hresult(&e) == Some(AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED) => {
            let frames = client.get_buffer_size()?;
            let mut client = device.get_iaudioclient()?;
            init(&mut client, fmt, calculate_period_100ns(frames as i64, fmt.get_samplespersec() as i64))?;
            Ok(client)
        }
        Err(e) if hresult(&e) == Some(AUDCLNT_E_INVALID_DEVICE_PERIOD) => {
            let mut client = device.get_iaudioclient()?;
            let period = client.calculate_aligned_period_near(def, Some(128), fmt)?;
            init(&mut client, fmt, period)?;
            Ok(client)
        }
        Err(e) => Err(e),
    }
}

fn negotiate(device: &Device, rate: u32, ch: usize) -> Result<(AudioClient, WaveFormat, PcmFormat), WasapiError> {
    let probe = device.get_iaudioclient()?;
    let mut chans = vec![ch.max(1), 2];
    if let Ok(mix) = probe.get_mixformat() {
        chans.push(mix.get_nchannels() as usize);
    }
    chans.dedup();
    let mut last = WasapiError::UnsupportedFormat;
    for r in candidate_rates(rate) {
        for &c in chans.iter() {
            for pf in PcmFormat::ALL {
                let wf = wave_format(pf, r, c);
                if let Err(e) = probe.is_supported(&wf, wasapi::ShareMode::Exclusive) {
                    if !matches!(classify(&e), "format" | "error") {
                        return Err(e);
                    }
                }
                let Ok(accepted) = probe.is_supported_exclusive_with_quirks(&wf) else { continue };
                match open_stream(device, &accepted) {
                    Ok(client) => return Ok((client, accepted, pf)),
                    Err(e) if classify(&e) == "format" => last = e,
                    Err(e) => return Err(e),
                }
            }
        }
    }
    Err(last)
}

struct Source {
    rate: u32,
    ch: usize,
    bits: Option<u32>,
    lossless: bool,
}

fn status(name: &str, fmt: PcmFormat, rate: u32, out_ch: usize, src: Option<&Source>, hw: bool, soft: bool) -> Value {
    let resampled = src.map(|s| s.rate != rate).unwrap_or(false);
    let bit_perfect = !soft && src
        .map(|s| {
            s.lossless
                && !resampled
                && s.bits.map(|b| b <= 24 && b <= fmt.precision()).unwrap_or(false)
                && (s.ch == out_ch || (s.ch == 1 && out_ch == 2))
        })
        .unwrap_or(false);
    json!({
        "type": "device",
        "mode": "exclusive",
        "sampleRate": rate,
        "channels": out_ch,
        "format": fmt.name(),
        "bits": fmt.valid_bits(),
        "srcRate": src.map(|s| s.rate),
        "srcBits": src.and_then(|s| s.bits),
        "lossless": src.map(|s| s.lossless),
        "resampled": resampled,
        "bitPerfect": bit_perfect,
        "hwVolume": hw,
        "softVolume": soft,
        "device": name,
    })
}

fn session(mixer: &Arc<Mutex<Mixer>>, events: &Sender<Value>, rx: &Receiver<OutCmd>) -> Exit {
    let enumerator = match DeviceEnumerator::new() {
        Ok(e) => e,
        Err(e) => return fail(&e),
    };
    let device = match enumerator.get_default_device(Direction::Render) {
        Ok(d) => d,
        Err(e) => return fail(&e),
    };
    match device.get_state() {
        Ok(DeviceState::Active) => {}
        Ok(_) => return Exit::Failed("unavailable", "device not active".into()),
        Err(e) => return fail(&e),
    }
    let id = device.get_id().unwrap_or_default();
    let name = device.get_friendlyname().unwrap_or_default();
    let signal = Arc::new(AtomicU8::new(0));
    let mut cbs = DeviceEventCallbacks::new();
    {
        let s = signal.clone();
        cbs.set_default_device_callback(move |dir, role, _| {
            if dir == Direction::Render && role == Role::Console {
                let _ = s.compare_exchange(0, DEFAULT_CHANGED, Ordering::Relaxed, Ordering::Relaxed);
            }
        });
    }
    {
        let (s, id) = (signal.clone(), id.clone());
        cbs.set_device_removed_callback(move |d| {
            if d == id {
                s.store(LOST, Ordering::Relaxed);
            }
        });
    }
    {
        let (s, id) = (signal.clone(), id.clone());
        cbs.set_device_state_callback(move |d, st| {
            if d == id && st != DeviceState::Active {
                s.store(LOST, Ordering::Relaxed);
            }
        });
    }
    let _dev_reg = enumerator.register_notification_callback(cbs).ok();

    let (src, idle_rate) = {
        let m = mixer.lock();
        (m.exact_source(), m.sr as u32)
    };
    let mut src_gen = src.map(|s| s.4);
    let mut src = src.map(|s| Source { rate: s.0, ch: s.1, bits: s.2, lossless: s.3 });
    let want = src.as_ref().map(|s| (s.rate, s.ch)).unwrap_or((idle_rate, 2));
    let (client, wf, pf) = match negotiate(&device, want.0, want.1) {
        Ok(v) => v,
        Err(e) => return fail(&e),
    };
    let rate = wf.get_samplespersec();
    let out_ch = wf.get_nchannels() as usize;
    let block = wf.get_blockalign() as usize;
    let frames = match client.get_buffer_size() {
        Ok(f) => f as usize,
        Err(e) => return fail(&e),
    };
    let handle = match client.set_get_eventhandle() {
        Ok(h) => h,
        Err(e) => return fail(&e),
    };
    let render = match client.get_audiorenderclient() {
        Ok(r) => r,
        Err(e) => return fail(&e),
    };
    let _session_reg = client.get_audiosessioncontrol().ok().and_then(|ctl| {
        let s = signal.clone();
        let mut cb = EventCallbacks::new();
        cb.set_disconnected_callback(move |reason| {
            let v = match reason {
                DisconnectReason::FormatChanged => FORMAT_CHANGED,
                DisconnectReason::ServerShutdown => SERVICE_DOWN,
                DisconnectReason::SessionLogoff | DisconnectReason::SessionDisconnected => SESSION_LOST,
                _ => LOST,
            };
            s.store(v, Ordering::Relaxed);
        });
        ctl.register_session_notification(cb).ok()
    });

    let mut hw = HwVolume::new(&device);
    let mut precision = src.as_ref().map(|s| source_precision(s.bits, s.lossless, rate != s.rate)).unwrap_or(24);
    let mut conv = Converter::new(pf, precision);
    let mut buf = vec![0f32; frames * out_ch];
    let mut bytes: Vec<u8> = Vec::with_capacity(frames * block);
    {
        let mut m = mixer.lock();
        m.want_rate = None;
        m.set_sample_rate(rate as f64);
        m.exact = true;
        m.device_latency = 2.0 * frames as f64 / rate as f64;
        if let Some(h) = hw.as_mut() {
            h.set(m.exact_gain());
        }
    }
    conv.write(&buf, &mut bytes);
    if let Err(e) = render.write_to_device(&bytes, None) {
        return fail(&e);
    }
    if let Err(e) = client.start_stream() {
        return fail(&e);
    }
    let _ = events.send(status(&name, pf, rate, out_ch, src.as_ref(), hw.is_some(), false));

    let mut fed = false;
    let mut soft_gain = 1.0f64;
    let mut soft = false;
    let exit = loop {
        let (mut off, mut reopen) = (false, false);
        loop {
            match rx.try_recv() {
                Ok(OutCmd::Exclusive(v)) => off = !v,
                Ok(OutCmd::Reopen) => reopen = true,
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return Exit::Closed,
            }
        }
        if off {
            break Exit::Disabled;
        }
        if reopen {
            break Exit::Reopen;
        }
        match signal.swap(0, Ordering::Relaxed) {
            DEFAULT_CHANGED | LOST | FORMAT_CHANGED => break Exit::Reopen,
            SERVICE_DOWN => break Exit::Failed("unavailable", "audio service stopped".into()),
            SESSION_LOST => break Exit::Failed("unavailable", "session disconnected".into()),
            _ => {}
        }
        match handle.wait_for_event(2000) {
            Ok(()) => fed = true,
            Err(_) if fed => break Exit::Reopen,
            Err(e) => break fail(&e),
        }
        let (cur, vol) = {
            let mut m = mixer.lock();
            m.render_exact(&mut buf, frames, out_ch);
            (m.exact_source(), m.exact_gain().clamp(0.0, 1.0))
        };
        if hw.is_none() {
            if vol < 1.0 || soft_gain < 1.0 {
                for f in 0..frames {
                    let g = (soft_gain + (vol - soft_gain) * (f + 1) as f64 / frames as f64) as f32;
                    buf[f * out_ch..(f + 1) * out_ch].iter_mut().for_each(|v| *v *= g);
                }
            }
            soft_gain = vol;
            if (vol < 1.0) != soft {
                soft = vol < 1.0;
                if soft {
                    conv.dither = !pf.is_float();
                } else {
                    conv.set_source(precision);
                }
                let _ = events.send(status(&name, pf, rate, out_ch, src.as_ref(), false, soft));
            }
        }
        conv.write(&buf, &mut bytes);
        if let Err(e) = render.write_to_device(&bytes, None) {
            break if is_lost(&e) { Exit::Reopen } else { fail(&e) };
        }
        if let Some(h) = hw.as_mut() {
            h.set(vol);
        }
        let Some((r, c, bits, lossless, gen)) = cur else { continue };
        if (r, c) != want {
            bytes.iter_mut().for_each(|b| *b = 0);
            for _ in 0..2 {
                if handle.wait_for_event(500).is_err() || render.write_to_device(&bytes, None).is_err() {
                    break;
                }
            }
            break Exit::Reopen;
        }
        if src_gen != Some(gen) || src.as_ref().map(|s| s.bits != bits || s.lossless != lossless).unwrap_or(true) {
            src_gen = Some(gen);
            src = Some(Source { rate: r, ch: c, bits, lossless });
            precision = source_precision(bits, lossless, rate != r);
            if !soft {
                conv.set_source(precision);
            }
            let _ = events.send(status(&name, pf, rate, out_ch, src.as_ref(), hw.is_some(), soft));
        }
    };
    let _ = client.stop_stream();
    exit
}
