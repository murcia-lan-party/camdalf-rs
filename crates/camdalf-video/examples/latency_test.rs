//! Prueba automática de latencia extremo a extremo con un stream sintético.
//!
//! Genera fotogramas con su hora de captura en un código de barras, los
//! codifica con ffmpeg, los publica en un mediamtx local y los recibe con el
//! pipeline real de camdalf-video. Mide por fotograma:
//!   captura -> llegada del último paquete   (codificador + servidor + red)
//!   llegada -> imagen NV12 en RAM            (nuestro pipeline)
//!   captura -> imagen NV12 en RAM            (total)
//!
//!   latency_test --mediamtx RUTA [--encoder libx264|libopenh264|h264_vaapi|libx265|hevc_vaapi]
//!                [--seconds 15] [--size 1280x720] [--fps 30] [--udp] [--sw]

mod common {
    pub mod barcode;
    pub mod pwconsumer;
}
use common::{barcode, pwconsumer};

use anyhow::{bail, Context, Result};
use camdalf_core::FrameSlot;
use camdalf_video::{HwPolicy, VideoConfig, VideoHandle};
use std::io::Write;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

struct Opts {
    mediamtx: String,
    ffmpeg: String,
    encoder: String,
    seconds: u64,
    w: usize,
    h: usize,
    fps: u32,
    udp: bool,
    sw: bool,
    pw: bool,
    port: u16,
}

fn parse() -> Result<Opts> {
    let mut o = Opts {
        mediamtx: String::new(),
        ffmpeg: "ffmpeg".into(),
        encoder: "libx264".into(),
        seconds: 15,
        w: 1280,
        h: 720,
        fps: 30,
        udp: false,
        sw: false,
        pw: false,
        port: 18554,
    };
    let mut a = std::env::args().skip(1);
    while let Some(k) = a.next() {
        let mut v = || a.next().context("falta valor");
        match k.as_str() {
            "--mediamtx" => o.mediamtx = v()?,
            "--ffmpeg" => o.ffmpeg = v()?,
            "--encoder" => o.encoder = v()?,
            "--seconds" => o.seconds = v()?.parse()?,
            "--fps" => o.fps = v()?.parse()?,
            "--port" => o.port = v()?.parse()?,
            "--size" => {
                let s = v()?;
                let (w, h) = s.split_once('x').context("--size WxH")?;
                o.w = w.parse()?;
                o.h = h.parse()?;
            }
            "--udp" => o.udp = true,
            "--sw" => o.sw = true,
            "--pw" => o.pw = true,
            _ => bail!("opción desconocida {k}"),
        }
    }
    if o.mediamtx.is_empty() {
        bail!("uso: latency_test --mediamtx RUTA [--encoder ..] [--seconds N] [--size WxH] [--fps N] [--udp] [--sw]");
    }
    Ok(o)
}

