use serde_json::{json, Value};
use std::{
    collections::VecDeque,
    io::{Error, ErrorKind, Read, Result as IoResult, Write},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{channel, Receiver, RecvTimeoutError, Sender},
        Arc,
    },
    time::{Duration, Instant},
};

const CLIENT_ID: &str = "1534975256723456110";
const SITE: &str = "https://monochrome.st";
const LOGO: &str = "https://monochrome.st/assets/512.png";
const IDLE_POLL: Duration = Duration::from_secs(5);
const RECONNECT: Duration = Duration::from_secs(5);
const REPLY_TIMEOUT: Duration = Duration::from_secs(5);
const RATE_WINDOW: Duration = Duration::from_secs(20);
const RATE_LIMIT: usize = 5;
const MAX_FRAME: usize = 1 << 20;
const MAX_IMAGE: usize = 256;
const MAX_URL: usize = 512;

const OP_HANDSHAKE: u32 = 0;
const OP_FRAME: u32 = 1;
const OP_CLOSE: u32 = 2;
const OP_PING: u32 = 3;
const OP_PONG: u32 = 4;

#[cfg(target_os = "windows")]
type Pipe = std::fs::File;
#[cfg(not(target_os = "windows"))]
type Pipe = std::os::unix::net::UnixStream;

#[derive(Clone, serde::Deserialize)]
struct Button {
    label: String,
    url: String,
}

#[derive(Clone, serde::Deserialize)]
struct Card {
    name: Option<String>,
    status: u8,
    details: Option<String>,
    details_url: Option<String>,
    state: Option<String>,
    state_url: Option<String>,
    large_text: Option<String>,
    large_url: Option<String>,
    badge: bool,
    badge_url: Option<String>,
    progress: bool,
    buttons: Vec<Button>,
}

#[derive(Clone, serde::Deserialize)]
pub struct Song {
    title: String,
    artist: String,
    album: Option<String>,
    artwork: String,
    url: Option<String>,
    position: f64,
    duration: f64,
    playing: bool,
    card: Option<Card>,
    #[serde(skip, default = "now_ms")]
    at: i64,
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

enum Msg {
    Song(Song),
    Clear,
    Enabled(bool),
}

pub struct Discord {
    tx: Sender<Msg>,
    enabled: Arc<AtomicBool>,
}

impl Discord {
    pub fn new() -> Self {
        let (tx, rx) = channel();
        std::thread::spawn(move || run(rx, connect));
        Self { tx, enabled: Arc::new(AtomicBool::new(true)) }
    }

    pub fn enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    pub fn set_enabled(&self, on: bool) {
        self.enabled.store(on, Ordering::Relaxed);
        let _ = self.tx.send(Msg::Enabled(on));
    }
}

#[tauri::command]
pub fn discord_update_song(song: Song, state: tauri::State<Discord>) {
    let _ = state.tx.send(Msg::Song(song));
}

#[tauri::command]
pub fn discord_clear(state: tauri::State<Discord>) {
    let _ = state.tx.send(Msg::Clear);
}

struct Presence {
    song: Option<Song>,
    enabled: bool,
    shown: bool,
    dirty: bool,
}

impl Presence {
    fn apply(&mut self, msg: Msg) {
        match msg {
            Msg::Song(s) => self.song = Some(s),
            Msg::Clear => self.song = None,
            Msg::Enabled(on) => self.enabled = on,
        }
        self.dirty = self.shown || self.visible().is_some();
    }

    fn visible(&self) -> Option<&Song> {
        self.song.as_ref().filter(|s| self.enabled && s.playing)
    }

