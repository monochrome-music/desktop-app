use super::decoder::{DeckQueue, DecCmd};
use super::dsp::{downmix_to_stereo, Dsp, DspConfig, HrtfBank, SmoothGain};
use super::pcm::map_channels;
use crossbeam_channel::Sender;
use serde_json::{json, Value};
use signalsmith_stretch::Stretch;
use std::sync::Arc;

pub const DECKS: usize = 2;

pub struct Param {
    smooth: SmoothGain,
    curve: Option<(Vec<f64>, u64, u64)>,
}

impl Param {
    pub fn new(v: f64, sr: f64) -> Self {
        let mut s = SmoothGain::new(v);
        s.set_rate(sr, 0.006);
        Self { smooth: s, curve: None }
    }
    pub fn set_rate(&mut self, sr: f64) {
        self.smooth.set_rate(sr, 0.006);
    }
    pub fn set(&mut self, v: f64) {
        self.curve = None;
        self.smooth.target = v;
    }
    pub fn jump(&mut self, v: f64) {
        self.curve = None;
        self.smooth.target = v;
        self.smooth.cur = v;
    }
    pub fn schedule(&mut self, curve: Vec<f64>, start: u64, frames: u64) {
        if curve.is_empty() {
            return;
        }
        if frames == 0 {
            self.jump(*curve.last().unwrap());
            return;
        }
        self.curve = Some((curve, start, frames));
    }
    #[inline]
    pub fn at(&mut self, clock: u64) -> f64 {
        if let Some((c, start, dur)) = &self.curve {
            if clock >= *start {
                let el = clock - start;
                if el >= *dur {
                    let last = *c.last().unwrap();
                    self.curve = None;
                    self.smooth.target = last;
                    self.smooth.cur = last;
                    return last;
                }
                let n = c.len();
                if n == 1 {
                    return c[0];
                }
                let p = el as f64 / *dur as f64 * (n - 1) as f64;
                let i = p.floor() as usize;
                let f = p - i as f64;
                let v = c[i] + (c[(i + 1).min(n - 1)] - c[i]) * f;
                self.smooth.cur = v;
                self.smooth.target = v;
                return v;
            }
        }
        self.smooth.next()
    }
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn current(&self) -> f64 {
        self.smooth.cur
    }
}

#[derive(PartialEq, Clone, Copy)]
enum Mode {
    Bypass,
    Stretch,
    Vari,
}

pub struct Deck {
    pub gen: u64,
    pub q: Option<Arc<DeckQueue>>,
    pub cmd: Option<Sender<DecCmd>>,
    pub playing: bool,
    pub volume: Param,
    pub muted: bool,
    pub mute_gain: Param,
    pub xf: Param,
    pub rate: f64,
    pub preserves_pitch: bool,
    pub channels: usize,
    pub src_rate: u32,
    pub bits: Option<u32>,
    pub lossless: bool,
    pub media_pos: f64,
    pub out_pos: f64,
    pub ended: bool,
    pub waiting: bool,
    pub seek_pending: bool,
    epoch_seen: u64,
    mode: Mode,
    stretch: Option<(Stretch, usize)>,
    in_acc: f64,
    vari_buf: Vec<f32>,
    vari_pos: f64,
    hist: Vec<f32>,
    hist_frames: usize,
    tmp_in: Vec<f32>,
    tmp_out: Vec<f32>,
    stereo: Vec<f32>,
    pub hrtf: Option<HrtfBank>,
    pub dsp: Dsp,
    latency_frames: f64,
}

impl Deck {
    fn new(sr: f64) -> Self {
        Self {
            gen: 0,
            q: None,
            cmd: None,
            playing: false,
            volume: Param::new(1.0, sr),
            muted: false,
            mute_gain: Param::new(1.0, sr),
            xf: Param::new(0.0, sr),
            rate: 1.0,
            preserves_pitch: true,
            channels: 2,
            src_rate: 0,
            bits: None,
            lossless: false,
            media_pos: 0.0,
            out_pos: 0.0,
            ended: false,
            waiting: false,
            seek_pending: false,
            epoch_seen: 0,
            mode: Mode::Bypass,
            stretch: None,
            in_acc: 0.0,
            vari_buf: Vec::new(),
            vari_pos: 0.0,
            hist: Vec::new(),
            hist_frames: 0,
            tmp_in: Vec::new(),
            tmp_out: Vec::new(),
            stereo: Vec::new(),
            hrtf: None,
            dsp: Dsp::new(sr),
            latency_frames: 0.0,
        }
    }

