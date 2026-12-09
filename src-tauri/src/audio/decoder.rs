use super::source::{BytesSource, HttpSource};
use crossbeam_channel::{Receiver, Sender};
use parking_lot::{Condvar, Mutex};
use rubato::{FftFixedInOut, Resampler};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use symphonia::core::audio::SampleBuffer;
use symphonia::core::codecs::{DecoderOptions, CODEC_TYPE_NULL, CODEC_TYPE_OPUS};
use symphonia::core::errors::Error as SymError;
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo};
use symphonia::core::io::{MediaSource, MediaSourceStream, MediaSourceStreamOptions};
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;
use symphonia::core::units::Time;

#[derive(Clone)]
pub enum Src {
    Url(String),
    Bytes(Arc<Vec<u8>>, Option<String>),
}

pub enum DecCmd {
    Seek(f64, u64),
}

pub struct QueueState {
    pub epoch: u64,
    pub buf: VecDeque<f32>,
    pub channels: usize,
    pub rate: u32,
    pub head_time: f64,
    pub eof: bool,
    pub failed: bool,
    pub seeking: bool,
    pub target_frames: usize,
    pub src_rate: u32,
    pub duration: f64,
}

pub struct DeckQueue {
    pub st: Mutex<QueueState>,
    pub cv: Condvar,
    pub cancel: Arc<AtomicBool>,
}

impl DeckQueue {
    pub fn new(rate: u32, start: f64) -> Arc<Self> {
        Arc::new(Self {
            st: Mutex::new(QueueState {
                epoch: 1,
                buf: VecDeque::new(),
                channels: 2,
                rate,
                head_time: start,
                eof: false,
                failed: false,
                seeking: true,
                target_frames: (rate as usize) * 2,
                src_rate: 0,
                duration: f64::NAN,
            }),
            cv: Condvar::new(),
            cancel: Arc::new(AtomicBool::new(false)),
        })
    }
}

pub struct Ctx {
    pub deck: usize,
    pub gen: u64,
    pub events: Sender<Value>,
}

impl Ctx {
    fn emit(&self, kind: &str, extra: Value) {
        let mut v = json!({ "type": kind, "deck": self.deck, "gen": self.gen });
        if let (Some(o), Value::Object(e)) = (v.as_object_mut(), extra) {
            o.extend(e);
        }
        let _ = self.events.send(v);
    }
}

enum Dec {
    Sym(Box<dyn symphonia::core::codecs::Decoder>),
    Opus(Box<opus_decoder::OpusDecoder>),
    OpusMs(opus_decoder::OpusMultistreamDecoder),
}

struct Opened {
    format: Box<dyn FormatReader>,
    dec: Dec,
    track_id: u32,
    rate: u32,
    channels: usize,
    duration: f64,
    bits: Option<u32>,
    codec: String,
    tb: Option<symphonia::core::units::TimeBase>,
}

fn hint_for(url: Option<&str>, ct: Option<&str>) -> Hint {
    let mut h = Hint::new();
    if let Some(ct) = ct {
        let ct = ct.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
        h.mime_type(&ct);
        let ext = match ct.as_str() {
            "audio/flac" | "audio/x-flac" => Some("flac"),
            "audio/mpeg" | "audio/mp3" => Some("mp3"),
            "audio/mp4" | "audio/m4a" | "audio/x-m4a" | "audio/aac" | "video/mp4" => Some("m4a"),
            "audio/ogg" | "audio/opus" | "application/ogg" => Some("ogg"),
            "audio/wav" | "audio/x-wav" | "audio/wave" => Some("wav"),
            "audio/aiff" | "audio/x-aiff" => Some("aiff"),
            "audio/webm" | "video/webm" => Some("webm"),
            _ => None,
        };
        if let Some(e) = ext {
            h.with_extension(e);
            return h;
        }
    }
    if let Some(u) = url {
        let path = u.split(['?', '#']).next().unwrap_or("");
        if let Some(ext) = path.rsplit('/').next().and_then(|f| f.rsplit_once('.')).map(|(_, e)| e) {
            if ext.len() <= 5 {
                h.with_extension(&ext.to_ascii_lowercase());
            }
        }
    }
    h
}