struct Kill(Child);
impl Drop for Kill {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn pct(v: &mut [f64], p: f64) -> f64 {
    if v.is_empty() {
        return f64::NAN;
    }
    v.sort_by(|a, b| a.total_cmp(b));
    v[((v.len() - 1) as f64 * p).round() as usize]
}

fn main() -> Result<()> {
    tracing_subscriber::fmt().with_env_filter(std::env::var("RUST_LOG").unwrap_or_else(|_| "warn".into())).init();
    let o = parse()?;
    let dir = std::env::temp_dir().join(format!("camdalf-lat-{}", std::process::id()));
    std::fs::create_dir_all(&dir)?;
    let conf = dir.join("mediamtx.yml");
    std::fs::write(
        &conf,
        format!(
            "logLevel: warn\nrtsp: yes\nrtspAddress: :{}\nrtspTransports: [tcp, udp]\nrtpAddress: :{}\nrtcpAddress: :{}\n\
             rtmp: no\nhls: no\nwebrtc: no\nsrt: no\nmoq: no\napi: no\nmetrics: no\npprof: no\nplayback: no\n\
             paths:\n  all_others:\n",
            o.port,
            o.port + 1000,
            o.port + 1001
        ),
    )?;
    let _mtx = Kill(Command::new(&o.mediamtx).arg(&conf).current_dir(&dir).spawn().context("lanzando mediamtx")?);
    std::thread::sleep(Duration::from_millis(500));

    let url = format!("rtsp://127.0.0.1:{}/lat", o.port);
    let size = format!("{}x{}", o.w, o.h);
    let gop = o.fps.to_string();
    let mut enc_args: Vec<String> = vec!["-c:v".into(), o.encoder.clone()];
    match o.encoder.as_str() {
        "libx264" => enc_args.extend(
            ["-preset", "ultrafast", "-tune", "zerolatency", "-bf", "0", "-g", &gop, "-b:v", "6M"].map(String::from),
        ),
        "libx265" => enc_args.extend(
            ["-preset", "ultrafast", "-tune", "zerolatency", "-x265-params", "bframes=0:log-level=error", "-g", &gop, "-b:v", "6M"]
                .map(String::from),
        ),
        "libopenh264" => enc_args.extend(["-g", &gop, "-b:v", "6M"].map(String::from)),
        "h264_vaapi" | "hevc_vaapi" => {
            let mut v: Vec<String> = ["-vaapi_device", "/dev/dri/renderD128"].map(String::from).to_vec();
            v.append(&mut enc_args);
            enc_args = v;
            enc_args.extend(["-vf", "format=nv12,hwupload", "-bf", "0", "-g", &gop, "-b:v", "6M", "-async_depth", "1"].map(String::from));
        }
        _ => {}
    }
    // Las opciones de VAAPI van antes de -i.
    let (pre, post): (Vec<String>, Vec<String>) = if enc_args.first().map(|s| s.as_str()) == Some("-vaapi_device") {
        (enc_args[..2].to_vec(), enc_args[2..].to_vec())
    } else {
        (vec![], enc_args)
    };
    let mut ff = Command::new(&o.ffmpeg);
    ff.args(["-hide_banner", "-loglevel", "error", "-fflags", "nobuffer", "-flags", "low_delay"])
        .args(&pre)
        .args(["-f", "rawvideo", "-pix_fmt", "yuv420p", "-s", &size, "-r", &o.fps.to_string(), "-i", "-"])
        .args(&post)
        .args(["-f", "rtsp", "-rtsp_transport", "tcp", &url])
        .stdin(Stdio::piped());
    let mut ff = Kill(ff.spawn().context("lanzando ffmpeg")?);
    let mut stdin = ff.0.stdin.take().context("sin stdin de ffmpeg")?;

    // Generador: ritmo real, marca tomada justo antes de escribir el fotograma.
    let (w, h, fps) = (o.w, o.h, o.fps);
    let gen = std::thread::spawn(move || {
        let mut frame = vec![128u8; w * h * 3 / 2];
        // Fondo con algo de textura para que el codificador trabaje como con una cámara.
        for (i, p) in frame[..w * h].iter_mut().enumerate() {
            *p = ((i % w) as u32 * 255 / w as u32) as u8 / 2 + 64;
        }
        let period = Duration::from_secs_f64(1.0 / fps as f64);
        let start = Instant::now();
        for n in 0u64.. {
            let target = start + period * n as u32;
            if let Some(d) = target.checked_duration_since(Instant::now()) {
                std::thread::sleep(d);
            }
            // Barra móvil: evita que todo sea estático.
            let x = (n as usize * 8) % w;
            for row in h / 2..h / 2 + 32 {
                frame[row * w..row * w + w].fill(100);
                frame[row * w + x..row * w + (x + 16).min(w)].fill(220);
            }
            barcode::draw(&mut frame, w, barcode::now_us());
            if stdin.write_all(&frame).is_err() {
                break;
            }
        }
    });

    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().worker_threads(2).build()?;
    let slot = FrameSlot::new();
    let mut cfg = VideoConfig::new(url.clone());
    cfg.udp = o.udp;
    cfg.hw = if o.sw { HwPolicy::Never } else { HwPolicy::Auto };
    // Dar tiempo a que ffmpeg publique antes de conectar.
    std::thread::sleep(Duration::from_millis(1500));
    let video = VideoHandle::start(rt.handle(), cfg, slot.clone(), None);
    // --pw: salida PipeWire real + consumidor en este proceso (como OBS).
    let pw_out = o.pw.then(|| {
        camdalf_video::ObsOutput::start(
            slot.clone(),
            camdalf_video::ObsOutputConfig { node_name: "camdalf.latency".into(), ..Default::default() },
        )
    });
    let pw_meas = o.pw.then(|| {
        std::thread::sleep(Duration::from_millis(300));
        pwconsumer::spawn("camdalf.latency".into(), o.w)
    });

    let deadline = Instant::now() + Duration::from_secs(o.seconds);
    let (mut net, mut ours, mut total, mut wake) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    let mut last = None;
    let mut bad = 0u32;
    let mut first_at = None;
    let t0 = Instant::now();
    while Instant::now() < deadline {
        let Some(f) = slot.wait_newer(last, Duration::from_millis(500)) else {
            continue;
        };
        let now_i = Instant::now();
        let now_us = barcode::now_us() as f64;
        last = Some(f.seq);
        first_at.get_or_insert(t0.elapsed());
        let Some(sent) = barcode::read(&f.y, f.y_stride, f.width as usize) else {
            bad += 1;
            continue;
        };
        let to_us = |t: Instant| now_us - now_i.duration_since(t).as_secs_f64() * 1e6;
        let recv = to_us(f.t_recv);
        let dec = to_us(f.t_decoded);
        net.push((recv - sent as f64) / 1e3);
        ours.push((dec - recv) / 1e3);
        total.push((dec - sent as f64) / 1e3);
        wake.push(now_i.duration_since(f.t_decoded).as_secs_f64() * 1e3);
    }
    let st = video.stats();
    let mut pw_lat = Vec::new();
    if let Some(m) = &pw_meas {
        m.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        pw_lat = m.samples.lock().clone();
    }
    let pw_status = pw_out.as_ref().map(|p| p.status());
    drop(pw_out);
    video.stop();
    drop(ff);
    let _ = gen.join();
    let _ = std::fs::remove_dir_all(&dir);

    let n = total.len();
    println!(
        "codificador {} {}x{}@{} transporte {} decodificador {} ({}), {} fotogramas medidos, {} ilegibles, primera imagen a {:.0} ms",
        o.encoder,
        o.w,
        o.h,
        o.fps,
        st.transport,
        st.decoder.map(|d| d.label()).unwrap_or("?"),
        st.decoder_name,
        n,
        bad,
        first_at.map(|d| d.as_secs_f64() * 1e3).unwrap_or(f64::NAN)
    );
    for (name, v) in [
        ("captura->llegada (codificador+servidor+red)", &mut net),
        ("llegada->NV12 (camdalf-video)", &mut ours),
        ("captura->NV12 (total)", &mut total),
        ("NV12 publicado->consumidor despierta", &mut wake),
        ("captura->búfer PipeWire en el consumidor (--pw)", &mut pw_lat),
    ] {
        if v.is_empty() {
            continue;
        }
        let avg = v.iter().sum::<f64>() / v.len().max(1) as f64;
        println!(
            "  {name:46} media {avg:7.2} ms  p50 {:7.2}  p95 {:7.2}  máx {:7.2}",
            pct(v, 0.5),
            pct(v, 0.95),
            pct(v, 1.0)
        );
    }
    println!(
        "  stats: fps {:.1}, {:.0} kbit/s, perdidos {}, descartados {}, GOP {:?} f / {:?} s, retención decodificador {}, reorder SPS {:?}",
        st.fps,
        st.bitrate_kbps,
        st.frames_lost,
        st.frames_dropped,
        st.keyframe_interval_frames,
        st.keyframe_interval_secs,
        st.decoder_reorder_delay,
        st.declared_reorder
    );
    if let Some(p) = pw_status {
        println!("  PipeWire: {} enviados, {} saltados, {:?}", p.frames_sent, p.frames_skipped, p.format);
    }
    for w in st.warnings() {
        println!("  aviso: {w}");
    }
    if n == 0 {
        bail!("no se midió ningún fotograma (estado: {})", st.state_text);
    }
    let _ = SystemTime::now().duration_since(UNIX_EPOCH);
    Ok(())
}
