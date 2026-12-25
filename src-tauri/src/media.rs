use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Cursor, Read, Seek, SeekFrom, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use parking_lot::Mutex;
use tauri::ipc::{InvokeBody, Request};

const MAX_HELD: usize = 12;
const MAX_LINE: u64 = 8192;
const MAX_HEADERS: usize = 100;
const IDLE: Duration = Duration::from_secs(60);

static BASE: OnceLock<Option<String>> = OnceLock::new();
static NEXT: AtomicU64 = AtomicU64::new(1);
static HELD: Mutex<VecDeque<Held>> = Mutex::new(VecDeque::new());

struct Held {
    id: u64,
    mime: &'static str,
    data: Arc<Vec<u8>>,
}

trait Source: Read + Seek {}
impl<T: Read + Seek> Source for T {}

fn sniff(head: &[u8]) -> &'static str {
    match head {
        [b'f', b'L', b'a', b'C', ..] => "audio/flac",
        [b'O', b'g', b'g', b'S', ..] => "audio/ogg",
        [b'R', b'I', b'F', b'F', ..] => "audio/wav",
        [_, _, _, _, b'f', b't', b'y', b'p', ..] => "audio/mp4",
        _ => "audio/mpeg",
    }
}

fn token() -> io::Result<String> {
    let mut bytes = [0u8; 24];
    File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

fn start() -> io::Result<String> {
    let token = token()?;
    let listener = TcpListener::bind(("127.0.0.1", 0))?;
    let base = format!("http://127.0.0.1:{}/{token}/", listener.local_addr()?.port());
    let prefix: Arc<str> = format!("/{token}/").into();
    std::thread::Builder::new().name("media".into()).spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else {
                std::thread::sleep(Duration::from_millis(50));
                continue;
            };
            let prefix = prefix.clone();
            let _ = std::thread::Builder::new().name("media-client".into()).spawn(move || {
                let _ = serve(stream, &prefix);
            });
        }
    })?;
    Ok(base)
}

fn open(path: &str) -> Option<(Box<dyn Source>, u64, &'static str)> {
    if let Some(id) = path.strip_prefix("held/") {
        let id = id.parse::<u64>().ok()?;
        let held = HELD.lock();
        let item = held.iter().find(|item| item.id == id)?;
        let len = item.data.len() as u64;
        return Some((Box::new(Cursor::new(Shared(item.data.clone()))), len, item.mime));
    }
    let mut file = File::open(crate::offline::named(path.strip_prefix("file/")?)?).ok()?;
    let len = file.metadata().ok()?.len();
    let mut head = Vec::new();
    Read::by_ref(&mut file).take(12).read_to_end(&mut head).ok()?;
    Some((Box::new(file), len, sniff(&head)))
}

struct Shared(Arc<Vec<u8>>);