fn codec_name(t: symphonia::core::codecs::CodecType) -> String {
    symphonia::default::get_codecs()
        .get_codec(t)
        .map(|d| d.short_name.to_string())
        .unwrap_or_else(|| if t == CODEC_TYPE_OPUS { "opus".into() } else { "unknown".into() })
}

fn build_opus(extra: Option<&[u8]>, channels: usize) -> Result<Dec, String> {
    let mut family = 0u8;
    let mut ch = channels.max(1);
    let mut streams = 1usize;
    let mut coupled = if ch == 2 { 1 } else { 0 };
    let mut mapping: Vec<u8> = (0..ch as u8).collect();
    if let Some(e) = extra {
        let (base, off) = if e.len() >= 19 && &e[..8] == b"OpusHead" { (e, 8) } else { (e, 0) };
        if base.len() >= off + 11 {
            ch = base[off + 1] as usize;
            family = base[off + 10];
            if family != 0 && base.len() >= off + 13 + ch {
                streams = base[off + 11] as usize;
                coupled = base[off + 12] as usize;
                mapping = base[off + 13..off + 13 + ch].to_vec();
            } else {
                streams = 1;
                coupled = if ch == 2 { 1 } else { 0 };
                mapping = (0..ch as u8).collect();
            }
        }
    }
    if family == 0 && ch <= 2 {
        return opus_decoder::OpusDecoder::new(48_000, ch.max(1)).map(|d| Dec::Opus(Box::new(d))).map_err(|e| format!("{e:?}"));
    }
    opus_decoder::OpusMultistreamDecoder::new(48_000, ch, streams, coupled, &mapping)
        .map(Dec::OpusMs)
        .map_err(|e| format!("{e:?}"))
}

fn open(src: &Src, cancel: Arc<AtomicBool>) -> Result<Opened, (u16, String, u16)> {
    let (ms, hint): (Box<dyn MediaSource>, Hint) = match src {
        Src::Url(u) => {
            let (s, info) = HttpSource::open(u, cancel).map_err(|e| {
                let msg = e.to_string();
                let status = msg.split('|').next().and_then(|s| s.parse::<u16>().ok()).unwrap_or(0);
                (2u16, msg, status)
            })?;
            (Box::new(s), hint_for(Some(u), info.content_type.as_deref()))
        }
        Src::Bytes(b, ct) => (Box::new(BytesSource::new(b.clone())), hint_for(None, ct.as_deref())),
    };
    let mss = MediaSourceStream::new(ms, MediaSourceStreamOptions { buffer_len: 256 * 1024 });
    let probed = symphonia::default::get_probe()
        .format(
            &hint,
            mss,
            &FormatOptions { enable_gapless: true, ..Default::default() },
            &MetadataOptions::default(),
        )
        .map_err(|e| match e {
            SymError::IoError(io) if io.kind() != std::io::ErrorKind::UnexpectedEof => (2, io.to_string(), 0),
            other => (4, other.to_string(), 0),
        })?;
    let format = probed.format;
    let track = format
        .tracks()
        .iter()
        .find(|t| t.codec_params.codec != CODEC_TYPE_NULL && t.codec_params.sample_rate.is_some() || t.codec_params.codec == CODEC_TYPE_OPUS)
        .or_else(|| format.default_track())
        .ok_or((4, "no audio track".to_string(), 0))?
        .clone();
    let p = &track.codec_params;
    let codec = codec_name(p.codec);
    let (dec, rate, channels) = if p.codec == CODEC_TYPE_OPUS {
        let ch = p.channels.map(|c| c.count()).unwrap_or(2);
        let d = build_opus(p.extra_data.as_deref(), ch).map_err(|e| (4, e, 0))?;
        let ch = match &d {
            Dec::OpusMs(_) | Dec::Opus(_) => {
                let e = p.extra_data.as_deref();
                e.and_then(|e| {
                    let off = if e.len() >= 19 && &e[..8] == b"OpusHead" { 8 } else { 0 };
                    e.get(off + 1).map(|c| *c as usize)
                })
                .unwrap_or(ch)
            }
            _ => ch,
        };
        (d, 48_000u32, ch.max(1))
    } else {
        let d = symphonia::default::get_codecs()
            .make(p, &DecoderOptions::default())
            .map_err(|e| (4, e.to_string(), 0))?;
        let rate = d
            .codec_params()
            .sample_rate
            .filter(|r| *r > 0)
            .or(p.sample_rate.filter(|r| *r > 0))
            .unwrap_or(44_100);
        let ch = d.codec_params().channels.or(p.channels).map(|c| c.count()).unwrap_or(2);
        (Dec::Sym(d), rate, ch.max(1))
    };
    let tb = p.time_base;
    let duration = match (p.n_frames, tb) {
        (Some(n), Some(tb)) => {
            let t = tb.calc_time(n);
            t.seconds as f64 + t.frac
        }
        (Some(n), None) => n as f64 / rate as f64,
        _ => f64::NAN,
    };
    let duration = if duration > 0.0 { duration } else { f64::NAN };
    let bits = p.bits_per_sample.or(p.bits_per_coded_sample);
    Ok(Opened { format, dec, track_id: track.id, rate, channels, duration, bits, codec, tb })
}

