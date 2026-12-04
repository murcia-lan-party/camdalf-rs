//! Pruebas extremo a extremo con vídeo real contra la cámara simulada.
//!
//!   camdalf-e2e [--mediamtx RUTA] [--encoder libopenh264] [--size 1280x720] [--fps 30]
//!               [--lag-n 20] [--latencies 0,150] [--backends auto,onvif] [--camera-delay-ms 0]
//!               [--af full|quick|none] [--travel-ms 10000] [--no-lag] [--no-robust] [--sw]
//!               [--json RUTA]
//!
//! Imprime tablas y, al final, un resumen JSON entre las líneas
//! "--- JSON ---" y "--- FIN JSON ---". Sale con 1 si falla alguna
//! comprobación dura (parada no entregada, motor en marcha, sin reconexión).

use anyhow::{bail, Context, Result};
use camdalf_core::{FocusMode, PtzBackendKind};
use camdalf_sim::e2e::{af, lag, robust, E2eOptions, Harness};
use camdalf_video::HwPolicy;
use serde::Serialize;
use std::path::PathBuf;
use std::time::Duration;

#[derive(Clone, Copy, PartialEq)]
enum AfLevel {
    Full,
    Quick,
    None,
}

struct Args {
    e: E2eOptions,
    lag_n: usize,
    latencies: Vec<u64>,
    backends: Vec<PtzBackendKind>,
    af: AfLevel,
    lag: bool,
    robust: bool,
    json: Option<PathBuf>,
}

fn parse() -> Result<Args> {
    let mut a = Args {
        e: E2eOptions::default(),
        lag_n: 20,
        latencies: vec![0, 150],
        backends: vec![PtzBackendKind::Auto, PtzBackendKind::Onvif],
        af: AfLevel::Full,
        lag: true,
        robust: true,
        json: None,
    };
    let mut it = std::env::args().skip(1);
    while let Some(k) = it.next() {
        let mut v = || it.next().with_context(|| format!("falta el valor de {k}"));
        match k.as_str() {
            "--mediamtx" => a.e.mediamtx = v()?.into(),
            "--ffmpeg" => a.e.ffmpeg = v()?,
            "--encoder" => a.e.encoder = v()?,
            "--size" => {
                let s = v()?;
                let (w, h) = s.split_once('x').context("--size ANCHOxALTO")?;
                a.e.width = w.parse()?;
                a.e.height = h.parse()?;
            }
            "--fps" => a.e.fps = v()?.parse()?,
            "--rtsp-port" => a.e.rtsp_port = v()?.parse()?,
            "--camera-delay-ms" => a.e.camera_delay_ms = v()?.parse()?,
            "--travel-ms" => a.e.travel_ms = v()?.parse()?,
            "--sw" => a.e.hw = HwPolicy::Never,
            "--lag-n" => a.lag_n = v()?.parse()?,
            "--latencies" => a.latencies = v()?.split(',').map(|x| x.trim().parse()).collect::<Result<_, _>>()?,
            "--backends" => {
                a.backends = v()?
                    .split(',')
                    .map(|b| match b.trim() {
                        "auto" => Ok(PtzBackendKind::Auto),
                        "onvif" => Ok(PtzBackendKind::Onvif),
                        "dvrip" => Ok(PtzBackendKind::Dvrip),
                        "form" => Ok(PtzBackendKind::FormCgi),
                        o => Err(anyhow::anyhow!("canal desconocido: {o}")),
                    })
                    .collect::<Result<_>>()?
            }
            "--af" => {
                a.af = match v()?.as_str() {
                    "full" => AfLevel::Full,
                    "quick" => AfLevel::Quick,
                    "none" => AfLevel::None,
                    o => bail!("--af full|quick|none (no {o})"),
                }
            }
            "--no-lag" => a.lag = false,
            "--no-robust" => a.robust = false,
            "--json" => a.json = Some(v()?.into()),
            "-h" | "--help" => {
                println!("{}", include_str!("camdalf-e2e.rs").lines().take_while(|l| l.starts_with("//!")).map(|l| l.trim_start_matches("//!")).collect::<Vec<_>>().join("\n"));
                std::process::exit(0);
            }
            o => bail!("opción desconocida: {o}"),
        }
    }
    Ok(a)
}

#[derive(Serialize)]
struct Summary {
    focus_crate_state: String,
    options: serde_json::Value,
    lag: Vec<lag::LagReport>,
    af: Vec<af::AfCase>,
    after_move: Vec<af::AfterMoveCase>,
    preempt: Vec<af::PreemptCase>,
    stream_cuts: Vec<robust::StreamCut>,
    mock_cuts: Vec<robust::MockCut>,
    stream: camdalf_sim::StreamStats,
    video: serde_json::Value,
    errors: Vec<String>,
    hard_failures: Vec<String>,
}

