use parking_lot::{Condvar, Mutex};
use std::collections::HashMap;
use std::io::{self, Read, Seek, SeekFrom};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use symphonia::core::io::MediaSource;

const BLOCK: u64 = 128 * 1024;
const MAX_CACHE: usize = 320 * 1024 * 1024;
const JUMP_DISTANCE: u64 = 1024 * 1024;

pub fn http_client() -> reqwest::blocking::Client {
    reqwest::blocking::Client::builder()
        .user_agent(concat!("MonochromeDesktop/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(10))
        .timeout(None)
        .pool_idle_timeout(Duration::from_secs(30))
        .build()
        .expect("http client")
}

#[derive(Default)]
struct State {
    blocks: HashMap<u64, Arc<Vec<u8>>>,
    total: Option<u64>,
    content_type: Option<String>,
    cursor: u64,
    restart: Option<u64>,
    error: Option<(io::ErrorKind, String, u16)>,
    started: bool,
    done: bool,
    cached: usize,
    read_pos: u64,
}

struct Shared {
    st: Mutex<State>,
    cv: Condvar,
    cancel: AtomicBool,
}

pub struct HttpSource {
    sh: Arc<Shared>,
    pos: u64,
}

pub struct HttpInfo {
    pub content_type: Option<String>,
}

impl HttpSource {
    pub fn open(url: &str, cancel: Arc<AtomicBool>) -> io::Result<(Self, HttpInfo)> {
        let sh = Arc::new(Shared { st: Mutex::new(State::default()), cv: Condvar::new(), cancel: AtomicBool::new(false) });
        let sh2 = sh.clone();
        let url = url.to_string();
        let cancel2 = cancel.clone();
        std::thread::Builder::new()
            .name("audio-http".into())
            .spawn(move || downloader(sh2, url, cancel2))
            .map_err(io::Error::other)?;
        let mut st = sh.st.lock();
        loop {
            if cancel.load(Ordering::Relaxed) {
                sh.cancel.store(true, Ordering::Relaxed);
                return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
            }
            if let Some((k, m, status)) = st.error.clone() {
                if !st.started {
                    drop(st);
                    sh.cancel.store(true, Ordering::Relaxed);
                    return Err(io::Error::new(k, format!("{status}|{m}")));
                }
            }
            if st.started {
                break;
            }
            sh.cv.wait_for(&mut st, Duration::from_millis(100));
        }
        let info = HttpInfo { content_type: st.content_type.clone() };
        drop(st);
        Ok((Self { sh, pos: 0 }, info))
    }

}

impl Drop for HttpSource {
    fn drop(&mut self) {
        self.sh.cancel.store(true, Ordering::Relaxed);
        self.sh.cv.notify_all();
    }
}

fn downloader(sh: Arc<Shared>, url: String, cancel: Arc<AtomicBool>) {
    let client = http_client();
    let mut retries = 0u32;
    let mut supports_range = true;
    loop {
        if sh.cancel.load(Ordering::Relaxed) || cancel.load(Ordering::Relaxed) {
            sh.cancel.store(true, Ordering::Relaxed);
            sh.cv.notify_all();
            return;
        }
        let start = {
            let mut st = sh.st.lock();
            if let Some(r) = st.restart.take() {
                st.cursor = r;
                st.done = false;
            }
            if st.done {
                sh.cv.wait_for(&mut st, Duration::from_millis(200));
                continue;
            }
            let mut c = st.cursor / BLOCK * BLOCK;
            while st.blocks.contains_key(&c) {
                c += BLOCK;
            }
            if let Some(t) = st.total {
                if c >= t {
                    st.done = true;
                    sh.cv.notify_all();
                    continue;
                }
            }
            st.cursor = c;
            c
        };
        let mut req = client.get(&url);
        if supports_range {
            req = req.header("Range", format!("bytes={start}-"));
        }
        let resp = match req.send() {
            Ok(r) => r,
            Err(e) => {
                retries += 1;
                if retries > 4 {
                    let mut st = sh.st.lock();
                    st.error = Some((io::ErrorKind::ConnectionAborted, e.to_string(), 0));
                    sh.cv.notify_all();
                    return;
                }
                std::thread::sleep(Duration::from_millis(300 * retries as u64));
                continue;
            }
        };
        let status = resp.status().as_u16();
        if status >= 400 {
            retries += 1;
            let fatal = (400..500).contains(&status) && status != 408 && status != 429;
            if fatal || retries > 4 {
                let mut st = sh.st.lock();
                st.error = Some((io::ErrorKind::PermissionDenied, format!("HTTP {status}"), status));
                sh.cv.notify_all();
                return;
            }
            std::thread::sleep(Duration::from_millis(400 * retries as u64));
            continue;
        }
        let mut skip = 0u64;
        {
            let mut st = sh.st.lock();
            if st.content_type.is_none() {
                st.content_type = resp
                    .headers()
                    .get("content-type")
                    .and_then(|v| v.to_str().ok())
                    .map(|s| s.to_string());
            }
            if status == 206 {
                if let Some(t) = resp
                    .headers()
                    .get("content-range")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|s| s.rsplit('/').next())
                    .and_then(|s| s.trim().parse::<u64>().ok())
                {
                    st.total = Some(t);
                }
            } else {
                if st.total.is_none() {
                    st.total = resp.content_length();
                }
                if start > 0 {
                    supports_range = false;
                    skip = start;
                }
            }
            st.started = true;
            sh.cv.notify_all();
        }
        retries = 0;
        let mut resp = resp;
        let mut off = start;
        let mut buf = Vec::with_capacity(BLOCK as usize);
        let mut tmp = vec![0u8; 64 * 1024];
        let mut broke = false;
        loop {
            if sh.cancel.load(Ordering::Relaxed) || cancel.load(Ordering::Relaxed) {
                sh.cancel.store(true, Ordering::Relaxed);
                sh.cv.notify_all();
                return;
            }
            let n = match resp.read(&mut tmp) {
                Ok(n) => n,
                Err(_) => {
                    broke = true;
                    break;
                }
            };
            if n == 0 {
                break;
            }
            let mut data = &tmp[..n];
            if skip > 0 {
                let s = (skip as usize).min(data.len());
                data = &data[s..];
                skip -= s as u64;
                if data.is_empty() {
                    continue;
                }
            }
            buf.extend_from_slice(data);
            while buf.len() as u64 >= BLOCK {
                let rest = buf.split_off(BLOCK as usize);
                let block = std::mem::replace(&mut buf, rest);
                let mut st = sh.st.lock();
                insert_block(&mut st, off, block);
                off += BLOCK;
                st.cursor = off;
                sh.cv.notify_all();
                let jump = st.restart.is_some() || st.blocks.contains_key(&off);
                if jump {
                    broke = true;
                    break;
                }
            }
            if broke {
                break;
            }
        }
        let mut st = sh.st.lock();
        if !buf.is_empty() && !broke {
            let end = off + buf.len() as u64;
            insert_block(&mut st, off, std::mem::take(&mut buf));
            if st.total.is_none() {
                st.total = Some(end);
            }
            off = end;
        }
        st.cursor = off;
        if !broke {
            if st.total.map(|t| off >= t).unwrap_or(true) {
                if st.total.is_none() {
                    st.total = Some(off);
                }
                st.done = true;
            }
        } else if st.restart.is_none() && !st.blocks.contains_key(&(off / BLOCK * BLOCK)) {
            std::thread::sleep(Duration::from_millis(150));
        }
        sh.cv.notify_all();
    }
}

fn insert_block(st: &mut State, off: u64, data: Vec<u8>) {
    st.cached += data.len();
    st.blocks.insert(off, Arc::new(data));
    if st.cached > MAX_CACHE {
        let rp = st.read_pos;
        let mut keys: Vec<u64> = st.blocks.keys().copied().collect();
        keys.sort_by_key(|k| std::cmp::Reverse(if *k + BLOCK < rp { rp - *k } else { 0 }));
        for k in keys {
            if st.cached <= MAX_CACHE * 3 / 4 {
                break;
            }
            if k + 4 * BLOCK >= rp {
                break;
            }
            if let Some(b) = st.blocks.remove(&k) {
                st.cached -= b.len();
            }
        }
    }
}

impl Read for HttpSource {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        let key = self.pos / BLOCK * BLOCK;
        let mut st = self.sh.st.lock();
        st.read_pos = self.pos;
        loop {
            if self.sh.cancel.load(Ordering::Relaxed) {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
            }
            if let Some(t) = st.total {
                if self.pos >= t {
                    return Ok(0);
                }
            }
            if let Some(b) = st.blocks.get(&key).cloned() {
                let inner = (self.pos - key) as usize;
                if inner < b.len() {
                    let n = (b.len() - inner).min(out.len());
                    out[..n].copy_from_slice(&b[inner..inner + n]);
                    self.pos += n as u64;
                    return Ok(n);
                }
                if st.done {
                    return Ok(0);
                }
            }
            if let Some((k, m, status)) = st.error.clone() {
                return Err(io::Error::new(k, format!("{status}|{m}")));
            }
            if st.done && st.total.is_none() {
                return Ok(0);
            }
            let cur = st.cursor;
            let pending = st.restart;
            let far = key < cur.saturating_sub(BLOCK) || key > cur + JUMP_DISTANCE;
            if (far || st.done) && pending != Some(key) {
                st.restart = Some(key);
                st.done = false;
                self.sh.cv.notify_all();
            }
            self.sh.cv.wait_for(&mut st, Duration::from_millis(250));
        }
    }
}

