mod artwork;
pub mod decoder;
pub mod dsp;
#[cfg(windows)]
mod exclusive;
pub mod media;
pub mod mixer;
pub mod output;
pub mod pcm;
pub mod source;
#[cfg(test)]
mod tests;

use crossbeam_channel::{Receiver, RecvTimeoutError, Sender};
use decoder::{DeckQueue, Src};
use mixer::{Mixer, DECKS};
use output::OutCmd;
use parking_lot::Mutex;
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tauri::ipc::{Channel, InvokeBody, Request, Response};
use tauri::{AppHandle, Manager, State};

pub struct AudioEngine {
    mixer: Arc<Mutex<Mixer>>,
    out: Mutex<Option<Sender<OutCmd>>>,
    events_tx: Sender<Value>,
    events_rx: Mutex<Option<Receiver<Value>>>,
    gens: AtomicU64,
    channel: Arc<Mutex<Option<Channel<Value>>>>,
    started: AtomicBool,
}

impl AudioEngine {
    pub fn new() -> Self {
        let (tx, rx) = crossbeam_channel::unbounded();
        Self {
            mixer: Arc::new(Mutex::new(Mixer::new(48_000.0, tx.clone()))),
            out: Mutex::new(None),
            events_tx: tx,
            events_rx: Mutex::new(Some(rx)),
            gens: AtomicU64::new(1),
            channel: Arc::new(Mutex::new(None)),
            started: AtomicBool::new(false),
        }
    }

    pub fn events(&self) -> Sender<Value> {
        self.events_tx.clone()
    }

    fn start(&self) {
        if self.started.swap(true, Ordering::SeqCst) {
            return;
        }
        let out = output::spawn(self.mixer.clone(), self.events_tx.clone());
        *self.out.lock() = Some(out);
        let rx = self.events_rx.lock().take().unwrap();
        let mixer = self.mixer.clone();
        let channel = self.channel.clone();
        let _ = std::thread::Builder::new().name("audio-events".into()).spawn(move || event_loop(rx, mixer, channel));
    }

    fn check_deck(deck: usize) -> Result<(), String> {
        if deck < DECKS { Ok(()) } else { Err("bad deck".into()) }
    }

    fn load(&self, deck: usize, src: Src, start: f64) -> Result<u64, String> {
        Self::check_deck(deck)?;
        self.start();
        let gen = self.gens.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = crossbeam_channel::unbounded();
        let mut m = self.mixer.lock();
        let q = DeckQueue::new(m.sr as u32, start.max(0.0));
        m.attach(deck, gen, q.clone(), tx, start.max(0.0));
        drop(m);
        decoder::spawn(src, q, rx, decoder::Ctx { deck, gen, events: self.events_tx.clone() }, start.max(0.0));
        Ok(gen)
    }
}

impl Default for AudioEngine {
    fn default() -> Self {
        Self::new()
    }
}

fn event_loop(rx: Receiver<Value>, mixer: Arc<Mutex<Mixer>>, channel: Arc<Mutex<Option<Channel<Value>>>>) {
    let mut last_pos = Instant::now();
    let mut idle_ticks = 0u32;
    loop {
        match rx.recv_timeout(Duration::from_millis(50)) {
            Ok(ev) => {
                if ev["type"] == "meta" {
                    let deck = ev["deck"].as_u64().unwrap_or(0) as usize;
                    let gen = ev["gen"].as_u64().unwrap_or(0);
                    let sr = ev["sampleRate"].as_u64().unwrap_or(0) as u32;
                    let ch = ev["channels"].as_u64().unwrap_or(2) as usize;
                    let bits = ev["bits"].as_u64().map(|b| b as u32);
                    mixer.lock().on_meta(deck, gen, sr, ch, bits, ev["codec"].as_str().unwrap_or(""));
                }
                if let Some(c) = channel.lock().as_ref() {
                    let _ = c.send(ev);
                }
            }
            Err(RecvTimeoutError::Disconnected) => return,
            Err(RecvTimeoutError::Timeout) => {}
        }
        if last_pos.elapsed() >= Duration::from_millis(100) {
            last_pos = Instant::now();
            let (decks, any_playing) = {
                let m = mixer.lock();
                (m.positions(), m.decks.iter().any(|d| d.playing))
            };
            if any_playing {
                idle_ticks = 0;
            } else {
                idle_ticks += 1;
            }
            if !decks.is_empty() && (any_playing || idle_ticks < 5) {
                if let Some(c) = channel.lock().as_ref() {
                    let _ = c.send(json!({ "type": "pos", "decks": decks }));
                }
            }
        }
    }
}