struct Rs {
    r: FftFixedInOut<f32>,
    ch: usize,
    inbuf: Vec<Vec<f32>>,
    outbuf: Vec<Vec<f32>>,
    skip: usize,
    total_in: u64,
    total_out: u64,
    ratio: f64,
}

impl Rs {
    fn new(from: u32, to: u32, ch: usize) -> Option<Self> {
        let r = FftFixedInOut::<f32>::new(from as usize, to as usize, 1024, ch).ok()?;
        let skip = r.output_delay();
        let outbuf = vec![vec![0f32; r.output_frames_max()]; ch];
        Some(Self {
            r,
            ch,
            inbuf: vec![Vec::with_capacity(4096); ch],
            outbuf,
            skip,
            total_in: 0,
            total_out: 0,
            ratio: to as f64 / from as f64,
        })
    }

    fn emit(&mut self, n: usize, out: &mut Vec<f32>, limit: Option<u64>) {
        let mut start = 0;
        if self.skip > 0 {
            let s = self.skip.min(n);
            self.skip -= s;
            start = s;
        }
        let mut end = n;
        if let Some(lim) = limit {
            let left = lim.saturating_sub(self.total_out) as usize;
            end = end.min(start + left);
        }
        for i in start..end {
            for col in self.outbuf.iter().take(self.ch) {
                out.push(col[i]);
            }
        }
        self.total_out += (end.saturating_sub(start)) as u64;
    }

    fn push(&mut self, inter: &[f32], out: &mut Vec<f32>) {
        let frames = inter.len() / self.ch;
        for f in 0..frames {
            for c in 0..self.ch {
                self.inbuf[c].push(inter[f * self.ch + c]);
            }
        }
        self.total_in += frames as u64;
        loop {
            let need = self.r.input_frames_next();
            if self.inbuf[0].len() < need {
                break;
            }
            let (used, n) = match self.r.process_into_buffer(&self.inbuf, &mut self.outbuf, None) {
                Ok(v) => v,
                Err(_) => break,
            };
            for b in self.inbuf.iter_mut() {
                b.drain(..used);
            }
            self.emit(n, out, None);
        }
    }

