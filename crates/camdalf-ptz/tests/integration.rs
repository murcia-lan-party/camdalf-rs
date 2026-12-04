//! Pruebas de extremo a extremo: el cliente real contra la cámara simulada.

use camdalf_core::{CameraProfile, FocusActuator, FocusDrive, MotionProbe, PtzBackendKind, Velocity};
use camdalf_ptz::mock::{MockCamera, MockConfig};
use camdalf_ptz::{ActiveBackend, Command, PtzHandle, PtzOptions};
use std::time::{Duration, Instant};

fn profile(cam: &MockCamera, backend: PtzBackendKind) -> CameraProfile {
    CameraProfile {
        name: "mock".into(),
        host: "127.0.0.1".into(),
        onvif_port: cam.onvif_addr.port(),
        user: "admin".into(),
        pass: "admin".into(),
        // Puerto cerrado si el simulador no tiene DVRIP.
        dvrip_port: cam.dvrip_addr.map(|a| a.port()).unwrap_or(1),
        http_port: cam.onvif_addr.port(),
        backend,
        ..Default::default()
    }
}

async fn wait_until(what: &str, timeout: Duration, mut f: impl FnMut() -> bool) {
    let t0 = Instant::now();
    while !f() {
        if t0.elapsed() > timeout {
            panic!("tiempo agotado esperando: {what}");
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
}

async fn connect(cam: &MockCamera, backend: PtzBackendKind, opts: PtzOptions) -> PtzHandle {
    let h = PtzHandle::connect_with(&tokio::runtime::Handle::current(), profile(cam, backend), opts, None);
    let h2 = h.clone();
    wait_until("conexión", Duration::from_secs(8), move || h2.state().status.is_connected()).await;
    h
}

fn last_t(cam: &MockCamera, op: &str) -> Option<f64> {
    cam.log().iter().rev().find(|e| e.op == op).map(|e| e.t_ms)
}

fn first_t_after(cam: &MockCamera, op: &str, after: f64) -> Option<f64> {
    cam.log().iter().find(|e| e.op == op && e.t_ms >= after).map(|e| e.t_ms)
}

fn sim_vel(cam: &MockCamera) -> (f64, f64, f64) {
    cam.with_sim(|s| s.vel)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn onvif_connect_reads_everything_with_stale_xaddr_and_clock_skew() {
    let cam = MockCamera::start(MockConfig {
        dvrip_port: None,
        clock_offset_s: 3600,
        max_clock_skew_s: 5,
        stale_xaddr: true,
        ..Default::default()
    })
    .await
    .unwrap();
    let h = connect(&cam, PtzBackendKind::Onvif, PtzOptions::default()).await;
    let s = h.state();
    assert_eq!(s.active_backend, Some(ActiveBackend::Onvif));
    assert_eq!(s.device.as_ref().unwrap().model, "MOCK-PTZ");
    assert_eq!(s.presets.len(), 2);
    assert_eq!(s.encoders.len(), 2);
    assert_eq!(s.encoders[0].gov_length, Some(50));
    let main = s.streams.main.as_ref().unwrap();
    assert_eq!(main.url, "rtsp://127.0.0.1:554/main", "la IP vieja de GetStreamUri se sustituye");
    assert_eq!(main.url_with_userinfo(), "rtsp://admin:admin@127.0.0.1:554/main");
    assert_eq!(s.streams.sub.as_ref().unwrap().url, "rtsp://127.0.0.1:554/sub");
    let caps = h.caps();
    assert!(caps.continuous && caps.absolute && caps.camera_af && caps.native_one_push, "{caps:?}");
    assert_eq!(s.focus.video_source_token.as_deref(), Some("VS0"));
    assert_eq!(cam.auth_failures(), 0, "WS-Security con desfase de reloj debe pasar");
    assert_eq!(cam.parse_errors(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stop_is_not_blocked_by_slow_preset() {
    let mut cfg = MockConfig { dvrip_port: None, ..Default::default() };
    cfg.op_latency.insert("GotoPreset".into(), Duration::from_millis(3000));
    let cam = MockCamera::start(cfg).await.unwrap();
    let h = connect(&cam, PtzBackendKind::Onvif, PtzOptions::default()).await;
    h.command(Command::GotoPreset("1".into())).unwrap();
    wait_until("GotoPreset recibido", Duration::from_secs(2), || cam.count("GotoPreset") == 1).await;
    h.set_velocity(Velocity::new(0.5, 0.0, 0.0));
    wait_until("ContinuousMove", Duration::from_secs(2), || cam.count("ContinuousMove") >= 1).await;
    let t_stop = cam.now_ms();
    h.stop();
    let hh = h.clone();
    wait_until("Stop", Duration::from_secs(2), || first_t_after(&cam, "Stop", t_stop).is_some()).await;
    let dt = first_t_after(&cam, "Stop", t_stop).unwrap() - t_stop;
    assert!(dt < 100.0, "la parada tardó {dt:.1} ms con un preset de 3 s pendiente");
    // Comprobación de que el preset sigue pendiente de verdad.
    assert!(cam.now_ms() - last_t(&cam, "GotoPreset").unwrap() < 3000.0);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(hh.state().rtt.last_stop_ms < 100.0, "{:?}", hh.state().rtt);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stop_overtakes_inflight_move_and_is_repeated() {
    let mut cfg = MockConfig { dvrip_port: None, ..Default::default() };
    cfg.op_latency.insert("ContinuousMove".into(), Duration::from_millis(400));
    let cam = MockCamera::start(cfg).await.unwrap();
    let h = connect(&cam, PtzBackendKind::Onvif, PtzOptions::default()).await;
    h.set_velocity(Velocity::new(0.0, 0.5, 0.0));
    wait_until("ContinuousMove", Duration::from_secs(2), || cam.count("ContinuousMove") >= 1).await;
    let t_stop = cam.now_ms();
    h.stop();
    wait_until("Stop", Duration::from_secs(2), || first_t_after(&cam, "Stop", t_stop).is_some()).await;
    let dt = first_t_after(&cam, "Stop", t_stop).unwrap() - t_stop;
    assert!(dt < 60.0, "parada con movimiento en vuelo: {dt:.1} ms");
    // Segunda parada tras la respuesta del movimiento en vuelo.
    wait_until("segunda parada", Duration::from_secs(3), || cam.count("Stop") >= 2).await;
    tokio::time::sleep(Duration::from_millis(600)).await;
    let log = cam.log();
    let last_move = log.iter().rev().find(|e| e.op == "ContinuousMove").map(|e| e.t_ms).unwrap();
    let last_stop = log.iter().rev().find(|e| e.op == "Stop").map(|e| e.t_ms).unwrap();
    assert!(last_stop > last_move, "ningún arranque después de la última parada");
    assert_eq!(sim_vel(&cam), (0.0, 0.0, 0.0));
    assert!(!h.is_moving());
    assert!(h.last_motion_end().is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn burst_of_velocity_changes_is_coalesced_latest_wins() {
    let mut cfg = MockConfig { dvrip_port: None, ..Default::default() };
    cfg.op_latency.insert("ContinuousMove".into(), Duration::from_millis(50));
    let cam = MockCamera::start(cfg).await.unwrap();
    let h = connect(&cam, PtzBackendKind::Onvif, PtzOptions::default()).await;
    cam.clear_log();
    let mut last = Velocity::ZERO;
    for i in 1..=100 {
        last = Velocity::new(i as f32 * 0.0073, -(i as f32) * 0.002, 0.0);
        h.set_velocity(last);
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    // Mantener la última intención sin cambios durante 300 ms (sin refresco aún).
    let t0 = Instant::now();
    while t0.elapsed() < Duration::from_millis(300) {
        h.set_velocity(last);
        tokio::time::sleep(Duration::from_millis(16)).await;
    }
    let n = cam.count("ContinuousMove");
    assert!((1..=12).contains(&n), "{n} peticiones para 100 cambios");
    let (p, t, _) = sim_vel(&cam);
    // 0.73 -> 12/16 = 0.75; -0.2 -> -3/16 = -0.1875
    assert!((p - 0.75).abs() < 1e-6 && (t + 0.1875).abs() < 1e-6, "velocidad final {p} {t}");
    h.stop();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn watchdog_stops_when_ui_stops_refreshing() {
    let cam = MockCamera::start(MockConfig { dvrip_port: None, honour_timeout: false, ..Default::default() }).await.unwrap();
    let h = connect(&cam, PtzBackendKind::Onvif, PtzOptions::default()).await;
    let t0 = cam.now_ms();
    h.set_velocity(Velocity::new(-0.6, 0.0, 0.0));
    wait_until("vigilante", Duration::from_secs(3), || first_t_after(&cam, "Stop", t0).is_some()).await;
    let dt = first_t_after(&cam, "Stop", t0).unwrap() - t0;
    assert!((950.0..1600.0).contains(&dt), "el vigilante paró a los {dt:.0} ms");
    assert_eq!(sim_vel(&cam), (0.0, 0.0, 0.0));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn held_velocity_is_refreshed_as_deadman() {
    let cam = MockCamera::start(MockConfig { dvrip_port: None, honour_timeout: true, ..Default::default() }).await.unwrap();
    let h = connect(&cam, PtzBackendKind::Onvif, PtzOptions::default()).await;
    cam.clear_log();
    let t0 = Instant::now();
    while t0.elapsed() < Duration::from_millis(1800) {
        h.set_velocity(Velocity::new(0.3, 0.0, 0.0));
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    let n = cam.count("ContinuousMove");
    assert!((4..=7).contains(&n), "refrescos: {n}");
    assert!(cam.with_sim(|s| s.moving()), "con Timeout PT1S respetado, el refresco mantiene el movimiento");
    assert!(cam.log().iter().all(|e| e.op != "ContinuousMove" || e.detail.contains("timeout=Some(1s)")));
    h.stop();
    wait_until("parada", Duration::from_secs(1), || !cam.with_sim(|s| s.moving())).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stop_fault_falls_back_to_zero_velocity() {
    let cam = MockCamera::start(MockConfig { dvrip_port: None, stop_faults: true, honour_timeout: false, ..Default::default() }).await.unwrap();
    let h = connect(&cam, PtzBackendKind::Onvif, PtzOptions::default()).await;
    h.set_velocity(Velocity::new(0.5, 0.5, 0.0));
    wait_until("movimiento", Duration::from_secs(2), || cam.with_sim(|s| s.moving())).await;
    h.stop();
    wait_until("parada por velocidad cero", Duration::from_secs(2), || !cam.with_sim(|s| s.moving())).await;
    assert!(cam.log().iter().any(|e| e.op == "ContinuousMove" && e.detail.starts_with("pan=0.0000 tilt=0.0000 zoom=0.0000")));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn auto_prefers_dvrip_and_replays_command_on_stop() {
    let cam = MockCamera::start(MockConfig::default()).await.unwrap();
    let h = connect(&cam, PtzBackendKind::Auto, PtzOptions::default()).await;
    let s = h.state();
    assert_eq!(s.active_backend, Some(ActiveBackend::Dvrip), "{}", s.backend_reason);
    assert_eq!(s.presets.len(), 2, "presets por ONVIF");
    assert_eq!(s.focus.drive_via, Some(ActiveBackend::Dvrip));
    let t0 = cam.now_ms();
    h.set_velocity(Velocity::new(1.0, 0.0, 0.0));
    wait_until("DVRIP start", Duration::from_secs(2), || {
        cam.log().iter().any(|e| e.t_ms >= t0 && e.detail == "DirectionRight preset=65535 step=8")
    })
    .await;
    assert!(cam.with_sim(|s| s.vel.0 > 0.99));
    // Velocidad repetida: no se reenvía la misma orden.
    for _ in 0..20 {
        h.set_velocity(Velocity::new(1.0, 0.0, 0.0));
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    // Solo arranques: las paradas de la conexión pueden caer después de t0.
    assert_eq!(cam.log().iter().filter(|e| e.t_ms >= t0 && e.detail.contains("preset=65535")).count(), 1);
    let ts = cam.now_ms();
    h.stop();
    wait_until("DVRIP stop", Duration::from_secs(2), || {
        cam.log().iter().any(|e| e.t_ms >= ts && e.detail == "DirectionRight preset=-1 step=8")
    })
    .await;
    assert_eq!(sim_vel(&cam), (0.0, 0.0, 0.0));
    // Foco por DVRIP.
    h.focus_drive(FocusDrive::Far(0.5));
    wait_until("FocusFar", Duration::from_secs(2), || cam.log().iter().any(|e| e.detail == "FocusFar preset=65535 step=5")).await;
    h.focus_drive(FocusDrive::Stop);
    wait_until("FocusFar stop", Duration::from_secs(2), || cam.log().iter().any(|e| e.detail == "FocusFar preset=-1 step=5")).await;
    assert_eq!(cam.auth_failures(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn auto_falls_back_to_onvif_without_dvrip() {
    let cam = MockCamera::start(MockConfig { dvrip_port: None, ..Default::default() }).await.unwrap();
    let h = connect(&cam, PtzBackendKind::Auto, PtzOptions::default()).await;
    let s = h.state();
    assert_eq!(s.active_backend, Some(ActiveBackend::Onvif));
    assert!(s.backend_reason.contains("DVRIP"), "{}", s.backend_reason);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn auto_uses_form_cgi_for_jidtech_model() {
    let cam = MockCamera::start(MockConfig { dvrip_port: None, model: "IPD-E2A5L18".into(), ..Default::default() }).await.unwrap();
    let h = connect(&cam, PtzBackendKind::Auto, PtzOptions::default()).await;
    assert_eq!(h.state().active_backend, Some(ActiveBackend::FormCgi));
    let t0 = cam.now_ms();
    h.set_velocity(Velocity::new(0.0, 0.0, 1.0));
    wait_until("zoom in", Duration::from_secs(2), || cam.log().iter().any(|e| e.t_ms >= t0 && e.detail.starts_with("command=13"))).await;
    let ts = cam.now_ms();
    h.stop();
    wait_until("stop", Duration::from_secs(2), || cam.log().iter().any(|e| e.t_ms >= ts && e.detail.starts_with("command=0"))).await;
    assert_eq!(sim_vel(&cam), (0.0, 0.0, 0.0));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn onvif_focus_drive_absolute_af_and_one_push() {
    let mut cfg = MockConfig { dvrip_port: None, ..Default::default() };
    cfg.focus.travel_s = 1.0;
    cfg.focus.backlash_s = 0.05;
    let cam = MockCamera::start(cfg).await.unwrap();
    let h = connect(&cam, PtzBackendKind::Onvif, PtzOptions::default()).await;
    let p0 = cam.with_sim(|s| s.focus_pos);
    h.drive(FocusDrive::Far(1.0));
    wait_until("ImagingMove", Duration::from_secs(2), || cam.count("ImagingMove") == 1).await;
    tokio::time::sleep(Duration::from_millis(150)).await;
    h.drive(FocusDrive::Stop);
    wait_until("ImagingStop", Duration::from_secs(2), || cam.count("ImagingStop") >= 1).await;
    let p1 = cam.with_sim(|s| s.focus_pos);
    assert!(p1 > p0, "el foco debe avanzar hacia lejos ({p0} -> {p1})");
    assert!(cam.log().iter().any(|e| e.op == "ImagingMove" && e.detail == "continuous speed=1.000"));
    // Lectura de posición durante y tras el movimiento.
    let hh = h.clone();
    wait_until("posición leída", Duration::from_secs(2), move || hh.position().is_some()).await;

    h.set_absolute(0.2);
    wait_until("absoluto", Duration::from_secs(2), || cam.log().iter().any(|e| e.detail == "absolute position=0.200")).await;
    let hh = h.clone();
    wait_until("posición 0.2", Duration::from_secs(3), move || hh.position().is_some_and(|p| (p - 0.2).abs() < 0.02)).await;

    h.set_camera_af(true);
    wait_until("AF auto", Duration::from_secs(2), || cam.with_sim(|s| s.af_auto)).await;
    let hh = h.clone();
    wait_until("estado AF", Duration::from_secs(2), move || hh.state().focus.camera_af_on == Some(true)).await;
    h.set_camera_af(false);
    wait_until("AF manual", Duration::from_secs(2), || !cam.with_sim(|s| s.af_auto)).await;

    assert!(h.trigger_native_one_push());
    wait_until("un toque", Duration::from_secs(6), || {
        let l = cam.log();
        let modes: Vec<_> = l.iter().filter(|e| e.op == "SetImagingSettings").map(|e| e.detail.clone()).collect();
        modes.len() >= 4 && modes[modes.len() - 2] == "AutoFocusMode=AUTO" && modes[modes.len() - 1] == "AutoFocusMode=MANUAL"
    })
    .await;
    assert_eq!(cam.parse_errors(), 0);
    assert_eq!(cam.auth_failures(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn focus_waits_while_zooming() {
    let cam = MockCamera::start(MockConfig { dvrip_port: None, ..Default::default() }).await.unwrap();
    let h = connect(&cam, PtzBackendKind::Onvif, PtzOptions::default()).await;
    let t0 = Instant::now();
    h.focus_drive(FocusDrive::Near(0.5));
    // Zoom en marcha a la vez: el foco no debe salir.
    while t0.elapsed() < Duration::from_millis(300) {
        h.set_velocity(Velocity::new(0.0, 0.0, 0.8));
        h.focus_drive(FocusDrive::Near(0.5));
        tokio::time::sleep(Duration::from_millis(20)).await;
        if cam.count("ContinuousMove") > 0 {
            break;
        }
    }
    wait_until("zoom", Duration::from_secs(1), || cam.count("ContinuousMove") >= 1).await;
    assert!(h.is_zooming());
    // Nota: el primer focus_drive pudo salir antes que el zoom; a partir de aquí
    // no debe salir ninguno mientras el zoom siga.
    let before = cam.count("ImagingMove");
    let t1 = Instant::now();
    while t1.elapsed() < Duration::from_millis(300) {
        h.set_velocity(Velocity::new(0.0, 0.0, 0.8));
        h.focus_drive(FocusDrive::Near(0.5));
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(cam.count("ImagingMove"), before, "foco enviado durante un zoom");
    h.stop();
    wait_until("foco tras el zoom", Duration::from_secs(2), || cam.count("ImagingMove") > before).await;
    h.focus_drive(FocusDrive::Stop);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn slow_commands_encoder_presets_home_snapshot_are_well_formed() {
    let cam = MockCamera::start(MockConfig { dvrip_port: None, ..Default::default() }).await.unwrap();
    let h = connect(&cam, PtzBackendKind::Onvif, PtzOptions::default()).await;
    h.command(Command::SetEncoder { token: "ENC_MAIN".into(), gov_length: Some(25), fps: Some(20) }).unwrap();
    let hh = h.clone();
    wait_until("codificador", Duration::from_secs(3), move || hh.state().encoder_result.is_some()).await;
    let s = h.state();
    let r = s.encoder_result.clone().unwrap();
    assert!(r.contains("Some(25)") && r.contains("Some(20)") && !r.contains("no aplicó"), "{r}");
    assert_eq!(s.encoders.iter().find(|e| e.token == "ENC_MAIN").unwrap().gov_length, Some(25));

    h.command(Command::SetPreset { token: None, name: "Nuevo".into() }).unwrap();
    let hh = h.clone();
    wait_until("preset nuevo", Duration::from_secs(3), move || hh.state().presets.len() == 3).await;
    let tok = h.state().presets.iter().find(|p| p.name == "Nuevo").unwrap().token.clone();
    h.command(Command::RemovePreset(tok)).unwrap();
    let hh = h.clone();
    wait_until("preset borrado", Duration::from_secs(3), move || hh.state().presets.len() == 2).await;

    h.command(Command::Home).unwrap();
    wait_until("home", Duration::from_secs(2), || cam.count("GotoHomePosition") == 1).await;
    assert!(h.is_moving(), "un preset/home cuenta como movimiento durante preset_motion");
    h.command(Command::Center).unwrap();
    h.command(Command::AbsoluteMove { pan: 0.1, tilt: 0.2, zoom: 0.3 }).unwrap();
    wait_until("absoluto", Duration::from_secs(2), || cam.count("AbsoluteMove") >= 1).await;

    let jpg = h.snapshot().await.unwrap().unwrap();
    assert_eq!(&jpg[..2], &[0xFF, 0xD8]);

    h.command(Command::RefreshInfo).unwrap();
    wait_until("refresco", Duration::from_secs(3), || cam.count("GetDeviceInformation") >= 2).await;
    assert_eq!(cam.parse_errors(), 0, "algún cuerpo SOAP no es XML válido");
    assert_eq!(cam.auth_failures(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn detects_onvif_port_by_ws_discovery_and_probing() {
    let cam = MockCamera::start(MockConfig { dvrip_port: None, ws_discovery_port: Some(0), stale_xaddr: false, ..Default::default() })
        .await
        .unwrap();
    let ws = cam.ws_discovery_addr.unwrap().port();
    let port = cam.onvif_addr.port();
    assert_eq!(camdalf_ptz::detect_onvif_port_with("127.0.0.1", ws, &[]).await, Some(port));
    // Sin WS-Discovery (puerto UDP cerrado): por sondeo.
    assert_eq!(camdalf_ptz::detect_onvif_port_with("127.0.0.1", 9, &[1, port]).await, Some(port));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reconnects_after_camera_restart() {
    let cam = MockCamera::start(MockConfig { dvrip_port: None, ..Default::default() }).await.unwrap();
    let port = cam.onvif_addr.port();
    let opts = PtzOptions { keepalive_every: Duration::from_millis(100), ..Default::default() };
    let h = connect(&cam, PtzBackendKind::Onvif, opts).await;
    drop(cam);
    let hh = h.clone();
    wait_until("desconexión", Duration::from_secs(5), move || !hh.state().status.is_connected()).await;
    // Las llamadas de la interfaz no bloquean mientras tanto.
    let t = Instant::now();
    h.set_velocity(Velocity::new(1.0, 0.0, 0.0));
    h.stop();
    assert!(h.command(Command::Home).is_err());
    assert!(t.elapsed() < Duration::from_millis(5));
    let cam2 = MockCamera::start(MockConfig { onvif_port: port, dvrip_port: None, ..Default::default() }).await.unwrap();
    let hh = h.clone();
    wait_until("reconexión", Duration::from_secs(10), move || hh.state().status.is_connected()).await;
    h.set_velocity(Velocity::new(0.5, 0.0, 0.0));
    wait_until("movimiento tras reconectar", Duration::from_secs(2), || cam2.count("ContinuousMove") >= 1).await;
    h.stop();
}