#[tauri::command]
pub fn audio_init(channel: Channel<Value>, state: State<AudioEngine>) -> Value {
    *state.channel.lock() = Some(channel);
    {
        let mut m = state.mixer.lock();
        for d in 0..DECKS {
            m.detach(d);
        }
        m.main = 0;
        m.master.jump(1.0);
        m.tap_enabled = false;
        m.tap.clear();
    }
    state.start();
    let sr = state.mixer.lock().sr;
    json!({ "sampleRate": sr, "decks": DECKS })
}

#[tauri::command]
pub fn audio_load(deck: usize, url: String, start: Option<f64>, state: State<AudioEngine>) -> Result<u64, String> {
    state.load(deck, Src::Url(url), start.unwrap_or(0.0))
}

#[tauri::command]
pub fn audio_load_bytes(request: Request, state: State<AudioEngine>) -> Result<u64, String> {
    let h = request.headers();
    let get = |k: &str| h.get(k).and_then(|v| v.to_str().ok()).map(|s| s.to_string());
    let deck = get("x-deck").and_then(|s| s.parse::<usize>().ok()).unwrap_or(0);
    let start = get("x-start").and_then(|s| s.parse::<f64>().ok()).unwrap_or(0.0);
    let ct = get("x-type").filter(|s| !s.is_empty());
    let InvokeBody::Raw(data) = request.body() else { return Err("expected raw body".into()) };
    state.load(deck, Src::Bytes(Arc::new(data.clone()), ct), start)
}

fn op_unload(m: &mut Mixer, deck: usize) -> Result<(), String> {
    AudioEngine::check_deck(deck)?;
    m.detach(deck);
    Ok(())
}

fn op_play(m: &mut Mixer, deck: usize) -> Result<(), String> {
    AudioEngine::check_deck(deck)?;
    let d = &mut m.decks[deck];
    if d.q.is_none() {
        return Err("no source".into());
    }
    d.playing = true;
    d.ended = false;
    let src_rate = d.src_rate;
    if src_rate > 0 && !m.exact && m.match_rate && !m.any_playing_except(deck) && src_rate as f64 != m.sr {
        let (lo, hi) = m.device_rates;
        if lo == 0 || (src_rate >= lo && src_rate <= hi) {
            m.want_rate = Some(src_rate);
        }
    }
    Ok(())
}

fn op_pause(m: &mut Mixer, deck: usize) -> Result<(), String> {
    AudioEngine::check_deck(deck)?;
    m.pause(deck);
    Ok(())
}