impl Seek for HttpSource {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let total = self.sh.st.lock().total;
        let np = match pos {
            SeekFrom::Start(p) => p as i64,
            SeekFrom::Current(d) => self.pos as i64 + d,
            SeekFrom::End(d) => match total {
                Some(t) => t as i64 + d,
                None => return Err(io::Error::new(io::ErrorKind::Unsupported, "unknown length")),
            },
        };
        if np < 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "negative seek"));
        }
        self.pos = np as u64;
        Ok(self.pos)
    }
}

impl MediaSource for HttpSource {
    fn is_seekable(&self) -> bool {
        self.sh.st.lock().total.is_some()
    }
    fn byte_len(&self) -> Option<u64> {
        self.sh.st.lock().total
    }
}

pub struct BytesSource {
    cur: io::Cursor<Arc<Vec<u8>>>,
}

impl BytesSource {
    pub fn new(data: Arc<Vec<u8>>) -> Self {
        Self { cur: io::Cursor::new(data) }
    }
}

impl Read for BytesSource {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let pos = self.cur.position() as usize;
        let data = self.cur.get_ref();
        if pos >= data.len() {
            return Ok(0);
        }
        let n = (data.len() - pos).min(buf.len());
        buf[..n].copy_from_slice(&data[pos..pos + n]);
        self.cur.set_position((pos + n) as u64);
        Ok(n)
    }
}

impl Seek for BytesSource {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let len = self.cur.get_ref().len() as i64;
        let np = match pos {
            SeekFrom::Start(p) => p as i64,
            SeekFrom::Current(d) => self.cur.position() as i64 + d,
            SeekFrom::End(d) => len + d,
        };
        if np < 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "negative seek"));
        }
        self.cur.set_position(np as u64);
        Ok(np as u64)
    }
}

impl MediaSource for BytesSource {
    fn is_seekable(&self) -> bool {
        true
    }
    fn byte_len(&self) -> Option<u64> {
        Some(self.cur.get_ref().len() as u64)
    }
}