/// Huella del código de camdalf-focus medido (FNV-1a de las fuentes + fecha más reciente).
fn focus_state() -> String {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../camdalf-focus/src");
    let mut files = Vec::new();
    let mut stack = vec![dir];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.extension().is_some_and(|x| x == "rs") {
                files.push(p);
            }
        }
    }
    files.sort();
    let mut h: u64 = 0xcbf29ce484222325;
    let mut newest = std::time::UNIX_EPOCH;
    for f in &files {
        if let Ok(b) = std::fs::read(f) {
            for x in b {
                h = (h ^ x as u64).wrapping_mul(0x100000001b3);
            }
        }
        if let Ok(m) = std::fs::metadata(f).and_then(|m| m.modified()) {
            newest = newest.max(m);
        }
    }
    let secs = newest.duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    format!("{} ficheros, fnv {h:016x}, último cambio unix {secs}", files.len())
}

fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        .with_writer(std::io::stderr)
        .init();
    match run() {
        Ok(true) => {}
        Ok(false) => std::process::exit(1),
        Err(e) => {
            eprintln!("camdalf-e2e: {e:#}");
            std::process::exit(2);
        }
    }
}

fn run() -> Result<bool> {
    let a = parse()?;
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().worker_threads(4).build()?;
    let h = Harness::start(&rt, a.e.clone())?;
    let vs = h.video.stats();
    println!(
        "camdalf-e2e: {}x{}@{} {} · decodificador {} ({}) · {} · foco: {}",
        a.e.width,
        a.e.height,
        a.e.fps,
        a.e.encoder,
        vs.decoder.map(|d| d.label()).unwrap_or("?"),
        vs.decoder_name,
        h.cam.rtsp_url(),
        focus_state()
    );
    let mut s = Summary {
        focus_crate_state: focus_state(),
        options: serde_json::json!({
            "size": format!("{}x{}", a.e.width, a.e.height), "fps": a.e.fps, "encoder": a.e.encoder,
            "camera_delay_ms": a.e.camera_delay_ms, "travel_ms": a.e.travel_ms, "lag_n": a.lag_n,
            "latencies": a.latencies, "backends": a.backends.iter().map(|b| format!("{b:?}")).collect::<Vec<_>>(),
        }),
        lag: vec![],
        af: vec![],
        after_move: vec![],
        preempt: vec![],
        stream_cuts: vec![],
        mock_cuts: vec![],
        stream: Default::default(),
        video: serde_json::Value::Null,
        errors: vec![],
        hard_failures: vec![],
    };

    if a.lag {
        for &lat in &a.latencies {
            for &b in &a.backends {
                match lag::run(&rt, &h, b, lat, a.lag_n) {
                    Ok(r) => {
                        lag::print(&r);
                        s.hard_failures.extend(r.failures.iter().map(|f| format!("retardo {b:?} {lat} ms: {f}")));
                        s.lag.push(r);
                    }
                    Err(e) => s.errors.push(format!("retardo {b:?} {lat} ms: {e:#}")),
                }
            }
        }
    }

    if a.af != AfLevel::None {
        let full = a.af == AfLevel::Full;
        let readbacks = [true, false];
        let backlashes: &[u64] = if full { &[0, 300, 600] } else { &[0, 600] };
        let offsets: &[f64] = if full { &[-0.06, -0.25, 0.06, 0.40] } else { &[-0.25, 0.06] };
        let modes: &[FocusMode] = if full { &[FocusMode::SoftwareRoi, FocusMode::OnePush] } else { &[FocusMode::SoftwareRoi] };
        for &rb in &readbacks {
            for &bl in backlashes {
                let env = match af::connect(&rt, &h, rb, bl, false) {
                    Ok(e) => e,
                    Err(e) => {
                        s.errors.push(format!("AF rb={rb} holgura={bl}: {e:#}"));
                        continue;
                    }
                };
                for &m in modes {
                    for &o in offsets {
                        match af::run_case(&h, &env, m, o, rb, bl, false) {
                            Ok(c) => {
                                eprintln!("  AF {:?} rb={} holgura={} inicio {:+.2}: error {:.4} en {:.0} ms ({})", m, rb, bl, o, c.error, c.duration_ms, c.state);
                                s.af.push(c)
                            }
                            Err(e) => s.errors.push(format!("AF {m:?} rb={rb} holgura={bl} {o:+}: {e:#}")),
                        }
                    }
                }
            }
        }
        if full {
            // Un toque con AF propio de la cámara (camino nativo, no el de software).
            if let Ok(env) = af::connect(&rt, &h, true, 300, true) {
                for o in [-0.25, 0.40] {
                    match af::run_case(&h, &env, FocusMode::OnePush, o, true, 300, true) {
                        Ok(c) => s.af.push(c),
                        Err(e) => s.errors.push(format!("AF OnePush cámara {o:+}: {e:#}")),
                    }
                }
            }
        }
        af::print_cases(&s.af);
        for c in &s.af {
            if !c.motor_stopped {
                s.hard_failures.push(format!("AF {} rb={} holgura={} {:+}: motor de foco en marcha al terminar", c.mode, c.readback, c.backlash_ms, c.start_offset));
            }
        }
        for rb in [true, false] {
            match af::run_after_move(&rt, &h, rb) {
                Ok(c) => {
                    println!(
                        "  AfterMove rb={}: error tras zoom {:.3} → arranca a {} · bloqueado a {} · error final {:.4} · {} ({}) · motor {}",
                        if rb { "sí" } else { "no" },
                        c.error_after_zoom,
                        c.started_after_ms.map(|v| format!("{v:.0} ms")).unwrap_or_else(|| "NUNCA".into()),
                        c.locked_after_ms.map(|v| format!("{v:.0} ms")).unwrap_or_else(|| "-".into()),
                        c.final_error,
                        c.state,
                        c.message,
                        if c.motor_stopped { "parado" } else { "EN MARCHA" }
                    );
                    if !c.motor_stopped {
                        s.hard_failures.push(format!("AfterMove rb={rb}: motor de foco en marcha"));
                    }
                    s.after_move.push(c);
                }
                Err(e) => s.errors.push(format!("AfterMove rb={rb}: {e:#}")),
            }
            match af::run_preempt(&rt, &h, rb) {
                Ok(c) => {
                    println!(
                        "  Toma manual durante la pasada rb={}: pasada en curso {}, manual manda {} ({:.0} % del tiempo pulsado, orden al soltar {:+.2}), soltar→parado {}, sigue parado {} ({})",
                        if rb { "sí" } else { "no" },
                        c.was_running,
                        c.manual_took_over,
                        c.hold_near_fraction * 100.0,
                        c.drive_at_release,
                        c.release_to_stop_ms.map(|v| format!("{v:.0} ms")).unwrap_or_else(|| "NUNCA".into()),
                        c.stays_stopped,
                        c.state_after
                    );
                    if c.release_to_stop_ms.is_none() || !c.stays_stopped {
                        s.hard_failures.push(format!("toma manual rb={rb}: el motor no se paró al soltar o la pasada se reanudó"));
                    }
                    s.preempt.push(c);
                }
                Err(e) => s.errors.push(format!("toma manual rb={rb}: {e:#}")),
            }
        }
    }

    if a.robust {
        let c = robust::stream_cut(&h, Duration::from_secs(2));
        if !c.ok {
            s.hard_failures.push("el vídeo no se reconectó tras cortar el stream".into());
        }
        s.stream_cuts.push(c);
        for (b, honour, moving) in [
            (PtzBackendKind::Auto, true, true),
            (PtzBackendKind::Onvif, true, true),
            (PtzBackendKind::Onvif, false, true),
            (PtzBackendKind::Auto, true, false),
        ] {
            match robust::mock_cut(&rt, &h, b, honour, moving, Duration::from_secs(3)) {
                Ok(c) => {
                    if !c.ok {
                        s.hard_failures.push(format!(
                            "{}: reconectada {:?}, en marcha al final {}, paneo de prueba {:?}, parada tras el paneo {}",
                            c.label, c.ptz_back_after_ms, c.moving_at_end, c.pulse_attempts_needed, c.stopped_after_pulse
                        ));
                    }
                    s.mock_cuts.push(c);
                }
                Err(e) => s.errors.push(format!("corte del simulador {b:?}: {e:#}")),
            }
        }
        robust::print(&s.stream_cuts, &s.mock_cuts);
    }

    s.stream = h.cam.stream_stats();
    let vs = h.video.stats();
    s.video = serde_json::json!({
        "decoder": vs.decoder.map(|d| d.label()), "decoder_name": vs.decoder_name, "fps": vs.fps,
        "recv_to_decoded_avg_ms": vs.recv_to_decoded_avg_ms, "decode_avg_ms": vs.decode_avg_ms,
        "frames_dropped": vs.frames_dropped, "frames_lost": vs.frames_lost, "reconnects": vs.reconnects,
        "warnings": vs.warnings(),
    });
    println!(
        "\nrender: {} fotogramas, {} tarde, render {:.1} ms, escritura {:.1} ms, ffmpeg arrancado {} veces",
        s.stream.frames, s.stream.late_frames, s.stream.render_ms_avg, s.stream.write_ms_avg, s.stream.ffmpeg_starts
    );
    for e in &s.errors {
        println!("ERROR: {e}");
    }
    for f in &s.hard_failures {
        println!("FALLO DURO: {f}");
    }
    let json = serde_json::to_string_pretty(&s)?;
    println!("--- JSON ---\n{json}\n--- FIN JSON ---");
    if let Some(p) = &a.json {
        std::fs::write(p, &json).with_context(|| format!("escribiendo {}", p.display()))?;
    }
    Ok(s.hard_failures.is_empty() && s.errors.is_empty())
}
