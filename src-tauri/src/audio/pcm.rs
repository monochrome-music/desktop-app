#![cfg_attr(not(windows), allow(dead_code))]

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PcmFormat {
    I24In32,
    I32,
    I24,
    I16,
    F32,
}

impl PcmFormat {
    pub const ALL: [PcmFormat; 5] = [PcmFormat::I24In32, PcmFormat::I32, PcmFormat::I24, PcmFormat::I16, PcmFormat::F32];

    pub fn store_bits(self) -> usize {
        match self {
            PcmFormat::I24 => 24,
            PcmFormat::I16 => 16,
            _ => 32,
        }
    }

    pub fn valid_bits(self) -> usize {
        match self {
            PcmFormat::I24In32 | PcmFormat::I24 => 24,
            PcmFormat::I16 => 16,
            _ => 32,
        }
    }

    pub fn precision(self) -> u32 {
        match self {
            PcmFormat::I32 => 32,
            PcmFormat::I16 => 16,
            _ => 24,
        }
    }

    pub fn bytes(self) -> usize {
        self.store_bits() / 8
    }

    pub fn is_float(self) -> bool {
        self == PcmFormat::F32
    }

    pub fn name(self) -> &'static str {
        match self {
            PcmFormat::I24In32 => "int24in32",
            PcmFormat::I32 => "int32",
            PcmFormat::I24 => "int24",
            PcmFormat::I16 => "int16",
            PcmFormat::F32 => "float32",
        }
    }
}

pub fn is_lossless(codec: &str) -> bool {
    let c = codec.to_ascii_lowercase();
    matches!(c.as_str(), "flac" | "alac" | "wavpack" | "wv" | "ape") || c.starts_with("pcm")
}

pub fn source_precision(bits: Option<u32>, lossless: bool, resampled: bool) -> u32 {
    match bits {
        Some(b) if lossless && !resampled && b > 0 => b.min(24),
        _ => 24,
    }
}

pub struct Converter {
    pub fmt: PcmFormat,
    pub dither: bool,
    seed: u32,
}

impl Converter {
    pub fn new(fmt: PcmFormat, src_precision: u32) -> Self {
        Self { fmt, dither: !fmt.is_float() && src_precision > fmt.precision(), seed: 0x9E37_79B9 }
    }

    pub fn set_source(&mut self, src_precision: u32) {
        self.dither = !self.fmt.is_float() && src_precision > self.fmt.precision();
    }

    #[inline]
    fn uniform(&mut self) -> f64 {
        let mut x = self.seed;
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        self.seed = x;
        x as f64 / 4_294_967_296.0 - 0.5
    }

    #[inline]
    fn quantize(&mut self, v: f32, bits: u32) -> i64 {
        let scale = (1i64 << (bits - 1)) as f64;
        let mut x = v as f64 * scale;
        if self.dither {
            x += self.uniform() + self.uniform();
        }
        (x.round() as i64).clamp(-(scale as i64), scale as i64 - 1)
    }

    pub fn write(&mut self, src: &[f32], out: &mut Vec<u8>) {
        out.clear();
        out.reserve(src.len() * self.fmt.bytes());
        match self.fmt {
            PcmFormat::F32 => {
                for &v in src {
                    out.extend_from_slice(&v.to_le_bytes());
                }
            }
            PcmFormat::I24In32 => {
                for &v in src {
                    out.extend_from_slice(&((self.quantize(v, 24) as i32) << 8).to_le_bytes());
                }
            }
            PcmFormat::I32 => {
                for &v in src {
                    out.extend_from_slice(&(self.quantize(v, 32) as i32).to_le_bytes());
                }
            }
            PcmFormat::I24 => {
                for &v in src {
                    out.extend_from_slice(&(self.quantize(v, 24) as i32).to_le_bytes()[..3]);
                }
            }
            PcmFormat::I16 => {
                for &v in src {
                    out.extend_from_slice(&(self.quantize(v, 16) as i16).to_le_bytes());
                }
            }
        }
    }
}

pub fn map_channels(frame: &[f32], out: &mut [f32]) {
    let (n, m) = (frame.len(), out.len());
    if n == m {
        out.copy_from_slice(frame);
        return;
    }
    out.iter_mut().for_each(|v| *v = 0.0);
    if n == 1 {
        out.iter_mut().take(2).for_each(|v| *v = frame[0]);
    } else if m <= 2 {
        let (l, r) = super::dsp::downmix_to_stereo(frame);
        if m == 1 {
            out[0] = (l + r) * 0.5;
        } else {
            out[0] = l;
            out[1] = r;
        }
    } else {
        out[..n.min(m)].copy_from_slice(&frame[..n.min(m)]);
    }
}

pub fn candidate_rates(target: u32) -> Vec<u32> {
    let mut v: Vec<u32> = [44_100, 48_000, 88_200, 96_000, 176_400, 192_000, 352_800, 384_000, 32_000, 22_050, 16_000]
        .into_iter()
        .filter(|r| *r != target)
        .collect();
    v.sort_by_key(|r| (*r < target, r.abs_diff(target)));
    v.insert(0, target);
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rates_prefer_target_then_nearest_higher() {
        assert_eq!(candidate_rates(44_100)[..3], [44_100, 48_000, 88_200]);
        assert_eq!(candidate_rates(192_000)[..3], [192_000, 352_800, 384_000]);
    }

    #[test]
    fn dither_only_when_reducing() {
        assert!(!Converter::new(PcmFormat::I24In32, 24).dither);
        assert!(!Converter::new(PcmFormat::I16, 16).dither);
        assert!(Converter::new(PcmFormat::I16, 24).dither);
        assert!(!Converter::new(PcmFormat::F32, 24).dither);
        assert_eq!(source_precision(Some(16), true, true), 24);
        assert_eq!(source_precision(Some(16), false, false), 24);
        assert_eq!(source_precision(Some(32), true, false), 24);
    }

    #[test]
    fn tpdf_dither_stays_within_one_lsb() {
        let mut c = Converter::new(PcmFormat::I16, 24);
        let x = 1000.3f32 / 32768.0;
        let mut out = Vec::new();
        let src = vec![x; 4096];
        c.write(&src, &mut out);
        let vals: Vec<i16> = out.chunks(2).map(|b| i16::from_le_bytes([b[0], b[1]])).collect();
        assert!(vals.iter().all(|v| (999..=1002).contains(v)));
        assert!(vals.iter().any(|v| *v != vals[0]));
        let mean = vals.iter().map(|v| *v as f64).sum::<f64>() / vals.len() as f64;
        assert!((mean - 1000.3).abs() < 0.05);
    }

    #[test]
    fn full_scale_is_clamped() {
        let mut c = Converter::new(PcmFormat::I16, 16);
        let mut out = Vec::new();
        c.write(&[1.0, -1.0], &mut out);
        assert_eq!(out, [0xFF, 0x7F, 0x00, 0x80]);
    }
}