    fn reset_transport(&mut self) {
        if let Some((s, _)) = self.stretch.as_mut() {
            s.reset();
        }
        self.in_acc = 0.0;
        self.vari_buf.clear();
        self.vari_pos = 0.0;
        self.hist.clear();
        self.hist_frames = 0;
        self.latency_frames = 0.0;
        self.mode = Mode::Bypass;
    }

    fn desired_mode(&self) -> Mode {
        if (self.rate - 1.0).abs() < 1e-6 {
            Mode::Bypass
        } else if self.preserves_pitch {
            Mode::Stretch
        } else {
            Mode::Vari
        }
    }

    fn push_hist(&mut self, data: &[f32], ch: usize, sr: f64) {
        let cap = (sr * 0.25) as usize * ch;
        self.hist.extend_from_slice(data);
        if self.hist.len() > cap * 2 {
            let drop = self.hist.len() - cap;
            self.hist.drain(..drop - drop % ch.max(1));
        }
        self.hist_frames = self.hist.len() / ch.max(1);
    }

    pub fn reported_time(&self, device_latency: f64) -> f64 {
        let t = self.out_pos - device_latency * self.rate;
        if t < 0.0 { 0.0 } else { t }
    }
}

pub struct Mixer {
    pub sr: f64,
    pub clock: u64,
    pub decks: Vec<Deck>,
    pub main: usize,
    pub master: Param,
    pub events: Sender<Value>,
    pub device_latency: f64,
    pub tap_enabled: bool,
    pub tap: Vec<f32>,
    pub tap_cap: usize,
    pub dsp_cfg: DspConfig,
    pub hrtf_cfg: Vec<super::dsp::HrtfIr>,
    pub want_rate: Option<u32>,
    pub match_rate: bool,
    pub device_rates: (u32, u32),
    pub exact: bool,
    exact_tail: Vec<f32>,
    exact_tail_ch: usize,
    exact_ramp: (usize, usize),
    exact_fed: bool,
    mix_l: Vec<f32>,
}

fn emit(events: &Sender<Value>, kind: &str, deck: usize, gen: u64, extra: Value) {
    let mut v = json!({ "type": kind, "deck": deck, "gen": gen });
    if let (Some(o), Value::Object(e)) = (v.as_object_mut(), extra) {
        o.extend(e);
    }
    let _ = events.send(v);
}

impl Mixer {
    pub fn new(sr: f64, events: Sender<Value>) -> Self {
        Self {
            sr,
            clock: 0,
            decks: (0..DECKS).map(|_| Deck::new(sr)).collect(),
            main: 0,
            master: Param::new(1.0, sr),
            events,
            device_latency: 0.0,
            tap_enabled: false,
            tap: Vec::new(),
            tap_cap: 0,
            dsp_cfg: DspConfig::default(),
            hrtf_cfg: Vec::new(),
            want_rate: None,
            match_rate: true,
            device_rates: (0, 0),
            exact: false,
            exact_tail: Vec::new(),
            exact_tail_ch: 2,
            exact_ramp: (0, 0),
            exact_fed: false,
            mix_l: Vec::new(),
        }
    }

    pub fn set_sample_rate(&mut self, sr: f64) {
        if (sr - self.sr).abs() < 0.5 {
            return;
        }
        self.sr = sr;
        self.master.set_rate(sr);
        let cfg = self.dsp_cfg.clone();
        let irs = self.hrtf_cfg.clone();
        for d in self.decks.iter_mut() {
            d.volume.set_rate(sr);
            d.mute_gain.set_rate(sr);
            d.xf.set_rate(sr);
            d.dsp = Dsp::new(sr);
            d.dsp.configure(cfg.clone());
            d.hrtf = if cfg.binaural.enabled && cfg.binaural.multichannel { HrtfBank::new(&irs, sr) } else { None };
            d.stretch = None;
            let pos = d.media_pos;
            if let (Some(q), Some(cmd)) = (d.q.clone(), d.cmd.clone()) {
                let mut st = q.st.lock();
                st.rate = sr as u32;
                st.target_frames = target_frames(sr, d.rate);
                st.epoch += 1;
                st.buf.clear();
                st.eof = false;
                st.seeking = true;
                st.head_time = pos;
                let e = st.epoch;
                drop(st);
                let _ = cmd.send(DecCmd::Seek(pos, e));
                q.cv.notify_all();
                d.reset_transport();
                d.epoch_seen = e;
            }
        }
        let _ = self.events.send(json!({ "type": "rate", "sampleRate": sr as u32 }));
    }