    fn flush(&mut self, out: &mut Vec<f32>) {
        let expected = (self.total_in as f64 * self.ratio).round() as u64;
        let mut guard = 0;
        while self.total_out < expected && guard < 8 {
            guard += 1;
            let need = self.r.input_frames_next();
            for b in self.inbuf.iter_mut() {
                b.resize(need.max(b.len()), 0.0);
            }
            let (used, n) = match self.r.process_into_buffer(&self.inbuf, &mut self.outbuf, None) {
                Ok(v) => v,
                Err(_) => break,
            };
            for b in self.inbuf.iter_mut() {
                b.drain(..used.min(b.len()));
            }
            self.emit(n, out, Some(expected));
        }
    }
}

fn time_of(tb: Option<symphonia::core::units::TimeBase>, ts: u64, rate: u32) -> f64 {
    match tb {
        Some(tb) => {
            let t = tb.calc_time(ts);
            t.seconds as f64 + t.frac
        }
        None => ts as f64 / rate as f64,
    }
}

pub fn spawn(src: Src, q: Arc<DeckQueue>, cmds: Receiver<DecCmd>, ctx: Ctx, start: f64) {
    let _ = std::thread::Builder::new().name(format!("audio-dec-{}", ctx.deck)).spawn(move || {
        run(src, q, cmds, ctx, start);
    });
}

