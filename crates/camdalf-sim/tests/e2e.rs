//! Pruebas extremo a extremo con vídeo real. Necesitan ffmpeg (libopenh264) y
//! mediamtx (CAMDALF_MEDIAMTX o PATH), así que van con #[ignore]:
//!
//!   toolbox run -c camdalf-dev env CAMDALF_MEDIAMTX=/ruta/mediamtx \
//!       cargo test -p camdalf-sim --release --test e2e -- --ignored --test-threads 1 --nocapture
//!
//! Sin mediamtx, cada prueba avisa por stderr y termina sin comprobar nada.
//!
//! Las métricas blandas (retardo, error de AF) se imprimen; sólo se comprueban
//! las duras: parada entregada, motor parado, reconexión.

use camdalf_core::{FocusMode, PtzBackendKind};
use camdalf_sim::e2e::{af, lag, robust, E2eOptions, Harness};
use std::time::Duration;

fn setup(port: u16) -> Option<(tokio::runtime::Runtime, Harness)> {
    let Some(mtx) = camdalf_sim::default_mediamtx() else {
        eprintln!("sin mediamtx (CAMDALF_MEDIAMTX): se omite");
        return None;
    };
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().worker_threads(4).build().ok()?;
    let opts = E2eOptions { mediamtx: mtx, width: 960, height: 540, rtsp_port: port, travel_ms: 8000, ..E2eOptions::default() };
    let h = Harness::start(&rt, opts).expect("arranque de la cámara simulada");
    Some((rt, h))
}

#[test]
#[ignore]
fn input_lag_smoke() {
    let Some((rt, h)) = setup(18754) else { return };
    let r = lag::run(&rt, &h, PtzBackendKind::Auto, 0, 6).expect("prueba de retardo");
    lag::print(&r);
    assert!(r.failures.is_empty(), "{:?}", r.failures);
    assert!(r.start_total.is_some(), "no se detectó ningún arranque");
}

#[test]
#[ignore]
fn autofocus_smoke() {
    let Some((rt, h)) = setup(18774) else { return };
    let mut cases = vec![];
    for rb in [true, false] {
        let env = af::connect(&rt, &h, rb, 300, false).expect("conexión");
        cases.push(af::run_case(&h, &env, FocusMode::SoftwareRoi, 0.25, rb, 300, false).expect("caso AF"));
    }
    af::print_cases(&cases);
    assert!(cases.iter().all(|c| c.motor_stopped), "motor de foco en marcha al terminar");
    let p = af::run_preempt(&rt, &h, false).expect("toma manual");
    assert!(p.release_to_stop_ms.is_some() && p.stays_stopped, "{p:?}");
}

/// Corte de red con la cámara panoramizando por DVRIP (sin hombre muerto en la
/// cámara) y el operador soltando el mando durante el corte: al volver, la
/// cámara no debe seguir moviéndose. Falla con camdalf-ptz a 2026-12-04 (ver informe).
#[test]
#[ignore]
fn no_motion_left_after_outage_dvrip() {
    let Some((rt, h)) = setup(18814) else { return };
    let m = robust::mock_cut(&rt, &h, PtzBackendKind::Auto, true, true, Duration::from_secs(3)).expect("corte");
    robust::print(&[], std::slice::from_ref(&m));
    assert!(!m.moving_at_end, "la cámara sigue moviéndose tras reconectar: {m:?}");
}

#[test]
#[ignore]
fn reconnects_after_cuts() {
    let Some((rt, h)) = setup(18794) else { return };
    let s = robust::stream_cut(&h, Duration::from_secs(2));
    let m = robust::mock_cut(&rt, &h, PtzBackendKind::Onvif, true, true, Duration::from_secs(3)).expect("corte");
    robust::print(std::slice::from_ref(&s), std::slice::from_ref(&m));
    assert!(s.ok, "el vídeo no volvió");
    assert!(m.ok, "{m:?}");
}
