//! Capturas de cada pestaña con wgpu (egui_kittest) contra la cámara simulada
//! y fotogramas sintéticos. No corre por defecto:
//!   CAMDALF_SHOTS=dir cargo test -p camdalf-app shots -- --ignored --nocapture

use crate::app::{AppOptions, CamdalfApp, Tab};
use camdalf_core::{AppConfig, CameraProfile, VideoFrame};
use camdalf_ptz::mock::{MockCamera, MockConfig};
use egui_kittest::Harness;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Barras de color + tablero, en NV12 BT.709 de rango limitado.
fn test_frame(seq: u64, w: usize, h: usize) -> VideoFrame {
    let bars: [(f32, f32, f32); 7] =
        [(0.75, 0.75, 0.75), (0.75, 0.75, 0.0), (0.0, 0.75, 0.75), (0.0, 0.75, 0.0), (0.75, 0.0, 0.75), (0.75, 0.0, 0.0), (0.0, 0.0, 0.75)];
    let rgb = |x: usize, y: usize| -> (f32, f32, f32) {
        if y < h * 2 / 3 {
            bars[(x * 7 / w).min(6)]
        } else {
            let c = if ((x + seq as usize * 2) / 40 + y / 40).is_multiple_of(2) { 0.9 } else { 0.1 };
            (c, c, c)
        }
    };
    let yuv = |(r, g, b): (f32, f32, f32)| {
        let yy = 0.2126 * r + 0.7152 * g + 0.0722 * b;
        let u = (b - yy) / 1.8556;
        let v = (r - yy) / 1.5748;
        (16.0 + 219.0 * yy, 128.0 + 224.0 * u, 128.0 + 224.0 * v)
    };
    let mut ybuf = vec![0u8; w * h];
    let mut uv = vec![0u8; w * h / 2];
    for y in 0..h {
        for x in 0..w {
            let (yy, u, v) = yuv(rgb(x, y));
            ybuf[y * w + x] = yy as u8;
            if x % 2 == 0 && y % 2 == 0 {
                uv[(y / 2) * w + x] = u as u8;
                uv[(y / 2) * w + x + 1] = v as u8;
            }
        }
    }
    let t = Instant::now();
    VideoFrame { width: w as u32, height: h as u32, y: ybuf, y_stride: w, uv, uv_stride: w, full_range: false, bt709: true, seq, t_recv: t, t_decoded: t }
}

#[test]
#[ignore]
fn shots() {
    let dir = PathBuf::from(std::env::var("CAMDALF_SHOTS").unwrap_or_else(|_| "target/shots".into()));
    std::fs::create_dir_all(&dir).unwrap();
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    let cam = rt.block_on(MockCamera::start(MockConfig::default())).unwrap();
    let cfg_dir = std::env::temp_dir().join(format!("camdalf-shots-{}", std::process::id()));
    let cfg_path = cfg_dir.join("cameras.json");
    let profile = CameraProfile {
        name: "Simulada".into(),
        host: "127.0.0.1".into(),
        onvif_port: cam.onvif_addr.port(),
        dvrip_port: cam.dvrip_addr.map(|a| a.port()).unwrap_or(34567),
        // Vídeo de prueba inyectado: una ruta manual que no existe evita que ONVIF arranque otro.
        rtsp_main: "rtsp://127.0.0.1:9/nada".into(),
        rtsp_sub: "rtsp://127.0.0.1:9/nada".into(),
        ..Default::default()
    };
    let cfg = AppConfig { last: Some(profile.clone()), cameras: vec![profile], ..Default::default() };
    cfg.save_to(&cfg_path).unwrap();
    let mut opts = AppOptions::new(cfg_path);
    opts.no_outputs = true;
    let handle = rt.handle().clone();
    let mut h = Harness::builder()
        .with_size([1280.0, 720.0])
        .with_accessibility_check(false)
        .wgpu()
        .build_eframe(move |cc| CamdalfApp::new(cc, handle, opts));
    let mut seq = 0;
    let mut pump = |h: &mut Harness<'_, CamdalfApp>, ms: u64| {
        let end = Instant::now() + Duration::from_millis(ms);
        while Instant::now() < end {
            seq += 1;
            h.state().slot.publish(Arc::new(test_frame(seq, 1280, 720)));
            h.step();
            std::thread::sleep(Duration::from_millis(30));
        }
    };
    pump(&mut h, 2500);
    assert!(h.state().ptz_state.status.is_connected(), "la cámara simulada no conectó: {:?}", h.state().ptz_state.status);
    let shots: [(&str, Tab); 5] = [
        ("1-control", Tab::Control),
        ("2-enfoque", Tab::Enfoque),
        ("3-conexion", Tab::Conexion),
        ("4-obs", Tab::Obs),
        ("5-diagnostico", Tab::Diagnostico),
    ];
    for (name, tab) in shots {
        h.state_mut().tab = tab;
        if tab == Tab::Enfoque {
            h.state_mut().prefs.peaking = true;
            h.state_mut().prefs.magnifier = 2;
            h.state_mut().prefs.overlay_stats = true;
        }
        pump(&mut h, 600);
        let img = h.render().unwrap();
        img.save(dir.join(format!("{name}.png"))).unwrap();
        if tab == Tab::Enfoque {
            h.state_mut().prefs.peaking = false;
            h.state_mut().prefs.magnifier = 0;
            h.state_mut().prefs.overlay_stats = false;
        }
    }
    // Parte baja de las pestañas largas.
    for (name, tab, off) in [
        ("2a-enfoque-medio", Tab::Enfoque, 560.0),
        ("2b-enfoque-abajo", Tab::Enfoque, 5000.0),
        ("5a-diagnostico-medio", Tab::Diagnostico, 560.0),
        ("5b-diagnostico-abajo", Tab::Diagnostico, 5000.0),
        ("1b-control-abajo", Tab::Control, 5000.0),
    ] {
        h.state_mut().tab = tab;
        pump(&mut h, 200);
        h.state_mut().side_scroll = Some(off);
        pump(&mut h, 300);
        h.render().unwrap().save(dir.join(format!("{name}.png"))).unwrap();
    }
    h.state_mut().clean = true;
    pump(&mut h, 300);
    h.render().unwrap().save(dir.join("6-limpia.png")).unwrap();
    h.state_mut().clean = false;
    h.state_mut().help_open = true;
    pump(&mut h, 300);
    h.render().unwrap().save(dir.join("7-ayuda.png")).unwrap();
    drop(h);
    drop(cam);
    let _ = std::fs::remove_dir_all(cfg_dir);
}
