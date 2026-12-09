use serde::Deserialize;
use std::f64::consts::PI;

#[derive(Clone, Copy, PartialEq, Debug, Default)]
pub enum FilterType {
    Lowpass,
    Highpass,
    Bandpass,
    Lowshelf,
    Highshelf,
    #[default]
    Peaking,
    Notch,
    Allpass,
}

impl FilterType {
    pub fn parse(s: &str) -> Self {
        match s {
            "lowpass" => Self::Lowpass,
            "highpass" => Self::Highpass,
            "bandpass" => Self::Bandpass,
            "lowshelf" => Self::Lowshelf,
            "highshelf" => Self::Highshelf,
            "notch" => Self::Notch,
            "allpass" => Self::Allpass,
            _ => Self::Peaking,
        }
    }
}

#[derive(Clone, Copy, Default)]
struct Coeffs {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
}

fn coeffs(kind: FilterType, freq: f64, q: f64, gain_db: f64, sr: f64) -> Coeffs {
    let nyq = sr * 0.5;
    let f = (freq / nyq).clamp(0.0, 1.0);
    let a = 10f64.powf(gain_db / 40.0);
    let unity = Coeffs { b0: 1.0, ..Default::default() };
    if f <= 0.0 {
        return match kind {
            FilterType::Lowpass | FilterType::Bandpass => Coeffs::default(),
            FilterType::Lowshelf => Coeffs { b0: a * a, ..Default::default() },
            FilterType::Allpass => Coeffs { b0: -1.0, ..Default::default() },
            _ => unity,
        };
    }
    if f >= 1.0 {
        return match kind {
            FilterType::Highpass | FilterType::Bandpass => Coeffs::default(),
            FilterType::Highshelf => Coeffs { b0: a * a, ..Default::default() },
            _ => unity,
        };
    }
    let w0 = PI * f;
    let (sn, cs) = w0.sin_cos();
    let q = q.max(1e-4);
    let (b0, b1, b2, a0, a1, a2) = match kind {
        FilterType::Lowpass => {
            let al = sn / (2.0 * 10f64.powf(q / 20.0));
            ((1.0 - cs) / 2.0, 1.0 - cs, (1.0 - cs) / 2.0, 1.0 + al, -2.0 * cs, 1.0 - al)
        }
        FilterType::Highpass => {
            let al = sn / (2.0 * 10f64.powf(q / 20.0));
            ((1.0 + cs) / 2.0, -(1.0 + cs), (1.0 + cs) / 2.0, 1.0 + al, -2.0 * cs, 1.0 - al)
        }
        FilterType::Bandpass => {
            let al = sn / (2.0 * q);
            (al, 0.0, -al, 1.0 + al, -2.0 * cs, 1.0 - al)
        }
        FilterType::Notch => {
            let al = sn / (2.0 * q);
            (1.0, -2.0 * cs, 1.0, 1.0 + al, -2.0 * cs, 1.0 - al)
        }
        FilterType::Allpass => {
            let al = sn / (2.0 * q);
            (1.0 - al, -2.0 * cs, 1.0 + al, 1.0 + al, -2.0 * cs, 1.0 - al)
        }
        FilterType::Peaking => {
            let al = sn / (2.0 * q);
            (1.0 + al * a, -2.0 * cs, 1.0 - al * a, 1.0 + al / a, -2.0 * cs, 1.0 - al / a)
        }
        FilterType::Lowshelf => {
            let al = sn / 2.0 * 2f64.sqrt();
            let k = 2.0 * al * a.sqrt();
            (
                a * ((a + 1.0) - (a - 1.0) * cs + k),
                2.0 * a * ((a - 1.0) - (a + 1.0) * cs),
                a * ((a + 1.0) - (a - 1.0) * cs - k),
                (a + 1.0) + (a - 1.0) * cs + k,
                -2.0 * ((a - 1.0) + (a + 1.0) * cs),
                (a + 1.0) + (a - 1.0) * cs - k,
            )
        }
        FilterType::Highshelf => {
            let al = sn / 2.0 * 2f64.sqrt();
            let k = 2.0 * al * a.sqrt();
            (
                a * ((a + 1.0) + (a - 1.0) * cs + k),
                -2.0 * a * ((a - 1.0) + (a + 1.0) * cs),
                a * ((a + 1.0) + (a - 1.0) * cs - k),
                (a + 1.0) - (a - 1.0) * cs + k,
                2.0 * ((a - 1.0) - (a + 1.0) * cs),
                (a + 1.0) - (a - 1.0) * cs - k,
            )
        }
    };
    let inv = 1.0 / a0;
    Coeffs { b0: b0 * inv, b1: b1 * inv, b2: b2 * inv, a1: a1 * inv, a2: a2 * inv }
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub struct BandParams {
    pub kind: FilterType,
    pub freq: f64,
    pub q: f64,
    pub gain: f64,
}

pub struct Biquad {
    target: BandParams,
    cur: BandParams,
    c: Coeffs,
    z: [[f64; 2]; 2],
    dirty: bool,
}

const SMOOTH_BLOCK: usize = 64;

impl Biquad {
    pub fn new(p: BandParams, sr: f64) -> Self {
        Self { target: p, cur: p, c: coeffs(p.kind, p.freq, p.q, p.gain, sr), z: [[0.0; 2]; 2], dirty: false }
    }

    pub fn set(&mut self, p: BandParams) {
        if p.kind != self.target.kind {
            self.cur.kind = p.kind;
        }
        if p != self.target {
            self.target = p;
            self.dirty = true;
        }
    }

    pub fn reset(&mut self) {
        self.z = [[0.0; 2]; 2];
    }

    fn step_params(&mut self, sr: f64, n: usize) {
        if !self.dirty {
            return;
        }
        let k = 1.0 - (-(n as f64) / (0.008 * sr)).exp();
        let t = self.target;
        let c = &mut self.cur;
        c.kind = t.kind;
        c.freq += (t.freq - c.freq) * k;
        c.q += (t.q - c.q) * k;
        c.gain += (t.gain - c.gain) * k;
        if (c.freq - t.freq).abs() < 1e-3 && (c.q - t.q).abs() < 1e-5 && (c.gain - t.gain).abs() < 1e-4 {
            *c = t;
            self.dirty = false;
        }
        self.c = coeffs(c.kind, c.freq, c.q, c.gain, sr);
    }

    #[inline]
    fn tick(&mut self, ch: usize, x: f64) -> f64 {
        let c = &self.c;
        let z = &mut self.z[ch];
        let y = c.b0 * x + z[0];
        z[0] = c.b1 * x - c.a1 * y + z[1];
        z[1] = c.b2 * x - c.a2 * y;
        y
    }

    pub fn process_mono(&mut self, buf: &mut [f64], ch: usize, sr: f64) {
        for chunk in buf.chunks_mut(SMOOTH_BLOCK) {
            self.step_params(sr, chunk.len());
            for s in chunk.iter_mut() {
                *s = self.tick(ch, *s);
            }
        }
    }

    pub fn process_stereo(&mut self, l: &mut [f64], r: &mut [f64], sr: f64) {
        let n = l.len();
        let mut i = 0;
        while i < n {
            let e = (i + SMOOTH_BLOCK).min(n);
            self.step_params(sr, e - i);
            for j in i..e {
                l[j] = self.tick(0, l[j]);
                r[j] = self.tick(1, r[j]);
            }
            i = e;
        }
    }

    pub fn flush_denormals(&mut self) {
        for z in self.z.iter_mut() {
            for v in z.iter_mut() {
                if v.abs() < 1e-30 {
                    *v = 0.0;
                }
            }
        }
    }
}

pub struct SmoothGain {
    pub target: f64,
    pub cur: f64,
    coef: f64,
}

impl SmoothGain {
    pub fn new(v: f64) -> Self {
        Self { target: v, cur: v, coef: 0.0 }
    }
    pub fn set_rate(&mut self, sr: f64, tau: f64) {
        self.coef = (-1.0 / (tau * sr)).exp();
    }
    #[inline]
    pub fn next(&mut self) -> f64 {
        if self.cur != self.target {
            self.cur = self.target + (self.cur - self.target) * self.coef;
            if (self.cur - self.target).abs() < 1e-7 {
                self.cur = self.target;
            }
        }
        self.cur
    }
}

#[derive(Deserialize, Clone, Debug, Default)]
#[serde(rename_all = "camelCase")]
pub struct BandCfg {
    pub freq: f64,
    #[serde(rename = "type")]
    pub kind: String,
    pub q: f64,
    pub gain: f64,
    #[serde(default)]
    pub channel: String,
}

#[derive(Deserialize, Clone, Debug, Default)]
#[serde(rename_all = "camelCase")]
pub struct CrossfeedCfg {
    pub enabled: bool,
    pub cutoff: f64,
    pub cross_gain_db: f64,
    pub delay_ms: f64,
}

#[derive(Deserialize, Clone, Debug, Default)]
#[serde(rename_all = "camelCase")]
pub struct HrtfIr {
    pub index: usize,
    #[serde(default)]
    pub lfe: bool,
    #[serde(default)]
    pub left: Vec<f32>,
    #[serde(default)]
    pub right: Vec<f32>,
    #[serde(default)]
    pub sample_rate: f64,
}

#[derive(Deserialize, Clone, Debug, Default)]
#[serde(rename_all = "camelCase")]
pub struct BinauralCfg {
    pub enabled: bool,
    #[serde(default)]
    pub multichannel: bool,
    pub crossfeed: CrossfeedCfg,
    pub widening_enabled: bool,
    pub widening_amount: f64,
    #[serde(default)]
    pub hrtf: Vec<HrtfIr>,
}

#[derive(Deserialize, Clone, Debug, Default)]
#[serde(rename_all = "camelCase")]
pub struct DspConfig {
    pub eq_enabled: bool,
    pub preamp_db: f64,
    pub bands: Vec<BandCfg>,
    pub ms_enabled: bool,
    pub geq_enabled: bool,
    pub geq_preamp_db: f64,
    pub geq_bands: Vec<BandCfg>,
    pub mono: bool,
    pub binaural: BinauralCfg,
}

fn band_params(b: &BandCfg, gain: f64) -> BandParams {
    BandParams { kind: FilterType::parse(&b.kind), freq: b.freq, q: b.q, gain }
}

struct Chain {
    filters: Vec<Biquad>,
}

impl Chain {
    fn new() -> Self {
        Self { filters: Vec::new() }
    }

    fn configure(&mut self, params: &[BandParams], sr: f64) {
        if self.filters.len() != params.len() {
            let old: Vec<Biquad> = std::mem::take(&mut self.filters);
            let mut old = old.into_iter();
            for p in params {
                match old.next() {
                    Some(mut f) => {
                        f.set(*p);
                        self.filters.push(f);
                    }
                    None => self.filters.push(Biquad::new(*p, sr)),
                }
            }
        } else {
            for (f, p) in self.filters.iter_mut().zip(params) {
                f.set(*p);
            }
        }
    }

    fn process_stereo(&mut self, l: &mut [f64], r: &mut [f64], sr: f64) {
        for f in self.filters.iter_mut() {
            f.process_stereo(l, r, sr);
            f.flush_denormals();
        }
    }

    fn process_mono(&mut self, x: &mut [f64], sr: f64) {
        for f in self.filters.iter_mut() {
            f.process_mono(x, 0, sr);
            f.flush_denormals();
        }
    }

    fn reset(&mut self) {
        for f in self.filters.iter_mut() {
            f.reset();
        }
    }
}

struct FracDelay {
    buf: Vec<f64>,
    pos: usize,
}

impl FracDelay {
    fn new() -> Self {
        Self { buf: vec![0.0; 2048], pos: 0 }
    }
    #[inline]
    fn tick(&mut self, x: f64, delay: f64) -> f64 {
        let n = self.buf.len();
        self.buf[self.pos] = x;
        let d = delay.clamp(0.0, (n - 2) as f64);
        let di = d.floor() as usize;
        let fr = d - di as f64;
        let i0 = (self.pos + n - di) % n;
        let i1 = (self.pos + n - di - 1) % n;
        let y = self.buf[i0] * (1.0 - fr) + self.buf[i1] * fr;
        self.pos = (self.pos + 1) % n;
        y
    }
    fn reset(&mut self) {
        self.buf.iter_mut().for_each(|v| *v = 0.0);
    }
}

pub struct Convolver {
    ir: Vec<f64>,
    hist: Vec<f64>,
    pos: usize,
}

impl Convolver {
    pub fn new(ir: &[f32]) -> Self {
        let n = ir.len().max(1);
        Self { ir: ir.iter().map(|v| *v as f64).collect(), hist: vec![0.0; n * 2], pos: 0 }
    }
    #[inline]
    pub fn tick(&mut self, x: f64) -> f64 {
        let n = self.ir.len();
        if n == 0 {
            return 0.0;
        }
        self.pos = if self.pos == 0 { n - 1 } else { self.pos - 1 };
        self.hist[self.pos] = x;
        self.hist[self.pos + n] = x;
        let h = &self.hist[self.pos..self.pos + n];
        let mut acc = 0.0;
        for (a, b) in h.iter().zip(self.ir.iter()) {
            acc += a * b;
        }
        acc
    }
}

pub struct HrtfBank {
    pub channels: Vec<Option<(Convolver, Convolver)>>,
}

impl HrtfBank {
    pub fn new(irs: &[HrtfIr], sr: f64) -> Option<Self> {
        if irs.is_empty() {
            return None;
        }
        let max = irs.iter().map(|i| i.index).max().unwrap_or(0) + 1;
        let mut channels: Vec<Option<(Convolver, Convolver)>> = (0..max).map(|_| None).collect();
        for ir in irs {
            if ir.lfe {
                continue;
            }
            let (l, r) = if ir.sample_rate > 0.0 && (ir.sample_rate - sr).abs() > 1.0 {
                (resample_ir(&ir.left, ir.sample_rate, sr), resample_ir(&ir.right, ir.sample_rate, sr))
            } else {
                (ir.left.clone(), ir.right.clone())
            };
            channels[ir.index] = Some((Convolver::new(&l), Convolver::new(&r)));
        }
        Some(Self { channels })
    }

    pub fn process_frame(&mut self, input: &[f32], out_l: &mut f64, out_r: &mut f64) {
        let mut l = 0.0;
        let mut r = 0.0;
        for (i, x) in input.iter().enumerate().take(6) {
            let x = *x as f64;
            if i == 3 {
                l += x * 0.5;
                r += x * 0.5;
                continue;
            }
            if let Some(Some((cl, cr))) = self.channels.get_mut(i) {
                l += cl.tick(x);
                r += cr.tick(x);
            }
        }
        *out_l = l;
        *out_r = r;
    }
}

fn resample_ir(ir: &[f32], from: f64, to: f64) -> Vec<f32> {
    let ratio = from / to;
    let n = ((ir.len() as f64) / ratio).ceil() as usize;
    let gain = (to / from) as f32;
    (0..n)
        .map(|i| {
            let p = i as f64 * ratio;
            let i0 = p.floor() as usize;
            let fr = (p - i0 as f64) as f32;
            let a = ir.get(i0).copied().unwrap_or(0.0);
            let b = ir.get(i0 + 1).copied().unwrap_or(0.0);
            (a + (b - a) * fr) * gain
        })
        .collect()
}

pub struct Dsp {
    sr: f64,
    cfg: DspConfig,
    preamp: SmoothGain,
    geq_preamp: SmoothGain,
    eq: Chain,
    mid: Chain,
    side: Chain,
    geq: Chain,
    cf_lp_lr: Biquad,
    cf_lp_rl: Biquad,
    cf_d_lr: FracDelay,
    cf_d_rl: FracDelay,
    cf_direct: SmoothGain,
    cf_cross: SmoothGain,
    cf_delay: SmoothGain,
    w_mid: SmoothGain,
    w_side: SmoothGain,
    l: Vec<f64>,
    r: Vec<f64>,
    t: Vec<f64>,
    u: Vec<f64>,
}

impl Dsp {
    pub fn new(sr: f64) -> Self {
        let lp = BandParams { kind: FilterType::Lowpass, freq: 700.0, q: 0.707, gain: 0.0 };
        let mut d = Self {
            sr,
            cfg: DspConfig::default(),
            preamp: SmoothGain::new(1.0),
            geq_preamp: SmoothGain::new(1.0),
            eq: Chain::new(),
            mid: Chain::new(),
            side: Chain::new(),
            geq: Chain::new(),
            cf_lp_lr: Biquad::new(lp, sr),
            cf_lp_rl: Biquad::new(lp, sr),
            cf_d_lr: FracDelay::new(),
            cf_d_rl: FracDelay::new(),
            cf_direct: SmoothGain::new(1.0),
            cf_cross: SmoothGain::new(0.0),
            cf_delay: SmoothGain::new(0.0),
            w_mid: SmoothGain::new(1.0),
            w_side: SmoothGain::new(1.0),
            l: Vec::new(),
            r: Vec::new(),
            t: Vec::new(),
            u: Vec::new(),
        };
        d.set_rates();
        d
    }

    fn set_rates(&mut self) {
        let sr = self.sr;
        for g in [
            &mut self.preamp,
            &mut self.geq_preamp,
            &mut self.cf_direct,
            &mut self.cf_cross,
            &mut self.cf_delay,
            &mut self.w_mid,
            &mut self.w_side,
        ] {
            g.set_rate(sr, 0.008);
        }
    }

    pub fn configure(&mut self, cfg: DspConfig) {
        let sr = self.sr;
        let was_ms = self.cfg.ms_enabled;
        let was_eq = self.cfg.eq_enabled;
        let was_geq = self.cfg.geq_enabled;
        let eqp: Vec<BandParams> = cfg.bands.iter().map(|b| band_params(b, b.gain)).collect();
        let midp: Vec<BandParams> = cfg
            .bands
            .iter()
            .map(|b| band_params(b, if b.channel == "side" { 0.0 } else { b.gain }))
            .collect();
        let sidep: Vec<BandParams> = cfg
            .bands
            .iter()
            .map(|b| band_params(b, if b.channel == "mid" { 0.0 } else { b.gain }))
            .collect();
        let geqp: Vec<BandParams> = cfg.geq_bands.iter().map(|b| band_params(b, b.gain)).collect();
        self.eq.configure(&eqp, sr);
        self.mid.configure(&midp, sr);
        self.side.configure(&sidep, sr);
        self.geq.configure(&geqp, sr);
        if cfg.eq_enabled && !was_eq || cfg.ms_enabled != was_ms {
            self.eq.reset();
            self.mid.reset();
            self.side.reset();
        }
        if cfg.geq_enabled && !was_geq {
            self.geq.reset();
        }
        self.preamp.target = 10f64.powf(cfg.preamp_db / 20.0);
        self.geq_preamp.target = 10f64.powf(cfg.geq_preamp_db / 20.0);
        let cf = &cfg.binaural.crossfeed;
        let cross = 10f64.powf(cf.cross_gain_db / 20.0);
        self.cf_cross.target = cross;
        self.cf_direct.target = 1.0 - cross * 0.5;
        self.cf_delay.target = cf.delay_ms / 1000.0 * sr;
        let lp = BandParams { kind: FilterType::Lowpass, freq: cf.cutoff.max(20.0), q: 0.707, gain: 0.0 };
        self.cf_lp_lr.set(lp);
        self.cf_lp_rl.set(lp);
        let amt = cfg.binaural.widening_amount.clamp(0.0, 2.0);
        self.w_mid.target = 2.0 - amt;
        self.w_side.target = amt;
        if cfg.binaural.enabled && !self.cfg.binaural.enabled {
            self.cf_d_lr.reset();
            self.cf_d_rl.reset();
            self.cf_lp_lr.reset();
            self.cf_lp_rl.reset();
        }
        self.cfg = cfg;
    }

    pub fn process(&mut self, inter: &mut [f32], frames: usize, mc_hrtf: bool) {
        let sr = self.sr;
        if self.l.len() < frames {
            self.l.resize(frames, 0.0);
            self.r.resize(frames, 0.0);
            self.t.resize(frames, 0.0);
            self.u.resize(frames, 0.0);
        }
        let (l, r) = (&mut self.l[..frames], &mut self.r[..frames]);
        for i in 0..frames {
            l[i] = inter[i * 2] as f64;
            r[i] = inter[i * 2 + 1] as f64;
        }
        let cfg = &self.cfg;

        if cfg.mono {
            for i in 0..frames {
                let m = (l[i] + r[i]) * 0.5;
                l[i] = m;
                r[i] = m;
            }
        }

        if cfg.binaural.enabled {
            if cfg.binaural.crossfeed.enabled && !mc_hrtf {
                let (t, u) = (&mut self.t[..frames], &mut self.u[..frames]);
                t.copy_from_slice(l);
                u.copy_from_slice(r);
                self.cf_lp_lr.process_mono(t, 0, sr);
                self.cf_lp_rl.process_mono(u, 0, sr);
                self.cf_lp_lr.flush_denormals();
                self.cf_lp_rl.flush_denormals();
                for i in 0..frames {
                    let dir = self.cf_direct.next();
                    let cr = self.cf_cross.next();
                    let dl = self.cf_delay.next();
                    let x_lr = self.cf_d_lr.tick(t[i], dl);
                    let x_rl = self.cf_d_rl.tick(u[i], dl);
                    let nl = l[i] * dir + x_rl * cr;
                    let nr = r[i] * dir + x_lr * cr;
                    l[i] = nl;
                    r[i] = nr;
                }
            }
            if cfg.binaural.widening_enabled {
                for i in 0..frames {
                    let mg = self.w_mid.next();
                    let sg = self.w_side.next();
                    let m = (l[i] + r[i]) * 0.5 * mg;
                    let s = (l[i] - r[i]) * 0.5 * sg;
                    l[i] = m + s;
                    r[i] = m - s;
                }
            }
        }

        if cfg.eq_enabled && !cfg.bands.is_empty() {
            for i in 0..frames {
                let g = self.preamp.next();
                l[i] *= g;
                r[i] *= g;
            }
            if cfg.ms_enabled {
                let (t, u) = (&mut self.t[..frames], &mut self.u[..frames]);
                for i in 0..frames {
                    t[i] = (l[i] + r[i]) * 0.5;
                    u[i] = (l[i] - r[i]) * 0.5;
                }
                self.mid.process_mono(t, sr);
                self.side.process_mono(u, sr);
                for i in 0..frames {
                    l[i] = t[i] + u[i];
                    r[i] = t[i] - u[i];
                }
            } else {
                self.eq.process_stereo(l, r, sr);
            }
        } else {
            self.preamp.cur = self.preamp.target;
        }

        if cfg.geq_enabled && !cfg.geq_bands.is_empty() {
            for i in 0..frames {
                let g = self.geq_preamp.next();
                l[i] *= g;
                r[i] *= g;
            }
            self.geq.process_stereo(l, r, sr);
        } else {
            self.geq_preamp.cur = self.geq_preamp.target;
        }

        for i in 0..frames {
            inter[i * 2] = l[i] as f32;
            inter[i * 2 + 1] = r[i] as f32;
        }
    }
}

pub fn downmix_to_stereo(frame: &[f32]) -> (f32, f32) {
    const H: f32 = std::f32::consts::FRAC_1_SQRT_2;
    match frame.len() {
        0 => (0.0, 0.0),
        1 => (frame[0], frame[0]),
        2 | 3 => (frame[0], frame[1]),
        4 => ((frame[0] + frame[2]) * 0.5, (frame[1] + frame[3]) * 0.5),
        5 => (frame[0] + H * (frame[2] + frame[3]), frame[1] + H * (frame[2] + frame[4])),
        6 | 7 => (frame[0] + H * (frame[2] + frame[4]), frame[1] + H * (frame[2] + frame[5])),
        _ => (
            frame[0] + H * (frame[2] + frame[4] + frame[6]),
            frame[1] + H * (frame[2] + frame[5] + frame[7]),
        ),
    }
}
