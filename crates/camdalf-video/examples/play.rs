//! Reproductor sin interfaz para pruebas de campo: conecta, imprime
//! estadísticas cada segundo y, opcionalmente, publica en PipeWire para OBS.
//!
//!   play URL [--user U --pass P] [--udp] [--sw] [--seconds N] [--snapshot f.png|f.jpg] [--obs] [--bgrx]

use anyhow::{bail, Context, Result};
use camdalf_core::FrameSlot;
use camdalf_video::{cached_caps, save_snapshot, HwPolicy, ObsOutput, ObsOutputConfig, PwFormat, VideoConfig, VideoHandle};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(std::env::var("RUST_LOG").unwrap_or_else(|_| "info".into()))
        .init();
    let mut args = std::env::args().skip(1);
    let url = args.next().context("uso: play URL [--user U --pass P] [--udp] [--sw] [--seconds N] [--snapshot f] [--obs] [--bgrx]")?;
    let mut cfg = VideoConfig::new(url);
    let (mut seconds, mut snapshot, mut obs, mut bgrx) = (0u64, None, false, false);
    while let Some(k) = args.next() {
        match k.as_str() {
            "--user" => cfg.username = args.next().context("--user")?,
            "--pass" => cfg.password = args.next().context("--pass")?,
            "--udp" => cfg.udp = true,
            "--sw" => cfg.hw = HwPolicy::Never,
            "--no-sps-patch" => cfg.strip_reorder = false,
            "--seconds" => seconds = args.next().context("--seconds")?.parse()?,
            "--snapshot" => snapshot = Some(args.next().context("--snapshot")?),
            "--obs" => obs = true,
            "--bgrx" => bgrx = true,
            _ => bail!("opción desconocida {k}"),
        }
    }
    let caps = cached_caps();
    println!("decodificadores: {}", caps.summary());

    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().worker_threads(2).build()?;
    let slot = FrameSlot::new();
    let repaints = Arc::new(AtomicU64::new(0));
    let r2 = repaints.clone();
    let video = VideoHandle::start(rt.handle(), cfg, slot.clone(), Some(Arc::new(move || {
        r2.fetch_add(1, Ordering::Relaxed);
    })));
    let out = obs.then(|| {
        ObsOutput::start(
            slot.clone(),
            ObsOutputConfig {
                format: if bgrx { PwFormat::Bgrx } else { PwFormat::Yuy2 },
                ..Default::default()
            },
        )
    });

    let start = Instant::now();
    let mut snap_done = false;
    loop {
        std::thread::sleep(Duration::from_secs(1));
        let s = video.stats();
        println!(
            "[{:4.0}s] {} | {} {}x{} {:.1} fps {:.0} kbit/s | {} ({}) | {} | recibidos {} decodificados {} descartados {} perdidos {} | GOP {} | avisos al repintar {}",
            start.elapsed().as_secs_f32(),
            s.state_text,
            s.codec.map(|c| c.name()).unwrap_or("-"),
            s.width,
            s.height,
            s.fps,
            s.bitrate_kbps,
            s.decoder.map(|d| d.label()).unwrap_or("-"),
            s.decoder_name,
            s.latency_line(),
            s.frames_received,
            s.frames_decoded,
            s.frames_dropped,
            s.frames_lost,
            match (s.keyframe_interval_frames, s.keyframe_interval_secs) {
                (Some(f), Some(t)) => format!("{f} f / {t:.2} s"),
                _ => "?".into(),
            },
            repaints.load(Ordering::Relaxed),
        );
        for w in s.warnings() {
            println!("        aviso: {w}");
        }
        if let Some(o) = &out {
            let st = o.status();
            println!(
                "        OBS/PipeWire: {} | nodo {:?} | consumidor {} | {:?} {}x{} | enviados {} saltados {}",
                st.state_text, st.node_id, st.consumer_connected, st.format, st.width, st.height, st.frames_sent, st.frames_skipped
            );
        }
        if let (Some(path), false) = (&snapshot, snap_done) {
            if slot.latest().is_some() {
                match save_snapshot(&slot, std::path::Path::new(path)) {
                    Ok(()) => println!("        captura guardada en {path}"),
                    Err(e) => println!("        captura fallida: {e:#}"),
                }
                snap_done = true;
            }
        }
        if seconds > 0 && start.elapsed() >= Duration::from_secs(seconds) {
            break;
        }
    }
    if let Some(o) = out {
        o.stop();
    }
    video.stop();
    std::thread::sleep(Duration::from_millis(300));
    Ok(())
}