    fn lost(&mut self) {
        self.shown = false;
        self.dirty = self.visible().is_some();
    }
}

fn run(rx: Receiver<Msg>, open: impl Fn() -> Option<Conn>) {
    let mut conn: Option<Conn> = None;
    let mut state = Presence { song: None, enabled: true, shown: false, dirty: false };
    let mut retry = Instant::now();
    let mut sent: VecDeque<Instant> = VecDeque::new();
    let mut nonce = 0u64;
    loop {
        let now = Instant::now();
        while sent.front().is_some_and(|t| now.duration_since(*t) >= RATE_WINDOW) {
            sent.pop_front();
        }
        let mut wait = IDLE_POLL;
        if state.dirty {
            wait = Duration::ZERO;
            if conn.is_none() {
                wait = retry.saturating_duration_since(now);
            }
            if sent.len() >= RATE_LIMIT {
                wait = wait.max(RATE_WINDOW.saturating_sub(now.duration_since(sent[0])));
            }
        }
        match rx.recv_timeout(wait) {
            Ok(msg) => {
                state.apply(msg);
                while let Ok(msg) = rx.try_recv() {
                    state.apply(msg);
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
        if conn.as_mut().is_some_and(|c| c.drain().is_err()) {
            conn = None;
            state.lost();
        }
        if !state.dirty {
            continue;
        }
        let now = Instant::now();
        if sent.len() >= RATE_LIMIT && now.duration_since(sent[0]) < RATE_WINDOW {
            continue;
        }
        if conn.is_none() {
            if now < retry {
                continue;
            }
            conn = open();
            if conn.is_none() {
                retry = Instant::now() + RECONNECT;
                continue;
            }
        }
        let Some(link) = conn.as_mut() else { continue };
        let full = state.visible().map(|s| activity(s, true));
        let mut result = link.set_activity(&mut nonce, full.as_ref());
        sent.push_back(Instant::now());
        if let (Ok(Some(error)), Some(song)) = (&result, state.visible()) {
            crate::log!("discord rejected activity: {error}");
            result = link.set_activity(&mut nonce, Some(&activity(song, false)));
            sent.push_back(Instant::now());
        }
        match result {
            Ok(_) => {
                state.shown = full.is_some();
                state.dirty = false;
            }
            Err(error) => {
                crate::log!("discord connection lost: {error}");
                conn = None;
                state.lost();
                retry = Instant::now() + Duration::from_secs(1);
            }
        }
    }
}

fn clip(s: &str, min: usize) -> String {
    let mut out: String = s.trim().chars().take(128).collect();
    while out.chars().count() < min {
        out.push('\u{2800}');
    }
    out
}

fn linkable(url: &str) -> bool {
    url.starts_with("https://") && url.len() <= MAX_URL
}

fn customise(a: &mut Value, card: &Card) {
    let text = |t: &Option<String>| t.as_deref().filter(|t| !t.trim().is_empty()).map(|t| clip(t, 2));
    let link = |u: &Option<String>| u.clone().filter(|u| linkable(u));
    let fields = [
        ("", "name", text(&card.name)),
        ("", "details", text(&card.details)),
        ("", "details_url", link(&card.details_url)),
        ("", "state", text(&card.state)),
        ("", "state_url", link(&card.state_url)),
        ("/assets", "large_text", text(&card.large_text)),
        ("/assets", "large_url", link(&card.large_url)),
        ("/assets", "small_image", card.badge.then(|| LOGO.into())),
        ("/assets", "small_text", card.badge.then(|| "Monochrome".into())),
        ("/assets", "small_url", link(&card.badge_url).filter(|_| card.badge)),
    ];
    for (parent, key, value) in fields {
        let Some(object) = a.pointer_mut(parent).and_then(Value::as_object_mut) else { continue };
        match value {
            Some(v) => object.insert(key.into(), v.into()),
            None => object.remove(key),
        };
    }
    let Some(object) = a.as_object_mut() else { return };
    object.insert("status_display_type".into(), card.status.min(2).into());
    if !card.progress {
        object.remove("timestamps");
    }
    let buttons: Vec<Value> = card
        .buttons
        .iter()
        .filter(|b| linkable(&b.url))
        .take(2)
        .map(|b| json!({ "label": b.label.chars().take(32).collect::<String>(), "url": b.url }))
        .collect();
    if buttons.is_empty() {
        object.remove("buttons");
    } else {
        object.insert("buttons".into(), buttons.into());
    }
}

fn activity(s: &Song, rich: bool) -> Value {
    let start = s.at - (s.position.max(0.0) * 1000.0) as i64;
    let image = if rich && s.artwork.starts_with("https://") && s.artwork.len() <= MAX_IMAGE {
        s.artwork.as_str()
    } else {
        LOGO
    };
    let url = s.url.as_deref().filter(|u| rich && linkable(u)).unwrap_or(SITE);
    let mut a = json!({
        "type": 2,
        "details": clip(&s.title, 2),
        "state": clip(&s.artist, 2),
        "assets": {
            "large_image": image,
            "large_text": clip(s.album.as_deref().filter(|a| !a.trim().is_empty()).unwrap_or("Monochrome"), 2),
            "small_image": LOGO,
            "small_text": "Monochrome",
        },
        "buttons": [{ "label": "Listen on Monochrome", "url": url }],
    });
    if s.duration > 0.0 {
        a["timestamps"] = json!({ "start": start, "end": start + (s.duration * 1000.0) as i64 });
    }
    if let Some(card) = s.card.as_ref().filter(|_| rich) {
        customise(&mut a, card);
    }
    a
}

struct Conn {
    pipe: Pipe,
    buf: Vec<u8>,
}

impl Conn {
    fn handshake(pipe: Pipe) -> Option<Self> {
        let mut conn = Self { pipe, buf: Vec::new() };
        conn.send(OP_HANDSHAKE, &json!({ "v": 1, "client_id": CLIENT_ID })).ok()?;
        let deadline = Instant::now() + REPLY_TIMEOUT;
        loop {
            let ready = conn.next(deadline).ok()??;
            if ready["evt"] == "READY" {
                return Some(conn);
            }
        }
    }

    fn send(&mut self, op: u32, body: &Value) -> IoResult<()> {
        let data = body.to_string().into_bytes();
        let mut frame = Vec::with_capacity(8 + data.len());
        frame.extend_from_slice(&op.to_le_bytes());
        frame.extend_from_slice(&(data.len() as u32).to_le_bytes());
        frame.extend_from_slice(&data);
        self.pipe.write_all(&frame)
    }

    fn set_activity(&mut self, nonce: &mut u64, activity: Option<&Value>) -> IoResult<Option<String>> {
        *nonce += 1;
        let id = nonce.to_string();
        self.send(
            OP_FRAME,
            &json!({
                "cmd": "SET_ACTIVITY",
                "args": { "pid": std::process::id(), "activity": activity },
                "nonce": id,
            }),
        )?;
        let deadline = Instant::now() + REPLY_TIMEOUT;
        loop {
            let reply = self.next(deadline)?.ok_or_else(|| Error::from(ErrorKind::TimedOut))?;
            if reply["nonce"] != id.as_str() {
                continue;
            }
            return Ok((reply["evt"] == "ERROR").then(|| reply["data"]["message"].to_string()));
        }
    }

    fn drain(&mut self) -> IoResult<()> {
        while self.next(Instant::now())?.is_some() {}
        Ok(())
    }

    fn next(&mut self, deadline: Instant) -> IoResult<Option<Value>> {
        loop {
            while let Some((op, body)) = self.frame()? {
                match op {
                    OP_CLOSE => return Err(ErrorKind::ConnectionAborted.into()),
                    OP_PING => self.send(OP_PONG, &body)?,
                    OP_FRAME => return Ok(Some(body)),
                    _ => {}
                }
            }
            if !self.fill()? && Instant::now() >= deadline {
                return Ok(None);
            }
        }
    }

    fn frame(&mut self) -> IoResult<Option<(u32, Value)>> {
        if self.buf.len() < 8 {
            return Ok(None);
        }
        let op = u32::from_le_bytes(self.buf[0..4].try_into().unwrap());
        let len = u32::from_le_bytes(self.buf[4..8].try_into().unwrap()) as usize;
        if len > MAX_FRAME {
            return Err(ErrorKind::InvalidData.into());
        }
        if self.buf.len() < 8 + len {
            return Ok(None);
        }
        let body = serde_json::from_slice(&self.buf[8..8 + len]).unwrap_or(Value::Null);
        self.buf.drain(..8 + len);
        Ok(Some((op, body)))
    }

    #[cfg(not(target_os = "windows"))]
    fn fill(&mut self) -> IoResult<bool> {
        self.pipe.set_read_timeout(Some(Duration::from_millis(25)))?;
        let mut chunk = [0u8; 4096];
        match self.pipe.read(&mut chunk) {
            Ok(0) => Err(ErrorKind::UnexpectedEof.into()),
            Ok(n) => {
                self.buf.extend_from_slice(&chunk[..n]);
                Ok(true)
            }
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted) => Ok(false),
            Err(e) => Err(e),
        }
    }

    #[cfg(target_os = "windows")]
    fn fill(&mut self) -> IoResult<bool> {
        use std::os::windows::io::AsRawHandle;
        use windows::Win32::{Foundation::HANDLE, System::Pipes::PeekNamedPipe};
        let mut available = 0u32;
        unsafe { PeekNamedPipe(HANDLE(self.pipe.as_raw_handle()), None, 0, None, Some(&mut available), None) }
            .map_err(|e| Error::new(ErrorKind::BrokenPipe, e))?;
        if available == 0 {
            std::thread::sleep(Duration::from_millis(25));
            return Ok(false);
        }
        let mut chunk = vec![0u8; (available as usize).min(65536)];
        let n = self.pipe.read(&mut chunk)?;
        self.buf.extend_from_slice(&chunk[..n]);
        Ok(true)
    }
}

#[cfg(target_os = "windows")]
fn connect() -> Option<Conn> {
    (0..10).find_map(|i| {
        let pipe = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(format!(r"\\.\pipe\discord-ipc-{i}"))
            .ok()?;
        Conn::handshake(pipe)
    })
}

#[cfg(not(target_os = "windows"))]
fn connect() -> Option<Conn> {
    let mut roots: Vec<std::path::PathBuf> = ["XDG_RUNTIME_DIR", "TMPDIR", "TMP", "TEMP"]
        .iter()
        .filter_map(|k| std::env::var_os(k).map(Into::into))
        .collect();
    roots.push(std::env::temp_dir());
    roots.push("/tmp".into());
    let mut seen = std::collections::HashSet::new();
    roots.retain(|root| seen.insert(root.clone()));
    let subs = [
        "",
        "app/com.discordapp.Discord",
        "app/com.discordapp.DiscordPTB",
        "app/com.discordapp.DiscordCanary",
        "app/dev.vencord.Vesktop",
        "app/app.legcord.Legcord",
        "snap.discord",
        "snap.discord-canary",
        ".flatpak/com.discordapp.Discord/xdg-run",
        ".flatpak/dev.vencord.Vesktop/xdg-run",
    ];
    for root in &roots {
        for sub in subs {
            for i in 0..10 {
                let path = root.join(sub).join(format!("discord-ipc-{i}"));
                if let Ok(pipe) = std::os::unix::net::UnixStream::connect(&path) {
                    if let Some(conn) = Conn::handshake(pipe) {
                        return Some(conn);
                    }
                }
            }
        }
    }
    None
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::{os::unix::net::UnixStream, sync::Mutex};

    fn song(title: &str, artwork: &str) -> Song {
        Song {
            title: title.into(),
            artist: "Artist".into(),
            album: Some(String::new()),
            artwork: artwork.into(),
            url: Some("https://monochrome.st/track/1".into()),
            position: 10.0,
            duration: 100.0,
            playing: true,
            card: None,
            at: now_ms(),
        }
    }

    fn read(pipe: &mut UnixStream) -> Option<(u32, Value)> {
        let mut head = [0u8; 8];
        pipe.read_exact(&mut head).ok()?;
        let mut body = vec![0u8; u32::from_le_bytes(head[4..8].try_into().unwrap()) as usize];
        pipe.read_exact(&mut body).ok()?;
        Some((u32::from_le_bytes(head[0..4].try_into().unwrap()), serde_json::from_slice(&body).unwrap()))
    }

    fn write(pipe: &mut UnixStream, op: u32, body: Value) {
        let data = body.to_string();
        pipe.write_all(&op.to_le_bytes()).unwrap();
        pipe.write_all(&(data.len() as u32).to_le_bytes()).unwrap();
        pipe.write_all(data.as_bytes()).unwrap();
    }

    fn start(streams: Vec<UnixStream>) -> Sender<Msg> {
        let queue = Mutex::new(VecDeque::from(streams));
        let (tx, rx) = channel();
        std::thread::spawn(move || run(rx, || Conn::handshake(queue.lock().unwrap().pop_front()?)));
        tx
    }

    fn greet(pipe: &mut UnixStream) {
        pipe.set_read_timeout(Some(Duration::from_secs(8))).unwrap();
        assert_eq!(read(pipe).unwrap().0, OP_HANDSHAKE);
        write(pipe, OP_FRAME, json!({ "evt": "READY" }));
    }

    #[test]
    fn answers_pings_and_falls_back_when_rejected() {
        let (client, mut server) = UnixStream::pair().unwrap();
        let tx = start(vec![client]);
        tx.send(Msg::Song(song("One", "https://e.com/a.jpg"))).unwrap();
        greet(&mut server);
        let (_, first) = read(&mut server).unwrap();
        assert_eq!(first["args"]["activity"]["assets"]["large_image"], "https://e.com/a.jpg");
        assert_eq!(first["args"]["activity"]["assets"]["large_text"], "Monochrome");
        write(&mut server, OP_PING, json!({ "x": 1 }));
        write(&mut server, OP_FRAME, json!({ "nonce": first["nonce"], "evt": "ERROR", "data": { "message": "bad" } }));
        assert_eq!(read(&mut server).unwrap(), (OP_PONG, json!({ "x": 1 })));
        let (_, second) = read(&mut server).unwrap();
        assert_eq!(second["args"]["activity"]["assets"]["large_image"], LOGO);
    }

    #[test]
    fn restores_the_song_after_discord_restarts() {
        let (c1, mut s1) = UnixStream::pair().unwrap();
        let (c2, mut s2) = UnixStream::pair().unwrap();
        let tx = start(vec![c1, c2]);
        let sent = song("Kept", "");
        let expected = sent.at - 10_000;
        tx.send(Msg::Song(sent)).unwrap();
        greet(&mut s1);
        let (_, first) = read(&mut s1).unwrap();
        write(&mut s1, OP_FRAME, json!({ "nonce": first["nonce"] }));
        drop(s1);
        greet(&mut s2);
        let (_, again) = read(&mut s2).unwrap();
        assert_eq!(again["args"]["activity"]["details"], "Kept");
        assert_eq!(again["args"]["activity"]["timestamps"]["start"], expected);
        write(&mut s2, OP_FRAME, json!({ "nonce": again["nonce"] }));
        tx.send(Msg::Enabled(false)).unwrap();
        assert!(read(&mut s2).unwrap().1["args"]["activity"].is_null());
    }

    fn card(value: Value) -> Card {
        let mut base = json!({
            "name": null, "status": 0, "details": "T", "details_url": null, "state": "A", "state_url": null,
            "large_text": "L", "large_url": null, "badge": true, "badge_url": null, "progress": true,
            "buttons": [{ "label": "Listen on Monochrome", "url": "https://monochrome.st/track/1" }],
        });
        base.as_object_mut().unwrap().extend(value.as_object().unwrap().clone());
        serde_json::from_value(base).unwrap()
    }

    #[test]
    fn applies_the_chosen_card() {
        let mut s = song("One", "https://e.com/a.jpg");
        s.card = Some(card(json!({
            "name": "Mine", "status": 2, "details": "24-bit", "details_url": "https://e.com/t", "state": null,
            "large_text": null, "badge": false, "badge_url": "https://e.com", "progress": false, "buttons": [],
        })));
        assert_eq!(
            activity(&s, true),
            json!({
                "type": 2,
                "name": "Mine",
                "status_display_type": 2,
                "details": "24-bit",
                "details_url": "https://e.com/t",
                "assets": { "large_image": "https://e.com/a.jpg" },
            })
        );
        assert_eq!(activity(&s, false)["details"], "One");
    }

    #[test]
    fn default_card_keeps_the_usual_look() {
        let mut s = song("T", "");
        s.artist = "A".into();
        s.album = Some("L".into());
        let mut plain = activity(&s, true);
        plain["status_display_type"] = 0.into();
        s.card = Some(card(json!({})));
        assert_eq!(activity(&s, true), plain);
    }

    #[test]
    #[ignore]
    fn live() {
        let mut conn = connect().expect("discord");
        let mut nonce = 0;
        let a = activity(&song("Monochrome test", ""), true);
        assert_eq!(conn.set_activity(&mut nonce, Some(&a)).unwrap(), None);
        assert_eq!(conn.set_activity(&mut nonce, None).unwrap(), None);
    }
}
