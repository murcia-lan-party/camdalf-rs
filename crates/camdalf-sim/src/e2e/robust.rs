//! Cortes: el stream muere y vuelve; el servicio de red de la cámara cae con
//! la cámara en movimiento y vuelve. Vídeo y PTZ deben recuperarse solos y no
//! debe quedar ningún movimiento en marcha.

use super::harness::{mock_config, wait_connected, Harness};
use super::ms;
use anyhow::Result;
use camdalf_core::{PtzBackendKind, Velocity};
use camdalf_ptz::mock::MockFocus;
use serde::Serialize;
use std::time::{Duration, Instant};
use tokio::runtime::Runtime;

#[derive(Debug, Clone, Serialize)]
pub struct StreamCut {
    pub downtime_ms: u64,
    /// Fin del corte → primer fotograma nuevo en el FrameSlot.
    pub video_back_after_ms: Option<f64>,
    pub reconnects_reported: u32,
    pub ok: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct MockCut {
    pub label: String,
    pub backend: String,
    pub honour_timeout: bool,
    pub moving_when_cut: bool,
    pub outage_ms: u64,
    /// La cámara seguía moviéndose cuando volvió el servicio.
    pub moving_at_restore: bool,
    /// Servicio de vuelta → PtzHandle conectado.
    pub ptz_back_after_ms: Option<f64>,
    /// Servicio de vuelta → cámara parada (None = nunca en la ventana de prueba).
    pub stopped_after_restore_ms: Option<f64>,
    pub moving_at_end: bool,
    /// Intentos de paneo corto (400 ms) tras volver el servicio hasta que la cámara se mueve (None = ninguno funcionó de 3).
    pub pulse_attempts_needed: Option<u32>,
    /// La cámara quedó parada tras el paneo de prueba.
    pub stopped_after_pulse: bool,
    pub video_kept_flowing: bool,
    pub ok: bool,
}

pub fn stream_cut(h: &Harness, downtime: Duration) -> StreamCut {
    let before = h.video.stats().reconnects;
    h.cam.kill_stream(downtime);
    let t_back = Instant::now() + downtime;
    std::thread::sleep(downtime);
    let mut back = None;
    while Instant::now() < t_back + Duration::from_secs(30) {
        if h.watch.since(t_back).iter().any(|f| f.t_recv > t_back) {
            back = Some(ms(t_back.elapsed()));
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let reconnects_reported = h.video.stats().reconnects.saturating_sub(before);
    StreamCut { downtime_ms: downtime.as_millis() as u64, video_back_after_ms: back, reconnects_reported, ok: back.is_some() }
}

pub fn mock_cut(rt: &Runtime, h: &Harness, backend: PtzBackendKind, honour_timeout: bool, moving: bool, outage: Duration) -> Result<MockCut> {
    let mut cfg = mock_config(5, MockFocus { travel_s: h.opts.travel_ms as f64 / 1000.0, ..MockFocus::default() });
    cfg.honour_timeout = honour_timeout;
    h.set_mock(rt, cfg)?;
    h.cam.with_sim(|s| {
        s.pan = 0.0;
        s.tilt = 0.0;
        s.vel = (0.0, 0.0, 0.0);
    });
    let ptz = h.connect_ptz(rt, backend)?;
    let active = ptz.state().active_backend.map(|b| b.label().to_string()).unwrap_or_default();
    let v = Velocity::new(0.3, 0.0, 0.0);
    if moving {
        let until = Instant::now() + Duration::from_millis(400);
        while Instant::now() < until {
            ptz.set_velocity(v);
            std::thread::sleep(Duration::from_millis(16));
        }
    }
    let t_cut = Instant::now();
    h.cam.kill_mock();
    if moving {
        // El operador sigue con el mando unos instantes y lo suelta con la red caída.
        let until = Instant::now() + Duration::from_millis(300);
        while Instant::now() < until {
            ptz.set_velocity(v);
            std::thread::sleep(Duration::from_millis(16));
        }
        ptz.stop();
    }
    let rest = outage.saturating_sub(t_cut.elapsed());
    std::thread::sleep(rest);
    let frames_during = h.watch.since(t_cut + Duration::from_millis(200)).len();
    rt.block_on(h.cam.restart_mock(None))?;
    let t_back = Instant::now();
    let moving_at_restore = h.cam.with_sim(|s| s.moving()).unwrap_or(false);
    let ptz_back = wait_connected(&ptz, Duration::from_secs(45)).ok().map(|_| ms(t_back.elapsed()));
    let mut stopped_after = None;
    let end = Instant::now() + Duration::from_secs(4);
    while Instant::now() < end {
        if !h.cam.with_sim(|s| s.moving()).unwrap_or(true) {
            stopped_after = Some(ms(t_back.elapsed()));
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    std::thread::sleep(Duration::from_millis(1500));
    let moving_at_end = h.cam.with_sim(|s| s.moving()).unwrap_or(true);
    if moving_at_end {
        // Limpieza para las pruebas siguientes.
        h.cam.with_sim(|s| s.vel = (0.0, 0.0, 0.0));
    }
    // ¿Responde de verdad? (si la conexión estaba ociosa, puede que el handle ni se enterase del corte.)
    let mut pulse_attempts_needed = None;
    for attempt in 1..=3u32 {
        let p0 = h.cam.with_sim(|s| s.pan).unwrap_or(0.0);
        let until = Instant::now() + Duration::from_millis(400);
        while Instant::now() < until {
            ptz.set_velocity(Velocity::new(-0.3, 0.0, 0.0));
            std::thread::sleep(Duration::from_millis(16));
        }
        ptz.stop();
        std::thread::sleep(Duration::from_millis(300));
        let p1 = h.cam.with_sim(|s| s.pan).unwrap_or(0.0);
        if (p1 - p0).abs() > 0.005 {
            pulse_attempts_needed = Some(attempt);
            break;
        }
        std::thread::sleep(Duration::from_millis(1500));
    }
    std::thread::sleep(Duration::from_millis(500));
    let stopped_after_pulse = !h.cam.with_sim(|s| s.moving()).unwrap_or(true);
    h.cam.with_sim(|s| s.vel = (0.0, 0.0, 0.0));
    drop(ptz);
    let label = format!(
        "{} {backend:?} · {}",
        if moving { "corte en movimiento" } else { "corte en reposo" },
        if honour_timeout { "cámara con hombre muerto" } else { "cámara sin hombre muerto (XM)" }
    );
    Ok(MockCut {
        label,
        backend: active,
        honour_timeout,
        moving_when_cut: moving,
        outage_ms: outage.as_millis() as u64,
        moving_at_restore,
        ptz_back_after_ms: ptz_back,
        stopped_after_restore_ms: stopped_after,
        moving_at_end,
        pulse_attempts_needed,
        stopped_after_pulse,
        video_kept_flowing: frames_during > 10,
        ok: ptz_back.is_some() && !moving_at_end && pulse_attempts_needed.is_some() && stopped_after_pulse,
    })
}

pub fn print(s: &[StreamCut], m: &[MockCut]) {
    println!("\n== Robustez");
    for c in s {
        println!(
            "  stream cortado {} ms → vídeo de vuelta {} tras volver el servidor (reconexiones {}) {}",
            c.downtime_ms,
            c.video_back_after_ms.map(|v| format!("{v:.0} ms")).unwrap_or_else(|| "NUNCA".into()),
            c.reconnects_reported,
            if c.ok { "ok" } else { "FALLO" }
        );
    }
    for c in m {
        println!(
            "  {} [{}]: corte {} ms, movía al volver: {}, PTZ reconectada {}, parada {}, en marcha al final: {}, paneo de prueba {}, vídeo durante el corte: {} {}",
            c.label,
            c.backend,
            c.outage_ms,
            if c.moving_at_restore { "sí" } else { "no" },
            c.ptz_back_after_ms.map(|v| format!("en {v:.0} ms")).unwrap_or_else(|| "NUNCA".into()),
            c.stopped_after_restore_ms.map(|v| format!("a {v:.0} ms")).unwrap_or_else(|| "NO".into()),
            if c.moving_at_end { "SÍ" } else { "no" },
            match (c.pulse_attempts_needed, c.stopped_after_pulse) {
                (Some(n), true) => format!("ok al {n}º intento"),
                (Some(n), false) => format!("se movió al {n}º intento pero NO PARÓ"),
                (None, _) => "SIN RESPUESTA".into(),
            },
            if c.video_kept_flowing { "sí" } else { "no" },
            if c.ok { "ok" } else { "FALLO" }
        );
    }
}