impl AsRef<[u8]> for Shared {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

fn range(value: &str, len: u64) -> Option<(u64, u64)> {
    let (from, to) = value.trim().strip_prefix("bytes=")?.split_once('-')?;
    let (from, to) = match (from.trim(), to.trim()) {
        ("", tail) => (len.saturating_sub(tail.parse().ok()?), len.checked_sub(1)?),
        (from, "") => (from.parse().ok()?, len.checked_sub(1)?),
        (from, to) => (from.parse().ok()?, to.parse::<u64>().ok()?.min(len.checked_sub(1)?)),
    };
    (from <= to && from < len).then_some((from, to))
}

fn line(reader: &mut impl BufRead) -> io::Result<String> {
    let mut line = String::new();
    reader.take(MAX_LINE).read_line(&mut line)?;
    if line.ends_with('\n') { Ok(line.trim_end().to_owned()) } else { Err(io::ErrorKind::InvalidData.into()) }
}

fn serve(stream: TcpStream, prefix: &str) -> io::Result<()> {
    stream.set_nodelay(true)?;
    stream.set_read_timeout(Some(IDLE))?;
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut out = stream;
    loop {
        let request = line(&mut reader)?;
        let mut wanted = None;
        for count in 0.. {
            let header = line(&mut reader)?;
            if header.is_empty() {
                break;
            }
            if count >= MAX_HEADERS {
                return Err(io::ErrorKind::InvalidData.into());
            }
            if let Some((name, value)) = header.split_once(':') {
                if name.eq_ignore_ascii_case("range") {
                    wanted = Some(value.to_owned());
                }
            }
        }
        respond(&mut out, &request, wanted.as_deref(), prefix)?;
    }
}

fn respond(out: &mut impl Write, request: &str, wanted: Option<&str>, prefix: &str) -> io::Result<()> {
    let mut parts = request.split(' ');
    let method = parts.next().unwrap_or_default();
    let path = parts.next().unwrap_or_default();
    let empty = |out: &mut dyn Write, status: &str, extra: &str| {
        write!(out, "HTTP/1.1 {status}\r\nContent-Length: 0\r\n{extra}\r\n")
    };
    let Some(path) = path.strip_prefix(prefix) else { return empty(out, "404 Not Found", "") };
    let cors = "Access-Control-Allow-Origin: *\r\n";
    match method {
        "OPTIONS" => {
            let extra = format!("{cors}Access-Control-Allow-Headers: Range\r\nAccess-Control-Max-Age: 86400\r\n");
            return empty(out, "204 No Content", &extra);
        }
        "GET" | "HEAD" => {}
        _ => return empty(out, "405 Method Not Allowed", cors),
    }
    if path == "ping" {
        return empty(out, "200 OK", cors);
    }
    let Some((mut source, len, mime)) = open(path) else { return empty(out, "404 Not Found", cors) };
    let picked = wanted.map(|value| range(value, len));
    if picked == Some(None) {
        return empty(out, "416 Range Not Satisfiable", &format!("{cors}Content-Range: bytes */{len}\r\n"));
    }
    let (status, from, count, extra) = match picked.flatten() {
        Some((from, to)) => {
            ("206 Partial Content", from, to + 1 - from, format!("Content-Range: bytes {from}-{to}/{len}\r\n"))
        }
        None => ("200 OK", 0, len, String::new()),
    };
    write!(
        out,
        "HTTP/1.1 {status}\r\nContent-Type: {mime}\r\nContent-Length: {count}\r\nAccept-Ranges: bytes\r\nCache-Control: no-store\r\n{cors}{extra}\r\n"
    )?;
    if method == "HEAD" {
        return Ok(());
    }
    source.seek(SeekFrom::Start(from))?;
    let sent = io::copy(&mut source.take(count), out)?;
    if sent == count { Ok(()) } else { Err(io::ErrorKind::UnexpectedEof.into()) }
}

#[tauri::command]
pub fn media_base() -> Option<String> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    BASE.get_or_init(|| start().map_err(|error| crate::log!("media server failed: {error}")).ok()).clone()
}

#[tauri::command]
pub fn media_hold(request: Request) -> Result<u64, String> {
    let InvokeBody::Raw(data) = request.body() else { return Err("expected raw body".into()) };
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    let mut held = HELD.lock();
    held.push_back(Held { id, mime: sniff(data), data: Arc::new(data.clone()) });
    while held.len() > MAX_HELD {
        held.pop_front();
    }
    Ok(id)
}

#[tauri::command]
pub fn media_drop(id: u64) {
    HELD.lock().retain(|item| item.id != id);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ask(request: &str, wanted: Option<&str>) -> (String, Vec<u8>) {
        let mut out = Vec::new();
        respond(&mut out, request, wanted, "/key/").unwrap();
        let split = out.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
        (String::from_utf8(out[..split].to_vec()).unwrap(), out[split..].to_vec())
    }

    #[test]
    fn serves_held_bytes_and_ranges() {
        HELD.lock().push_back(Held { id: 900, mime: "audio/flac", data: Arc::new((0..100).collect()) });
        let (head, body) = ask("GET /key/held/900 HTTP/1.1", None);
        assert!(head.starts_with("HTTP/1.1 200") && body.len() == 100);
        let (head, body) = ask("GET /key/held/900 HTTP/1.1", Some("bytes=10-19"));
        assert!(head.contains("206") && head.contains("bytes 10-19/100"));
        assert_eq!(body, (10..20).collect::<Vec<u8>>());
        assert_eq!(ask("GET /key/held/900 HTTP/1.1", Some("bytes=90-")).1.len(), 10);
        assert_eq!(ask("GET /key/held/900 HTTP/1.1", Some("bytes=-5")).1, vec![95, 96, 97, 98, 99]);
        assert!(ask("GET /key/held/900 HTTP/1.1", Some("bytes=100-")).0.contains("416"));
        assert!(ask("HEAD /key/held/900 HTTP/1.1", None).1.is_empty());
    }

    #[test]
    fn refuses_everything_else() {
        for path in ["/", "/other/held/900", "/key/", "/key/held/1x", "/key/file/../../etc/passwd", "/key/file/index.json"] {
            assert!(ask(&format!("GET {path} HTTP/1.1"), None).0.contains("404"), "{path}");
        }
        assert!(ask("POST /key/ping HTTP/1.1", None).0.contains("405"));
    }
}
