use serde_json::{json, Value};
use std::{
    io::{Read, Write},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{channel, Receiver, RecvTimeoutError, Sender},
        Arc,
    },
    time::{Duration, Instant},
};

const CLIENT_ID: &str = "1534975256723456110";
const SITE: &str = "https://monochrome.st";

#[cfg(target_os = "windows")]
type Pipe = std::fs::File;
#[cfg(not(target_os = "windows"))]
type Pipe = std::os::unix::net::UnixStream;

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
}

enum Msg {
    Song(Song),
    Clear,
}

pub struct Discord {
    tx: Sender<Msg>,
    enabled: Arc<AtomicBool>,
}

impl Discord {
    pub fn new() -> Self {
        let (tx, rx) = channel();
        std::thread::spawn(move || run(rx));
        Self { tx, enabled: Arc::new(AtomicBool::new(true)) }
    }

    pub fn update(&self, song: Song) {
        if self.enabled.load(Ordering::Relaxed) {
            let _ = self.tx.send(Msg::Song(song));
        }
    }

    pub fn enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    pub fn toggle(&self) -> bool {
        let on = !self.enabled.fetch_xor(true, Ordering::Relaxed);
        if !on {
            let _ = self.tx.send(Msg::Clear);
        }
        on
    }
}

#[tauri::command]
pub fn discord_update_song(song: Song, state: tauri::State<Discord>) {
    state.update(song);
}

#[tauri::command]
pub fn discord_clear(state: tauri::State<Discord>) {
    let _ = state.tx.send(Msg::Clear);
}

fn run(rx: Receiver<Msg>) {
    let mut pipe: Option<Pipe> = None;
    let mut last: Option<Song> = None;
    let mut retry = Instant::now();
    let mut nonce = 0u64;
    loop {
        let msg = match rx.recv_timeout(Duration::from_secs(15)) {
            Ok(m) => Some(m),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => return,
        };
        match msg {
            Some(Msg::Song(s)) => last = Some(s),
            Some(Msg::Clear) => last = None,
            None if pipe.is_some() || last.is_none() => continue,
            None => {}
        }
        if pipe.is_none() {
            if Instant::now() < retry {
                continue;
            }
            pipe = connect();
            if pipe.is_none() {
                retry = Instant::now() + Duration::from_secs(10);
                continue;
            }
        }
        nonce += 1;
        let activity = last.as_ref().filter(|s| s.playing).map(activity);
        let payload = json!({
            "cmd": "SET_ACTIVITY",
            "args": { "pid": std::process::id(), "activity": activity },
            "nonce": nonce.to_string(),
        });
        let ok = pipe
            .as_mut()
            .map(|p| send(p, 1, &payload).and_then(|_| recv(p)).is_ok())
            .unwrap_or(false);
        if !ok {
            pipe = None;
            retry = Instant::now();
        }
    }
}

fn clip(s: &str, min: usize) -> String {
    let mut out: String = s.trim().chars().take(128).collect();
    while out.chars().count() < min {
        out.push(' ');
    }
    out
}

fn activity(s: &Song) -> Value {
    let now = chrono::Utc::now().timestamp_millis();
    let start = now - (s.position.max(0.0) * 1000.0) as i64;
    let image = if s.artwork.starts_with("https://") { s.artwork.as_str() } else { "monochrome" };
    let url = s
        .url
        .as_deref()
        .filter(|u| u.starts_with("https://"))
        .unwrap_or(SITE);
    let mut a = json!({
        "type": 2,
        "details": clip(&s.title, 2),
        "state": clip(&s.artist, 2),
        "assets": {
            "large_image": image,
            "large_text": clip(s.album.as_deref().unwrap_or("Monochrome"), 2),
            "small_image": "monochrome",
            "small_text": "Monochrome",
        },
        "buttons": [{ "label": "Listen on Monochrome", "url": url }],
    });
    if s.duration > 0.0 {
        a["timestamps"] = json!({ "start": start, "end": start + (s.duration * 1000.0) as i64 });
    }
    a
}

fn send(pipe: &mut Pipe, op: u32, body: &Value) -> std::io::Result<()> {
    let data = body.to_string().into_bytes();
    let mut frame = Vec::with_capacity(8 + data.len());
    frame.extend_from_slice(&op.to_le_bytes());
    frame.extend_from_slice(&(data.len() as u32).to_le_bytes());
    frame.extend_from_slice(&data);
    pipe.write_all(&frame)
}

fn recv(pipe: &mut Pipe) -> std::io::Result<Value> {
    let mut header = [0u8; 8];
    pipe.read_exact(&mut header)?;
    let op = u32::from_le_bytes(header[0..4].try_into().unwrap());
    let len = u32::from_le_bytes(header[4..8].try_into().unwrap()) as usize;
    let mut data = vec![0u8; len];
    pipe.read_exact(&mut data)?;
    if op == 2 {
        return Err(std::io::Error::new(std::io::ErrorKind::ConnectionAborted, "closed"));
    }
    serde_json::from_slice(&data).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

fn handshake(mut pipe: Pipe) -> Option<Pipe> {
    #[cfg(not(target_os = "windows"))]
    let _ = pipe.set_read_timeout(Some(Duration::from_secs(5)));
    send(&mut pipe, 0, &json!({ "v": 1, "client_id": CLIENT_ID })).ok()?;
    let ready = recv(&mut pipe).ok()?;
    (ready["evt"] == "READY").then_some(pipe)
}

#[cfg(target_os = "windows")]
fn connect() -> Option<Pipe> {
    (0..10).find_map(|i| {
        let pipe = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(format!(r"\\.\pipe\discord-ipc-{i}"))
            .ok()?;
        handshake(pipe)
    })
}

#[cfg(not(target_os = "windows"))]
fn connect() -> Option<Pipe> {
    let mut roots: Vec<String> = ["XDG_RUNTIME_DIR", "TMPDIR", "TMP", "TEMP"]
        .iter()
        .filter_map(|k| std::env::var(k).ok())
        .collect();
    roots.push("/tmp".into());
    let subs = ["", "app/com.discordapp.Discord", "app/com.discordapp.DiscordCanary", "snap.discord", ".flatpak/dev.vencord.Vesktop/xdg-run"];
    for root in &roots {
        for sub in subs {
            for i in 0..10 {
                let path = std::path::Path::new(root).join(sub).join(format!("discord-ipc-{i}"));
                if let Ok(pipe) = std::os::unix::net::UnixStream::connect(&path) {
                    if let Some(p) = handshake(pipe) {
                        return Some(p);
                    }
                }
            }
        }
    }
    None
}