fn run(src: Src, q: Arc<DeckQueue>, cmds: Receiver<DecCmd>, ctx: Ctx, start: f64) {
    let cancel = q.cancel.clone();
    let mut o = match open(&src, cancel.clone()) {
        Ok(o) => o,
        Err((code, msg, status)) => {
            if cancel.load(Ordering::Relaxed) {
                return;
            }
            q.st.lock().failed = true;
            ctx.emit("error", json!({ "code": code, "message": msg, "status": status }));
            return;
        }
    };
    {
        let mut st = q.st.lock();
        st.channels = o.channels;
        st.src_rate = o.rate;
        st.duration = o.duration;
    }
    ctx.emit(
        "meta",
        json!({
            "duration": if o.duration.is_finite() { json!(o.duration) } else { Value::Null },
            "sampleRate": o.rate,
            "channels": o.channels,
            "bits": o.bits,
            "codec": o.codec,
        }),
    );

    let mut epoch = q.st.lock().epoch;
    let mut pending_seek: Option<f64> = if start > 0.0 { Some(start) } else { None };
    let mut discard_until: f64 = 0.0;
    let mut out_rate = q.st.lock().rate;
    let mut rs: Option<Rs> = None;
    let mut sbuf: Option<SampleBuffer<f32>> = None;
    let mut opus_pcm = vec![0f32; 5760 * o.channels.max(1)];
    let mut chunk: Vec<f32> = Vec::with_capacity(16384);
    let mut resampled: Vec<f32> = Vec::with_capacity(32768);
    let mut eof = false;
    let mut first = true;
    let mut decoded_any = false;
    let mut last_end = 0f64;
    let mut err_count = 0u32;

    loop {
        if cancel.load(Ordering::Relaxed) {
            return;
        }
        while let Ok(cmd) = cmds.try_recv() {
            match cmd {
                DecCmd::Seek(t, e) => {
                    pending_seek = Some(t);
                    epoch = e;
                }
            }
        }
        {
            let st = q.st.lock();
            if st.epoch != epoch {
                drop(st);
                if let Ok(DecCmd::Seek(t, e)) = cmds.recv_timeout(Duration::from_millis(20)) {
                    pending_seek = Some(t);
                    epoch = e;
                }
                continue;
            }
        }
        if let Some(t) = pending_seek.take() {
            let rate_now = q.st.lock().rate;
            out_rate = rate_now;
            rs = None;
            eof = false;
            let target = t.max(0.0);
            let res = o.format.seek(
                SeekMode::Accurate,
                SeekTo::Time { time: Time::from(target), track_id: Some(o.track_id) },
            );
            match res {
                Ok(_) => {}
                Err(_) if target < 0.05 => {}
                Err(_) => {
                    let _ = o.format.seek(
                        SeekMode::Coarse,
                        SeekTo::Time { time: Time::from(target), track_id: Some(o.track_id) },
                    );
                }
            }
            match &mut o.dec {
                Dec::Sym(d) => d.reset(),
                Dec::Opus(d) => d.reset(),
                Dec::OpusMs(d) => d.reset(),
            }
            discard_until = target;
            let mut st = q.st.lock();
            if st.epoch == epoch {
                st.buf.clear();
                st.head_time = target;
                st.eof = false;
            }
        }
        if rs.is_none() && o.rate != out_rate {
            rs = Rs::new(o.rate, out_rate, o.channels);
        }

        {
            let mut st = q.st.lock();
            let full = st.buf.len() / st.channels.max(1) >= st.target_frames;
            if (full || eof) && st.epoch == epoch && pending_seek.is_none() {
                q.cv.wait_for(&mut st, Duration::from_millis(if eof { 100 } else { 30 }));
                continue;
            }
        }

        let packet = match o.format.next_packet() {
            Ok(p) => p,
            Err(SymError::IoError(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                if !decoded_any && !eof {
                    q.st.lock().failed = true;
                    ctx.emit("error", json!({ "code": 4, "message": "no decodable audio", "status": 0 }));
                    return;
                }
                if !eof && !o.duration.is_finite() && last_end > 0.0 {
                    o.duration = last_end;
                    q.st.lock().duration = last_end;
                    ctx.emit(
                        "meta",
                        json!({
                            "duration": last_end,
                            "sampleRate": o.rate,
                            "channels": o.channels,
                            "bits": o.bits,
                            "codec": o.codec,
                        }),
                    );
                }
                eof = true;
                finish(&q, epoch, &mut rs, &mut resampled);
                continue;
            }
            Err(SymError::ResetRequired) => {
                if let Dec::Sym(d) = &mut o.dec {
                    d.reset();
                }
                continue;
            }
            Err(SymError::IoError(e)) if e.kind() == std::io::ErrorKind::Interrupted => return,
            Err(e) => {
                err_count += 1;
                if err_count > 50 || matches!(e, SymError::IoError(_)) {
                    if matches!(e, SymError::IoError(_)) && err_count <= 3 && decoded_any {
                        std::thread::sleep(Duration::from_millis(500));
                        let ht = q.st.lock().head_time;
                        let buffered = {
                            let st = q.st.lock();
                            st.buf.len() as f64 / st.channels.max(1) as f64 / st.rate as f64
                        };
                        pending_seek = Some(ht + buffered);
                        continue;
                    }
                    q.st.lock().failed = true;
                    let code = if decoded_any { 2 } else { 4 };
                    ctx.emit("error", json!({ "code": code, "message": e.to_string(), "status": 0 }));
                    return;
                }
                continue;
            }
        };
        if packet.track_id() != o.track_id {
            continue;
        }
        let pkt_time = time_of(o.tb, packet.ts(), o.rate);
        let trim_start = packet.trim_start() as usize;
        let trim_end = packet.trim_end() as usize;
        chunk.clear();
        let ch = o.channels;
        let frames = match &mut o.dec {
            Dec::Sym(d) => match d.decode(&packet) {
                Ok(buf) => {
                    let spec = *buf.spec();
                    let n = buf.frames();
                    if spec.channels.count() != ch {
                        o.channels = spec.channels.count();
                        q.st.lock().channels = o.channels;
                        rs = None;
                        sbuf = None;
                    }
                    if spec.rate > 0 && spec.rate != o.rate {
                        o.rate = spec.rate;
                        q.st.lock().src_rate = o.rate;
                        rs = if o.rate != out_rate { Rs::new(o.rate, out_rate, o.channels) } else { None };
                        ctx.emit(
                            "meta",
                            json!({
                                "duration": if o.duration.is_finite() { json!(o.duration) } else { Value::Null },
                                "sampleRate": o.rate,
                                "channels": o.channels,
                                "bits": o.bits,
                                "codec": o.codec,
                            }),
                        );
                    }
                    if rs.is_none() && o.rate != out_rate {
                        rs = Rs::new(o.rate, out_rate, o.channels);
                    }
                    decoded_any = true;
                    let need = buf.capacity() as u64;
                    if sbuf.as_ref().map(|s| s.capacity() < need as usize * spec.channels.count()).unwrap_or(true) {
                        sbuf = Some(SampleBuffer::<f32>::new(need, spec));
                    }
                    let sb = sbuf.as_mut().unwrap();
                    sb.copy_interleaved_ref(buf);
                    chunk.extend_from_slice(&sb.samples()[..n * spec.channels.count()]);
                    err_count = 0;
                    n
                }
                Err(SymError::DecodeError(e)) => {
                    err_count += 1;
                    if !decoded_any && err_count > 50 {
                        q.st.lock().failed = true;
                        ctx.emit("error", json!({ "code": 4, "message": e.to_string(), "status": 0 }));
                        return;
                    }
                    continue;
                }
                Err(SymError::IoError(_)) => continue,
                Err(e) => {
                    q.st.lock().failed = true;
                    ctx.emit("error", json!({ "code": 3, "message": e.to_string(), "status": 0 }));
                    return;
                }
            },
            Dec::Opus(d) => match d.decode_float(packet.buf(), &mut opus_pcm, false) {
                Ok(n) => {
                    chunk.extend_from_slice(&opus_pcm[..n * ch]);
                    decoded_any = true;
                    n
                }
                Err(_) => continue,
            },
            Dec::OpusMs(d) => match d.decode_float(packet.buf(), &mut opus_pcm, false) {
                Ok(n) => {
                    chunk.extend_from_slice(&opus_pcm[..n * ch]);
                    decoded_any = true;
                    n
                }
                Err(_) => continue,
            },
        };
        let ch = o.channels;
        last_end = last_end.max(pkt_time + frames as f64 / o.rate as f64);
        let mut s = trim_start.min(frames);
        let e = frames.saturating_sub(trim_end).max(s);
        if discard_until > 0.0 {
            let start_t = pkt_time;
            let end_t = pkt_time + (frames as f64) / o.rate as f64;
            if end_t <= discard_until {
                continue;
            }
            let drop = ((discard_until - start_t) * o.rate as f64).round().max(0.0) as usize;
            s = s.max(drop.min(e));
            discard_until = 0.0;
        }
        if s >= e {
            continue;
        }
        let data = &chunk[s * ch..e * ch];
        let out: &[f32] = if let Some(r) = rs.as_mut() {
            resampled.clear();
            r.push(data, &mut resampled);
            &resampled
        } else {
            data
        };
        if out.is_empty() {
            continue;
        }
        let mut st = q.st.lock();
        if st.epoch != epoch {
            continue;
        }
        if st.rate != out_rate {
            let t = st.head_time + st.buf.len() as f64 / ch as f64 / st.rate as f64;
            drop(st);
            pending_seek = Some(t);
            continue;
        }
        st.buf.extend(out.iter().copied());
        st.seeking = false;
        drop(st);
        q.cv.notify_all();
        if first {
            first = false;
            ctx.emit("canplay", json!({}));
        }
    }
}

fn finish(q: &Arc<DeckQueue>, epoch: u64, rs: &mut Option<Rs>, tmp: &mut Vec<f32>) {
    tmp.clear();
    if let Some(r) = rs.as_mut() {
        r.flush(tmp);
    }
    let mut st = q.st.lock();
    if st.epoch == epoch {
        st.buf.extend(tmp.iter().copied());
        st.eof = true;
        st.seeking = false;
    }
    drop(st);
    q.cv.notify_all();
}

pub fn compute_peaks(src: Src) -> Result<(f64, Vec<f32>), String> {
    let cancel = Arc::new(AtomicBool::new(false));
    let data = match &src {
        Src::Url(u) => {
            let resp = super::source::http_client().get(u).send().map_err(|e| e.to_string())?;
            if !resp.status().is_success() {
                return Err(format!("HTTP {}", resp.status().as_u16()));
            }
            let ct = resp.headers().get("content-type").and_then(|v| v.to_str().ok()).map(|s| s.to_string());
            let b = resp.bytes().map_err(|e| e.to_string())?;
            Src::Bytes(Arc::new(b.to_vec()), ct.or_else(|| Some(hint_ct(u))))
        }
        s => s.clone(),
    };
    let mut o = open(&data, cancel).map_err(|e| e.1)?;
    let ch = o.channels;
    let mut mono: Vec<f32> = Vec::new();
    let mut sbuf: Option<SampleBuffer<f32>> = None;
    let mut pcm = vec![0f32; 5760 * ch.max(1)];
    loop {
        let packet = match o.format.next_packet() {
            Ok(p) => p,
            Err(SymError::ResetRequired) => continue,
            Err(_) => break,
        };
        if packet.track_id() != o.track_id {
            continue;
        }
        let (ts, te) = (packet.trim_start() as usize, packet.trim_end() as usize);
        let mut push = |inter: &[f32], frames: usize, ch: usize| {
            let s = ts.min(frames);
            let e = frames.saturating_sub(te).max(s);
            for f in s..e {
                mono.push(inter[f * ch]);
            }
        };
        match &mut o.dec {
            Dec::Sym(d) => {
                if let Ok(buf) = d.decode(&packet) {
                    let spec = *buf.spec();
                    let n = buf.frames();
                    let c = spec.channels.count();
                    if sbuf.as_ref().map(|s| s.capacity() < buf.capacity() * c).unwrap_or(true) {
                        sbuf = Some(SampleBuffer::<f32>::new(buf.capacity() as u64, spec));
                    }
                    let sb = sbuf.as_mut().unwrap();
                    sb.copy_interleaved_ref(buf);
                    push(sb.samples(), n, c);
                }
            }
            Dec::Opus(d) => {
                if let Ok(n) = d.decode_float(packet.buf(), &mut pcm, false) {
                    push(&pcm, n, ch);
                }
            }
            Dec::OpusMs(d) => {
                if let Ok(n) = d.decode_float(packet.buf(), &mut pcm, false) {
                    push(&pcm, n, ch);
                }
            }
        }
    }
    let length = mono.len();
    let duration = length as f64 / o.rate as f64;
    let num = ((4.0 * duration).floor() as usize).min(1000);
    let mut peaks = vec![0f32; num];
    if let Some(step) = length.checked_div(num) {
        for (i, p) in peaks.iter_mut().enumerate() {
            let mut m = 0f32;
            let start = i * step;
            let mut j = start;
            while j < start + step && j < length {
                let v = mono[j].abs();
                if v > m {
                    m = v;
                }
                j += 8;
            }
            *p = m;
        }
        let mx = peaks.iter().cloned().fold(0f32, f32::max);
        if mx > 0.0 {
            peaks.iter_mut().for_each(|p| *p /= mx);
        }
    }
    Ok((duration, peaks))
}

fn hint_ct(url: &str) -> String {
    let path = url.split(['?', '#']).next().unwrap_or("").to_ascii_lowercase();
    if path.ends_with(".flac") {
        "audio/flac".into()
    } else if path.ends_with(".mp3") {
        "audio/mpeg".into()
    } else if path.ends_with(".ogg") || path.ends_with(".opus") {
        "audio/ogg".into()
    } else if path.ends_with(".m4a") || path.ends_with(".mp4") {
        "audio/mp4".into()
    } else {
        String::new()
    }
}
