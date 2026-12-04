//! Retardo de entrada: orden del operador → la imagen decodificada empieza a
//! moverse (y parada → imagen quieta), con desglose por tramos.

use super::harness::{mock_config, Harness, Threshold};
use super::{dt, Dist};
use crate::stream::RenderRecord;
use anyhow::Result;
use camdalf_core::{PtzBackendKind, Velocity};
use camdalf_ptz::mock::MockFocus;
use camdalf_ptz::PtzHandle;
use serde::Serialize;
use std::time::{Duration, Instant};
use tokio::runtime::Runtime;

#[derive(Debug, Clone, Default, Serialize)]
pub struct Edge {
    /// Orden → primer fotograma "en movimiento"/"quieto" visto por el consumidor, según
    /// la energía de diferencia entre fotogramas (lo que vería un observador).
    pub total_ms: Option<f64>,
    /// Lo mismo según la verdad del código de tiempo: primer fotograma decodificado cuyo
    /// render ya tenía la cámara en marcha (arranque) o en su posición final (parada).
    /// No le afectan el ruido ni los fotogramas clave del codificador.
    pub truth_ms: Option<f64>,
    /// Orden → efecto aplicado en la cámara (registro del simulador): nuestro actor PTZ + transporte.
    pub cmd_ms: Option<f64>,
    /// Efecto en la cámara → primer fotograma renderizado que lo refleja (≤ 1 periodo + retardo de cámara).
    pub render_wait_ms: Option<f64>,
    /// Render del fotograma detectado → llegada del último paquete (render + codificador + mediamtx + RTSP).
    pub pipe_ms: Option<f64>,
    /// Llegada → NV12 en RAM (camdalf-video).
    pub ours_ms: Option<f64>,
    /// NV12 publicado → consumidor despierta.
    pub wake_ms: Option<f64>,
    /// El fotograma detectado es el primero renderizado con el cambio.
    pub first_frame: Option<bool>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct LagSample {
    pub start: Edge,
    pub stop: Edge,
    pub rtt_ms: f32,
    pub stop_rtt_ms: f32,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct LagReport {
    pub backend: String,
    pub active_backend: String,
    pub mock_latency_ms: u64,
    pub camera_delay_ms: u64,
    pub threshold: Threshold,
    pub samples: Vec<LagSample>,
    pub start_total: Option<Dist>,
    pub start_truth: Option<Dist>,
    pub start_cmd: Option<Dist>,
    pub start_render_wait: Option<Dist>,
    pub start_pipe: Option<Dist>,
    pub start_ours: Option<Dist>,
    pub start_wake: Option<Dist>,
    pub stop_total: Option<Dist>,
    pub stop_truth: Option<Dist>,
    pub stop_cmd: Option<Dist>,
    pub stop_render_wait: Option<Dist>,
    pub stop_pipe: Option<Dist>,
    pub stop_ours: Option<Dist>,
    pub stop_wake: Option<Dist>,
    /// Fallos duros (parada no entregada, motor en marcha al terminar).
    pub failures: Vec<String>,
    /// Iteraciones en que no se detectó movimiento o quietud (métrica blanda).
    pub undetected: usize,
}

const MOTION_OPS: [&str; 4] = ["ContinuousMove", "Stop", "OPPTZControl", "setPTZCfg"];

/// Primer fotograma renderizado después del efecto que lo refleja: con
/// movimiento (arranque) o ya en la posición final (parada).
fn first_change(log: &[RenderRecord], after: Instant, moving: bool) -> Option<RenderRecord> {
    if moving {
        log.windows(2).find(|w| w[1].at >= after && w[1].lens.pan != w[0].lens.pan).map(|w| w[1])
    } else {
        log.iter().find(|r| r.at >= after).copied()
    }
}

fn edge(h: &Harness, t0: Instant, moving: bool, thr: f32, timeout: Duration) -> Edge {
    let mut e = Edge::default();
    let end = t0 + timeout;
    let det = loop {
        let frames = h.watch.since(t0);
        let hit = if moving {
            // Dos fotogramas seguidos por encima: un fotograma clave aislado no cuenta.
            frames.windows(2).find(|w| w[0].diff > thr && w[1].diff > thr).map(|w| w[0])
        } else {
            // Quieta = este y los dos siguientes por debajo del umbral. La parada
            // se ve en el fotograma anterior (el primero con la posición final);
            // la quietud sólo se puede comprobar con el siguiente.
            frames
                .windows(3)
                .position(|w| w[0].t_decoded > t0 && w.iter().all(|f| f.diff < thr))
                .map(|i| if i > 0 && frames[i - 1].t_decoded > t0 { frames[i - 1] } else { frames[i] })
        };
        if hit.is_some() || Instant::now() > end {
            break hit;
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    let mock = h.cam.mock_log();
    let t_cmd = mock.iter().find(|(t, en)| *t >= t0 && MOTION_OPS.contains(&en.op.as_str())).map(|(t, _)| *t);
    let renders = h.cam.render_log(t0 - Duration::from_millis(200));
    let after = if moving { t0 } else { t_cmd.unwrap_or(t0) + Duration::from_millis(h.opts.camera_delay_ms) };
    let first = first_change(&renders, after, moving);
    e.cmd_ms = t_cmd.map(|t| dt(t0, t));
    if let (Some(c), Some(r)) = (t_cmd, first) {
        e.render_wait_ms = Some(dt(c, r.at));
    }
    let pre_pan = renders.iter().rev().find(|r| r.at < t0).map(|r| r.lens.pan);
    let final_pan = h.cam.render_log(t0).last().map(|r| r.lens.pan);
    let target = if moving { pre_pan } else { final_pan };
    if let Some(p) = target {
        e.truth_ms = h
            .watch
            .since(t0)
            .iter()
            .filter(|f| f.t_decoded > t0)
            .find(|f| {
                f.ts_us.and_then(|ts| h.cam.find_render(ts)).is_some_and(|r| (r.lens.pan != p) == moving && r.at >= t0)
            })
            .map(|f| dt(t0, f.t_seen));
    }
    if let Some(f) = det {
        e.total_ms = Some(dt(t0, f.t_seen));
        e.ours_ms = Some(dt(f.t_recv, f.t_decoded));
        e.wake_ms = Some(dt(f.t_decoded, f.t_seen));
        if let Some(r) = f.ts_us.and_then(|ts| h.cam.find_render(ts)) {
            e.pipe_ms = Some(dt(r.at, f.t_recv));
            e.first_frame = first.map(|fr| fr.frame == r.frame);
        }
    }
    e
}

fn hold(ptz: &PtzHandle, v: Velocity, until: Instant) {
    while Instant::now() < until {
        ptz.set_velocity(v);
        std::thread::sleep(Duration::from_millis(16));
    }
}

pub fn run(rt: &Runtime, h: &Harness, backend: PtzBackendKind, latency_ms: u64, n: usize) -> Result<LagReport> {
    let travel = h.opts.travel_ms as f64 / 1000.0;
    h.set_mock(rt, mock_config(latency_ms, MockFocus { travel_s: travel, ..MockFocus::default() }))?;
    // Partir del centro con el foco nítido.
    h.cam.with_sim(|s| {
        s.pan = 0.0;
        s.tilt = 0.0;
        s.zoom = 0.0;
        s.focus_pos = s.sharp_pos();
    });
    let ptz = h.connect_ptz(rt, backend)?;
    let th = h.motion_threshold(&ptz);
    let thr = th.thr;
    let mut rep = LagReport {
        backend: format!("{backend:?}"),
        active_backend: ptz.state().active_backend.map(|b| b.label().to_string()).unwrap_or_default(),
        mock_latency_ms: latency_ms,
        camera_delay_ms: h.opts.camera_delay_ms,
        threshold: th,
        ..Default::default()
    };
    for i in 0..n {
        if !h.watch.wait_still(thr, Duration::from_millis(300), Duration::from_secs(5)) {
            rep.failures.push(format!("iteración {i}: la imagen no se queda quieta antes de empezar"));
        }
        let dir = if i % 2 == 0 { 1.0 } else { -1.0 };
        let v = Velocity::new(dir, 0.0, 0.0);
        h.cam.clear_mock_log();
        let t0 = Instant::now();
        ptz.set_velocity(v);
        // El operador mantiene el mando: refresco a 60 Hz mientras se mide.
        let mover = {
            let p = ptz.clone();
            std::thread::spawn(move || hold(&p, v, t0 + Duration::from_millis(900)))
        };
        let start = edge(h, t0, true, thr, Duration::from_millis(850));
        let _ = mover.join();
        let t1 = Instant::now();
        ptz.stop();
        let stop = edge(h, t1, false, thr, Duration::from_secs(3));
        // Parada entregada: el simulador debe estar quieto.
        let end = t1 + Duration::from_secs(2);
        let mut stopped = false;
        while Instant::now() < end {
            if h.cam.with_sim(|s| !s.moving()).unwrap_or(false) {
                stopped = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        if !stopped {
            rep.failures.push(format!("iteración {i}: la parada no llegó a la cámara en 2 s"));
        }
        if start.total_ms.is_none() || stop.total_ms.is_none() {
            rep.undetected += 1;
        }
        let st = ptz.state();
        rep.samples.push(LagSample { start, stop, rtt_ms: st.rtt.last_ms, stop_rtt_ms: st.rtt.last_stop_ms });
    }
    std::thread::sleep(Duration::from_millis(300));
    if h.cam.with_sim(|s| s.moving()).unwrap_or(false) {
        rep.failures.push("la cámara sigue moviéndose al terminar".into());
    }
    let col = |f: &dyn Fn(&LagSample) -> Option<f64>| Dist::of(rep.samples.iter().filter_map(f));
    rep.start_total = col(&|s| s.start.total_ms);
    rep.start_truth = col(&|s| s.start.truth_ms);
    rep.start_cmd = col(&|s| s.start.cmd_ms);
    rep.start_render_wait = col(&|s| s.start.render_wait_ms);
    rep.start_pipe = col(&|s| s.start.pipe_ms);
    rep.start_ours = col(&|s| s.start.ours_ms);
    rep.start_wake = col(&|s| s.start.wake_ms);
    rep.stop_total = col(&|s| s.stop.total_ms);
    rep.stop_truth = col(&|s| s.stop.truth_ms);
    rep.stop_cmd = col(&|s| s.stop.cmd_ms);
    rep.stop_render_wait = col(&|s| s.stop.render_wait_ms);
    rep.stop_pipe = col(&|s| s.stop.pipe_ms);
    rep.stop_ours = col(&|s| s.stop.ours_ms);
    rep.stop_wake = col(&|s| s.stop.wake_ms);
    drop(ptz);
    Ok(rep)
}

pub fn print(r: &LagReport) {
    println!(
        "\n== Retardo de entrada · {} ({}) · latencia simulador {} ms · retardo cámara {} ms · umbral {:.2} (quieta med {:.2} p95 {:.2} máx {:.2}; en movimiento med {:.1}){}",
        r.backend, r.active_backend, r.mock_latency_ms, r.camera_delay_ms, r.threshold.thr, r.threshold.still_med, r.threshold.still_p95,
        r.threshold.still_max, r.threshold.moving_med, if r.threshold.low_margin { " MARGEN BAJO" } else { "" }
    );
    println!("  {:52} {:>7} {:>7} {:>7} {:>7}", "tramo (ms)", "mín", "mediana", "p90", "máx");
    for (name, d) in [
        ("ARRANQUE total: orden → imagen se mueve (energía)", r.start_total),
        ("ARRANQUE total según código de tiempo", r.start_truth),
        ("  orden → efecto en cámara (actor PTZ + red)", r.start_cmd),
        ("  efecto → fotograma renderizado", r.start_render_wait),
        ("  render → llegada (cod.+mediamtx+RTSP)", r.start_pipe),
        ("  llegada → NV12 (camdalf-video)", r.start_ours),
        ("  NV12 → consumidor", r.start_wake),
        ("PARADA total: stop → imagen quieta (energía)", r.stop_total),
        ("PARADA total según código de tiempo", r.stop_truth),
        ("  stop → efecto en cámara", r.stop_cmd),
        ("  efecto → fotograma renderizado", r.stop_render_wait),
        ("  render → llegada", r.stop_pipe),
        ("  llegada → NV12", r.stop_ours),
        ("  NV12 → consumidor", r.stop_wake),
    ] {
        println!("  {name:52} {}", Dist::row(d));
    }
    let first = r.samples.iter().filter(|s| s.start.first_frame == Some(true)).count();
    println!("  detectado en el primer fotograma con movimiento: {first}/{} · sin detectar: {}", r.samples.len(), r.undetected);
    for f in &r.failures {
        println!("  FALLO: {f}");
    }
}