    pub fn attach(&mut self, deck: usize, gen: u64, q: Arc<DeckQueue>, cmd: Sender<DecCmd>, start: f64) {
        self.capture_tail(deck);
        if deck == self.main {
            self.exact_fed = false;
        }
        let sr = self.sr;
        let d = &mut self.decks[deck];
        if let Some(old) = d.q.take() {
            old.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
            old.cv.notify_all();
        }
        d.gen = gen;
        {
            let mut st = q.st.lock();
            st.target_frames = target_frames(sr, d.rate);
            d.epoch_seen = st.epoch;
        }
        d.q = Some(q);
        d.cmd = Some(cmd);
        d.playing = false;
        d.ended = false;
        d.waiting = false;
        d.seek_pending = false;
        d.media_pos = start;
        d.out_pos = start;
        d.src_rate = 0;
        d.bits = None;
        d.lossless = false;
        d.channels = 2;
        d.reset_transport();
        if deck != self.main {
            d.xf.jump(0.0);
        }
    }

    pub fn detach(&mut self, deck: usize) {
        let d = &mut self.decks[deck];
        if let Some(old) = d.q.take() {
            old.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
            old.cv.notify_all();
        }
        d.cmd = None;
        d.playing = false;
        d.ended = false;
        d.waiting = false;
        d.media_pos = 0.0;
        d.out_pos = 0.0;
        d.reset_transport();
    }

    pub fn seek(&mut self, deck: usize, t: f64) {
        self.capture_tail(deck);
        if deck == self.main {
            self.exact_fed = false;
        }
        let d = &mut self.decks[deck];
        let (Some(q), Some(cmd)) = (d.q.clone(), d.cmd.clone()) else { return };
        let mut st = q.st.lock();
        let t = if st.duration.is_finite() { t.min(st.duration).max(0.0) } else { t.max(0.0) };
        st.epoch += 1;
        st.buf.clear();
        st.eof = false;
        st.seeking = true;
        st.head_time = t;
        let e = st.epoch;
        drop(st);
        let _ = cmd.send(DecCmd::Seek(t, e));
        q.cv.notify_all();
        d.epoch_seen = e;
        d.reset_transport();
        d.media_pos = t;
        d.out_pos = t;
        d.ended = false;
        d.seek_pending = true;
    }

    pub fn set_deck(&mut self, deck: usize, volume: Option<f64>, rate: Option<f64>, pp: Option<bool>, muted: Option<bool>) {
        let sr = self.sr;
        let d = &mut self.decks[deck];
        if let Some(v) = volume {
            d.volume.set(v.clamp(0.0, 1.0));
        }
        if let Some(m) = muted {
            d.muted = m;
            d.mute_gain.set(if m { 0.0 } else { 1.0 });
        }
        if let Some(r) = rate {
            d.rate = r.clamp(0.0625, 16.0);
            if let Some(q) = &d.q {
                q.st.lock().target_frames = target_frames(sr, d.rate);
                q.cv.notify_all();
            }
        }
        if let Some(p) = pp {
            d.preserves_pitch = p;
        }
    }

    pub fn configure_dsp(&mut self, cfg: DspConfig) {
        let sr = self.sr;
        let hrtf_changed = !cfg.binaural.hrtf.is_empty();
        if hrtf_changed {
            self.hrtf_cfg = cfg.binaural.hrtf.clone();
        }
        let want_hrtf = cfg.binaural.enabled && cfg.binaural.multichannel && !self.hrtf_cfg.is_empty();
        for d in self.decks.iter_mut() {
            d.dsp.configure(cfg.clone());
            if want_hrtf {
                if d.hrtf.is_none() || hrtf_changed {
                    d.hrtf = HrtfBank::new(&self.hrtf_cfg, sr);
                }
            } else {
                d.hrtf = None;
            }
        }
        let mut stored = cfg;
        stored.binaural.hrtf = Vec::new();
        self.dsp_cfg = stored;
    }

