use super::decoder::DeckQueue;
use super::dsp::{BandCfg, DspConfig};
use super::mixer::Mixer;
use super::pcm::{Converter, PcmFormat};
use serde_json::Value;

fn i24_to_f32(x: i32) -> f32 {
    ((x << 8) as f64 / 2_147_483_648.0) as f32
}

fn i16_to_f32(x: i16) -> f32 {
    x as f32 / 32_768.0
}

fn samples_24(n: usize) -> Vec<i32> {
    let mut v = vec![-8_388_608, 8_388_607, 0, 1, -1, 4_194_304, -4_194_305, 123_457];
    let mut s = 0x1234_5678u32;
    while v.len() < n {
        s ^= s << 13;
        s ^= s >> 17;
        s ^= s << 5;
        v.push(((s >> 8) as i32) - 8_388_608);
    }
    v
}

fn exact_mixer(sr: u32, ch: usize, data: &[f32]) -> (Mixer, crossbeam_channel::Receiver<Value>) {
    let (tx, rx) = crossbeam_channel::unbounded();
    let mut m = Mixer::new(sr as f64, tx);
    m.configure_dsp(DspConfig {
        eq_enabled: true,
        preamp_db: 6.0,
        bands: vec![BandCfg { freq: 1000.0, kind: "peaking".into(), q: 1.0, gain: 9.0, channel: String::new() }],
        mono: true,
        ..Default::default()
    });
    let q = DeckQueue::new(sr, 0.0);
    {
        let mut st = q.st.lock();
        st.channels = ch;
        st.src_rate = sr;
        st.seeking = false;
        st.eof = true;
        st.buf.extend(data.iter().copied());
    }
    let (ctx, _crx) = crossbeam_channel::unbounded();
    m.attach(0, 1, q, ctx, 0.0);
    m.on_meta(0, 1, sr, ch, Some(24), "flac");
    m.set_deck(0, Some(0.31), None, None, None);
    m.master.jump(0.42);
    m.exact = true;
    m.decks[0].playing = true;
    (m, rx)
}

fn render_all(m: &mut Mixer, out_ch: usize, total_frames: usize, period: usize) -> Vec<f32> {
    let mut out = Vec::new();
    let mut buf = vec![0f32; period * out_ch];
    while out.len() < total_frames * out_ch {
        m.render_exact(&mut buf, period, out_ch);
        out.extend_from_slice(&buf);
    }
    out.truncate(total_frames * out_ch);
    out
}

#[test]
fn bit_perfect_24_bit_reaches_output_conversion_byte_identical() {
    let src = samples_24(48_000 * 2);
    let data: Vec<f32> = src.iter().map(|&x| i24_to_f32(x)).collect();
    let (mut m, rx) = exact_mixer(96_000, 2, &data);
    let out = render_all(&mut m, 2, src.len() / 2, 480);
    assert_eq!(out.len(), src.len());

    let mut bytes = Vec::new();
    let mut c = Converter::new(PcmFormat::I24In32, 24);
    assert!(!c.dither);
    c.write(&out, &mut bytes);
    let want: Vec<u8> = src.iter().flat_map(|&x| (x << 8).to_le_bytes()).collect();
    assert_eq!(bytes, want);

    let mut c = Converter::new(PcmFormat::I24, 24);
    c.write(&out, &mut bytes);
    let want: Vec<u8> = src.iter().flat_map(|&x| x.to_le_bytes()[..3].to_vec()).collect();
    assert_eq!(bytes, want);

    let mut c = Converter::new(PcmFormat::I32, 24);
    c.write(&out, &mut bytes);
    let want: Vec<u8> = src.iter().flat_map(|&x| (x << 8).to_le_bytes()).collect();
    assert_eq!(bytes, want);

    let mut c = Converter::new(PcmFormat::F32, 24);
    c.write(&out, &mut bytes);
    let want: Vec<u8> = data.iter().flat_map(|x| x.to_le_bytes()).collect();
    assert_eq!(bytes, want);

    m.render_exact(&mut [0f32; 960], 480, 2);
    let evs: Vec<Value> = rx.try_iter().collect();
    assert!(evs.iter().any(|e| e["type"] == "ended"));
    assert!(evs.iter().all(|e| e["type"] != "waiting"));
}

#[test]
fn bit_perfect_16_bit_and_mono_duplication() {
    let src: Vec<i16> = (0..20_000).map(|i| ((i * 7919) % 65_536 - 32_768) as i16).collect();
    let data: Vec<f32> = src.iter().map(|&x| i16_to_f32(x)).collect();
    let (mut m, _rx) = exact_mixer(44_100, 1, &data);
    let out = render_all(&mut m, 2, src.len(), 441);
    let mut bytes = Vec::new();
    let mut c = Converter::new(PcmFormat::I16, 16);
    c.write(&out, &mut bytes);
    let want: Vec<u8> = src.iter().flat_map(|&x| [x.to_le_bytes(), x.to_le_bytes()].concat()).collect();
    assert_eq!(bytes, want);
}

#[test]
fn seek_and_pause_fade_instead_of_cutting() {
    let data = vec![0.5f32; 96_000 * 2];
    let (mut m, _rx) = exact_mixer(48_000, 2, &data);
    let mut buf = vec![0f32; 960];
    m.render_exact(&mut buf, 480, 2);
    assert!(buf.iter().all(|v| *v == 0.5));
    m.pause(0);
    m.render_exact(&mut buf, 480, 2);
    let tail: Vec<f32> = buf.iter().step_by(2).copied().collect();
    assert!(tail[0] > 0.45 && tail[0] < 0.5);
    assert!(tail.windows(2).all(|w| w[1] <= w[0]));
    assert!(tail[200..].iter().all(|v| *v == 0.0));
    m.decks[0].playing = true;
    m.render_exact(&mut buf, 480, 2);
    assert!(buf[0] > 0.0 && buf[0] < 0.01);
    assert_eq!(buf[958], 0.5);
}