fn op_seek(m: &mut Mixer, deck: usize, time: f64) -> Result<(), String> {
    AudioEngine::check_deck(deck)?;
    if !time.is_finite() {
        return Err("bad time".into());
    }
    m.seek(deck, time.max(0.0));
    Ok(())
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct DeckOpts {
    volume: Option<f64>,
    rate: Option<f64>,
    preserves_pitch: Option<bool>,
    muted: Option<bool>,
}

fn op_set_deck(m: &mut Mixer, deck: usize, opts: DeckOpts) -> Result<(), String> {
    AudioEngine::check_deck(deck)?;
    m.set_deck(deck, opts.volume, opts.rate, opts.preserves_pitch, opts.muted);
    Ok(())
}

fn op_main(m: &mut Mixer, deck: usize) -> Result<(), String> {
    AudioEngine::check_deck(deck)?;
    if m.main != deck {
        let old = m.main;
        m.capture_tail(old);
        m.main = deck;
        m.decks[old].xf.jump(0.0);
    }
    Ok(())
}

fn with_param<F: FnOnce(&mut mixer::Param, u64, f64)>(m: &mut Mixer, target: &str, f: F) -> Result<(), String> {
    let clock = m.clock;
    let sr = m.sr;
    let p = match target {
        "master" => &mut m.master,
        t => {
            let deck: usize = t.parse().map_err(|_| "bad target".to_string())?;
            AudioEngine::check_deck(deck)?;
            &mut m.decks[deck].xf
        }
    };
    f(p, clock, sr);
    Ok(())
}

fn op_fade(m: &mut Mixer, target: &str, curve: Vec<f64>, delay: f64, duration: f64) -> Result<(), String> {
    let curve: Vec<f64> = curve.into_iter().filter(|v| v.is_finite()).collect();
    with_param(m, target, |p, clock, sr| {
        let start = clock + (delay.max(0.0) * sr) as u64;
        p.schedule(curve, start, (duration.max(0.0) * sr) as u64);
    })
}

fn op_param(m: &mut Mixer, target: &str, value: f64, smooth: bool) -> Result<(), String> {
    if !value.is_finite() {
        return Err("bad value".into());
    }
    with_param(m, target, |p, _, _| if smooth { p.set(value) } else { p.jump(value) })
}

fn apply_op(m: &mut Mixer, op: &Value) -> Result<(), String> {
    let deck = op["deck"].as_u64().unwrap_or(0) as usize;
    let target = op["target"].as_str().unwrap_or("master");
    match op["cmd"].as_str().unwrap_or("") {
        "unload" => op_unload(m, deck),
        "play" => op_play(m, deck),
        "pause" => op_pause(m, deck),
        "seek" => op_seek(m, deck, op["time"].as_f64().unwrap_or(f64::NAN)),
        "set_deck" => op_set_deck(m, deck, serde_json::from_value(op["opts"].clone()).map_err(|e| e.to_string())?),
        "main" => op_main(m, deck),
        "fade" => op_fade(
            m,
            target,
            serde_json::from_value(op["curve"].clone()).map_err(|e| e.to_string())?,
            op["delay"].as_f64().unwrap_or(0.0),
            op["duration"].as_f64().unwrap_or(0.0),
        ),
        "param" => op_param(m, target, op["value"].as_f64().unwrap_or(f64::NAN), op["smooth"].as_bool().unwrap_or(true)),
        c => Err(format!("unknown op {c}")),
    }
}

#[tauri::command]
pub fn audio_batch(ops: Vec<Value>, state: State<AudioEngine>) -> Result<(), String> {
    let mut m = state.mixer.lock();
    let mut errs = Vec::new();
    for op in &ops {
        if let Err(e) = apply_op(&mut m, op) {
            errs.push(e);
        }
    }
    if errs.is_empty() { Ok(()) } else { Err(errs.join("; ")) }
}

#[tauri::command]
pub fn audio_unload(deck: usize, state: State<AudioEngine>) -> Result<(), String> {
    op_unload(&mut state.mixer.lock(), deck)
}

#[tauri::command]
pub fn audio_play(deck: usize, state: State<AudioEngine>) -> Result<(), String> {
    op_play(&mut state.mixer.lock(), deck)
}

#[tauri::command]
pub fn audio_pause(deck: usize, state: State<AudioEngine>) -> Result<(), String> {
    op_pause(&mut state.mixer.lock(), deck)
}

#[tauri::command]
pub fn audio_seek(deck: usize, time: f64, state: State<AudioEngine>) -> Result<(), String> {
    op_seek(&mut state.mixer.lock(), deck, time)
}

#[tauri::command]
pub fn audio_set_deck(deck: usize, opts: DeckOpts, state: State<AudioEngine>) -> Result<(), String> {
    op_set_deck(&mut state.mixer.lock(), deck, opts)
}

#[tauri::command]
pub fn audio_main(deck: usize, state: State<AudioEngine>) -> Result<(), String> {
    op_main(&mut state.mixer.lock(), deck)
}

#[tauri::command]
pub fn audio_fade(target: String, curve: Vec<f64>, delay: f64, duration: f64, state: State<AudioEngine>) -> Result<(), String> {
    op_fade(&mut state.mixer.lock(), &target, curve, delay, duration)
}

#[tauri::command]
pub fn audio_param(target: String, value: f64, smooth: Option<bool>, state: State<AudioEngine>) -> Result<(), String> {
    op_param(&mut state.mixer.lock(), &target, value, smooth.unwrap_or(true))
}

#[tauri::command]
pub fn audio_dsp(config: dsp::DspConfig, state: State<AudioEngine>) {
    state.mixer.lock().configure_dsp(config);
}

#[tauri::command]
pub fn audio_options(match_rate: Option<bool>, state: State<AudioEngine>) {
    if let Some(v) = match_rate {
        state.mixer.lock().match_rate = v;
    }
}

#[tauri::command]
pub fn audio_reopen(state: State<AudioEngine>) {
    if let Some(o) = state.out.lock().as_ref() {
        let _ = o.send(OutCmd::Reopen);
    }
}

#[tauri::command]
pub fn audio_exclusive(enabled: bool, state: State<AudioEngine>) -> bool {
    state.start();
    if let Some(o) = state.out.lock().as_ref() {
        let _ = o.send(OutCmd::Exclusive(enabled));
    }
    cfg!(windows)
}

#[tauri::command]
pub fn audio_tap(enabled: bool, state: State<AudioEngine>) {
    let mut m = state.mixer.lock();
    m.tap_enabled = enabled;
    m.tap_cap = m.sr as usize * 2;
    if !enabled {
        m.tap.clear();
    }
}

#[tauri::command]
pub fn audio_tap_read(state: State<AudioEngine>) -> Response {
    let (data, sr) = {
        let mut m = state.mixer.lock();
        (std::mem::take(&mut m.tap), m.sr as f32)
    };
    let mut bytes = Vec::with_capacity(4 + data.len() * 4);
    bytes.extend_from_slice(&sr.to_le_bytes());
    for v in data {
        bytes.extend_from_slice(&v.to_le_bytes());
    }
    Response::new(bytes)
}

fn peaks_response(r: Result<(f64, Vec<f32>), String>) -> Result<Response, String> {
    let (d, p) = r?;
    let mut bytes = Vec::with_capacity(8 + p.len() * 4);
    bytes.extend_from_slice(&d.to_le_bytes());
    for v in p {
        bytes.extend_from_slice(&v.to_le_bytes());
    }
    Ok(Response::new(bytes))
}

#[tauri::command]
pub async fn audio_peaks(url: String) -> Result<Response, String> {
    let r = tauri::async_runtime::spawn_blocking(move || decoder::compute_peaks(Src::Url(url)))
        .await
        .map_err(|e| e.to_string())?;
    peaks_response(r)
}

#[tauri::command]
pub async fn audio_peaks_bytes(request: Request<'_>) -> Result<Response, String> {
    let ct = request.headers().get("x-type").and_then(|v| v.to_str().ok()).map(|s| s.to_string());
    let InvokeBody::Raw(data) = request.body() else { return Err("expected raw body".into()) };
    let data = Arc::new(data.clone());
    let r = tauri::async_runtime::spawn_blocking(move || decoder::compute_peaks(Src::Bytes(data, ct)))
        .await
        .map_err(|e| e.to_string())?;
    peaks_response(r)
}

#[tauri::command]
pub fn media_metadata(
    app: AppHandle,
    title: String,
    artist: String,
    album: String,
    artwork: Option<String>,
    artwork_data: Option<String>,
    duration: Option<f64>,
) {
    let custom = artwork_data.and_then(|data| {
        let dir = app.path().app_cache_dir().ok()?.join("artwork");
        artwork::store(&dir, &data)
    });
    let artwork = custom.or(artwork);
    let _ = app.run_on_main_thread(move || media::set_metadata(title, artist, album, artwork, duration));
}

#[tauri::command]
pub fn media_playback(app: AppHandle, state: String, position: Option<f64>) {
    let _ = app.run_on_main_thread(move || media::set_playback(state, position));
}

pub fn setup(app: &tauri::App) {
    let engine = app.state::<AudioEngine>();
    let events = engine.events();
    if let Some(w) = app.get_webview_window("main") {
        media::init(&w, events);
    }
}