    pub fn any_playing_except(&self, deck: usize) -> bool {
        self.decks.iter().enumerate().any(|(i, d)| i != deck && d.playing && !d.ended)
    }

    pub fn pause(&mut self, deck: usize) {
        self.capture_tail(deck);
        self.decks[deck].playing = false;
    }

    pub fn capture_tail(&mut self, deck: usize) {
        if !self.exact || deck != self.main {
            return;
        }
        let n = ((self.sr * 0.004) as usize).max(1);
        let d = &self.decks[deck];
        if !d.playing || d.ended || d.waiting {
            return;
        }
        let Some(q) = d.q.as_ref() else { return };
        let st = q.st.lock();
        let ch = st.channels.max(1);
        let avail = (st.buf.len() / ch).min(n);
        self.exact_tail.clear();
        for f in 0..avail {
            let g = 1.0 - (f + 1) as f32 / (avail + 1) as f32;
            self.exact_tail.extend((0..ch).map(|c| st.buf[f * ch + c] * g));
        }
        self.exact_tail_ch = ch;
        self.exact_ramp = (n, n);
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn exact_gain(&self) -> f64 {
        let d = &self.decks[self.main];
        self.master.current() * d.volume.current() * d.mute_gain.current()
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn exact_source(&self) -> Option<(u32, usize, Option<u32>, bool, u64)> {
        let d = &self.decks[self.main];
        (d.q.is_some() && d.src_rate > 0).then_some((d.src_rate, d.channels.max(1), d.bits, d.lossless, d.gen))
    }

    pub fn on_meta(&mut self, deck: usize, gen: u64, src_rate: u32, channels: usize, bits: Option<u32>, codec: &str) {
        let d = &mut self.decks[deck];
        if d.gen != gen {
            return;
        }
        d.src_rate = src_rate;
        d.channels = channels;
        d.bits = bits;
        d.lossless = super::pcm::is_lossless(codec);
        if !self.exact && self.match_rate && !self.any_playing_except(deck) && src_rate as f64 != self.sr {
            let (lo, hi) = self.device_rates;
            if lo == 0 || (src_rate >= lo && src_rate <= hi) {
                self.want_rate = Some(src_rate);
            }
        }
    }

    pub fn render(&mut self, out: &mut [f32], frames: usize) {
        let sr = self.sr;
        if self.mix_l.len() < frames * 2 {
            self.mix_l.resize(frames * 2, 0.0);
        }
        out[..frames * 2].iter_mut().for_each(|v| *v = 0.0);
        let tap_on = self.tap_enabled;
        if tap_on {
            self.mix_l[..frames * 2].iter_mut().for_each(|v| *v = 0.0);
        }
        let clock = self.clock;
        let main = self.main;
        let events = self.events.clone();
        let mut master_curve: Option<Vec<f32>> = None;
        for (idx, d) in self.decks.iter_mut().enumerate() {
            let crossfading = idx != main;
            let active = d.playing && d.q.is_some() && !d.ended;
            if !active {
                if crossfading {
                    for i in 0..frames {
                        d.xf.at(clock + i as u64);
                    }
                }
                continue;
            }
            let q = d.q.clone().unwrap();
            let ch;
            let mut got;
            {
                let mut st = q.st.lock();
                if st.epoch != d.epoch_seen {
                    d.epoch_seen = st.epoch;
                    d.reset_transport();
                }
                ch = st.channels.max(1);
                d.channels = ch;
                let mode = d.desired_mode();
                if mode != d.mode {
                    match mode {
                        Mode::Stretch => {
                            let need_new = d.stretch.as_ref().map(|(_, c)| *c != ch).unwrap_or(true);
                            if need_new {
                                d.stretch = Some((Stretch::preset_default(ch as u32, sr as u32), ch));
                            }
                            let (s, _) = d.stretch.as_mut().unwrap();
                            s.reset();
                            let lat = s.input_latency();
                            let take = lat.min(d.hist_frames);
                            if take > 0 {
                                let start = d.hist.len() - take * ch;
                                let pre: Vec<f32> = d.hist[start..].to_vec();
                                s.seek(&pre, d.rate);
                            }
                            d.in_acc = 0.0;
                        }
                        Mode::Vari => {
                            d.vari_buf.clear();
                            let keep = 1.min(d.hist_frames);
                            if keep > 0 {
                                let start = d.hist.len() - keep * ch;
                                d.vari_buf.extend_from_slice(&d.hist[start..]);
                                d.vari_pos = keep as f64;
                            } else {
                                d.vari_pos = 0.0;
                            }
                        }
                        Mode::Bypass => {
                            if d.mode == Mode::Vari {
                                let consumed_floor = d.vari_pos.floor() as usize;
                                let avail = d.vari_buf.len() / ch;
                                if consumed_floor < avail {
                                    let rest: Vec<f32> = d.vari_buf[consumed_floor * ch..].to_vec();
                                    for v in rest.iter().rev() {
                                        st.buf.push_front(*v);
                                    }
                                    st.head_time -= (avail - consumed_floor) as f64 / sr;
                                }
                                d.vari_buf.clear();
                            }
                        }
                    }
                    d.mode = mode;
                }
                d.tmp_out.clear();
                d.tmp_out.resize(frames * ch, 0.0);
                let avail = st.buf.len() / ch;
                got = 0usize;
                match d.mode {
                    Mode::Bypass => {
                        let n = avail.min(frames);
                        for (i, v) in st.buf.drain(..n * ch).enumerate() {
                            d.tmp_out[i] = v;
                        }
                        st.head_time += n as f64 / sr;
                        got = n;
                        d.latency_frames = 0.0;
                        let slice: Vec<f32> = d.tmp_out[..n * ch].to_vec();
                        drop(st);
                        d.push_hist(&slice, ch, sr);
                    }
                    Mode::Stretch => {
                        d.in_acc += frames as f64 * d.rate;
                        let want = d.in_acc.floor() as usize;
                        let n = avail.min(want);
                        let eof = st.eof;
                        if n == want || eof {
                            d.in_acc -= n as f64;
                            d.tmp_in.clear();
                            d.tmp_in.extend(st.buf.drain(..n * ch));
                            st.head_time += n as f64 / sr;
                            drop(st);
                            let (s, _) = d.stretch.as_mut().unwrap();
                            s.process(&d.tmp_in, &mut d.tmp_out);
                            d.latency_frames = s.input_latency() as f64 + s.output_latency() as f64 * d.rate;
                            got = if n == want { frames } else { (n as f64 / d.rate) as usize };
                            let tin = std::mem::take(&mut d.tmp_in);
                            d.push_hist(&tin, ch, sr);
                            d.tmp_in = tin;
                        } else {
                            d.in_acc -= frames as f64 * d.rate;
                            drop(st);
                        }
                    }
                    Mode::Vari => {
                        let last_needed = (d.vari_pos + (frames as f64) * d.rate).floor() as usize + 3;
                        let have = d.vari_buf.len() / ch;
                        if last_needed > have {
                            let need = last_needed - have;
                            let n = avail.min(need);
                            let drained: Vec<f32> = st.buf.drain(..n * ch).collect();
                            st.head_time += n as f64 / sr;
                            d.vari_buf.extend_from_slice(&drained);
                            let eof = st.eof;
                            drop(st);
                            d.push_hist(&drained, ch, sr);
                            if n < need && !eof {
                                got = 0;
                            } else {
                                got = frames;
                            }
                        } else {
                            drop(st);
                            got = frames;
                        }
                        if got > 0 {
                            let have = d.vari_buf.len() / ch;
                            let buf = &d.vari_buf;
                            let fetch = |i: isize, c: usize| -> f32 {
                                if i < 0 || i as usize >= have { 0.0 } else { buf[i as usize * ch + c] }
                            };
                            let mut pos = d.vari_pos;
                            let mut produced = 0;
                            for f in 0..frames {
                                let i = pos.floor() as isize;
                                if i as usize >= have {
                                    break;
                                }
                                let t = (pos - i as f64) as f32;
                                for c in 0..ch {
                                    let y0 = fetch(i - 1, c);
                                    let y1 = fetch(i, c);
                                    let y2 = fetch(i + 1, c);
                                    let y3 = fetch(i + 2, c);
                                    let c0 = y1;
                                    let c1 = 0.5 * (y2 - y0);
                                    let c2 = y0 - 2.5 * y1 + 2.0 * y2 - 0.5 * y3;
                                    let c3 = 0.5 * (y3 - y0) + 1.5 * (y1 - y2);
                                    d.tmp_out[f * ch + c] = ((c3 * t + c2) * t + c1) * t + c0;
                                }
                                pos += d.rate;
                                produced += 1;
                            }
                            got = produced;
                            let drop_frames = (pos.floor() as usize).saturating_sub(1).min(have);
                            d.vari_buf.drain(..drop_frames * ch);
                            d.vari_pos = pos - drop_frames as f64;
                            d.latency_frames = (d.vari_buf.len() / ch) as f64 - d.vari_pos;
                        }
                    }
                }
                if got == 0 {
                    let st = q.st.lock();
                    let eof = st.eof && st.buf.is_empty();
                    drop(st);
                    if eof {
                        d.ended = true;
                        d.playing = false;
                        emit(&events, "ended", idx, d.gen, json!({}));
                        continue;
                    }
                    if !d.waiting {
                        d.waiting = true;
                        emit(&events, "waiting", idx, d.gen, json!({}));
                    }
                } else if d.waiting {
                    d.waiting = false;
                    emit(&events, "playing", idx, d.gen, json!({}));
                }
                if d.seek_pending && got > 0 {
                    d.seek_pending = false;
                    emit(&events, "seeked", idx, d.gen, json!({}));
                }
                let st = q.st.lock();
                let head = st.head_time;
                let at_end = st.eof && st.buf.is_empty();
                drop(st);
                d.media_pos = head - match d.mode {
                    Mode::Vari => (d.vari_buf.len() / ch) as f64 / sr - d.vari_pos / sr,
                    _ => 0.0,
                };
                d.out_pos = head - d.latency_frames / sr;
                if at_end && got < frames && got > 0 {
                    d.ended = true;
                    d.playing = false;
                    emit(&events, "ended", idx, d.gen, json!({}));
                }
            }

            if d.stereo.len() < frames * 2 {
                d.stereo.resize(frames * 2, 0.0);
            }
            let use_hrtf = ch > 2 && d.hrtf.is_some();
            for f in 0..frames {
                let fr = &d.tmp_out[f * ch..f * ch + ch];
                let (l, r) = if use_hrtf {
                    let (mut l, mut r) = (0.0f64, 0.0f64);
                    d.hrtf.as_mut().unwrap().process_frame(fr, &mut l, &mut r);
                    (l as f32, r as f32)
                } else {
                    downmix_to_stereo(fr)
                };
                let g = d.volume.at(clock + f as u64) * d.mute_gain.at(clock + f as u64)
                    * if crossfading { d.xf.at(clock + f as u64) } else { 1.0 };
                d.stereo[f * 2] = l * g as f32;
                d.stereo[f * 2 + 1] = r * g as f32;
            }
            d.dsp.process(&mut d.stereo[..frames * 2], frames, use_hrtf);
            if tap_on {
                for i in 0..frames * 2 {
                    self.mix_l[i] += d.stereo[i];
                }
            }
            if idx == main {
                let mc = master_curve.get_or_insert_with(|| {
                    (0..frames).map(|i| self.master.at(clock + i as u64) as f32).collect()
                });
                for f in 0..frames {
                    out[f * 2] += d.stereo[f * 2] * mc[f];
                    out[f * 2 + 1] += d.stereo[f * 2 + 1] * mc[f];
                }
            } else {
                for i in 0..frames * 2 {
                    out[i] += d.stereo[i];
                }
            }
        }
        if master_curve.is_none() {
            for i in 0..frames {
                self.master.at(clock + i as u64);
            }
        }
        for v in out[..frames * 2].iter_mut() {
            *v = v.clamp(-1.0, 1.0);
        }
        if tap_on {
            let cap = self.tap_cap.max(8192);
            self.tap.extend_from_slice(&self.mix_l[..frames * 2]);
            if self.tap.len() > cap {
                let drop = self.tap.len() - cap;
                self.tap.drain(..drop);
            }
        }
        self.clock += frames as u64;
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn render_exact(&mut self, out: &mut [f32], frames: usize, out_ch: usize) {
        let sr = self.sr;
        let out_ch = out_ch.max(1);
        out[..frames * out_ch].iter_mut().for_each(|v| *v = 0.0);
        let mut f = 0;
        if !self.exact_tail.is_empty() {
            let ch = self.exact_tail_ch.max(1);
            let n = (self.exact_tail.len() / ch).min(frames);
            for i in 0..n {
                map_channels(&self.exact_tail[i * ch..i * ch + ch], &mut out[i * out_ch..(i + 1) * out_ch]);
            }
            self.exact_tail.drain(..n * ch);
            f = n;
        }
        let main = self.main;
        let d = &mut self.decks[main];
        if d.playing && !d.ended && f < frames {
            if let Some(q) = d.q.clone() {
                let want = frames - f;
                let mut st = q.st.lock();
                if st.epoch != d.epoch_seen {
                    d.epoch_seen = st.epoch;
                    d.reset_transport();
                }
                let ch = st.channels.max(1);
                d.channels = ch;
                let got = (st.buf.len() / ch).min(want);
                d.tmp_out.clear();
                d.tmp_out.extend(st.buf.drain(..got * ch));
                st.head_time += got as f64 / sr;
                let head = st.head_time;
                let at_end = st.eof && st.buf.is_empty();
                drop(st);
                if got == 0 {
                    if at_end {
                        d.ended = true;
                        d.playing = false;
                        emit(&self.events, "ended", main, d.gen, json!({}));
                    } else if !d.waiting {
                        d.waiting = true;
                        emit(&self.events, "waiting", main, d.gen, json!({}));
                    }
                } else {
                    if d.waiting {
                        d.waiting = false;
                        emit(&self.events, "playing", main, d.gen, json!({}));
                        if self.exact_fed {
                            let n = ((sr * 0.004) as usize).max(1);
                            self.exact_ramp = (n, n);
                        }
                    }
                    if d.seek_pending {
                        d.seek_pending = false;
                        emit(&self.events, "seeked", main, d.gen, json!({}));
                    }
                    self.exact_fed = true;
                    for i in 0..got {
                        let o = &mut out[(f + i) * out_ch..(f + i + 1) * out_ch];
                        map_channels(&d.tmp_out[i * ch..(i + 1) * ch], o);
                        let (left, len) = self.exact_ramp;
                        if left > 0 {
                            let g = (len - left + 1) as f32 / (len + 1) as f32;
                            o.iter_mut().for_each(|v| *v *= g);
                            self.exact_ramp.0 -= 1;
                        }
                    }
                    if at_end && got < want {
                        d.ended = true;
                        d.playing = false;
                        emit(&self.events, "ended", main, d.gen, json!({}));
                    }
                }
                d.media_pos = head;
                d.out_pos = head;
            }
        }
        let d = &mut self.decks[main];
        for i in 0..frames {
            let c = self.clock + i as u64;
            self.master.at(c);
            d.volume.at(c);
            d.mute_gain.at(c);
        }
        if self.tap_enabled {
            for i in 0..frames {
                let o = &out[i * out_ch..(i + 1) * out_ch];
                let r = if out_ch > 1 { o[1] } else { o[0] };
                self.tap.push(o[0]);
                self.tap.push(r);
            }
            let cap = self.tap_cap.max(8192);
            if self.tap.len() > cap {
                let drop = self.tap.len() - cap;
                self.tap.drain(..drop);
            }
        }
        self.clock += frames as u64;
    }

    pub fn positions(&self) -> Vec<Value> {
        self.decks
            .iter()
            .enumerate()
            .filter(|(_, d)| d.q.is_some())
            .map(|(i, d)| {
                let buffered = d.q.as_ref().map(|q| {
                    let st = q.st.lock();
                    (st.head_time + st.buf.len() as f64 / st.channels.max(1) as f64 / st.rate.max(1) as f64, st.eof)
                });
                json!({
                    "deck": i,
                    "gen": d.gen,
                    "t": d.reported_time(self.device_latency),
                    "playing": d.playing && !d.waiting,
                    "rate": d.rate,
                    "buffered": buffered.map(|b| b.0),
                    "eof": buffered.map(|b| b.1),
                })
            })
            .collect()
    }
}

pub fn target_frames(sr: f64, rate: f64) -> usize {
    (sr * (1.5f64).max(rate * 0.75)) as usize
}
