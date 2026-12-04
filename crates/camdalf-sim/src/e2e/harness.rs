use crate::barcode;
use crate::camera::{SimCamera, SimConfig};
use crate::stream::StreamConfig;
use anyhow::{bail, Context, Result};
use camdalf_core::{CameraProfile, FrameSlot, PtzBackendKind};
use camdalf_ptz::mock::{MockConfig, MockFocus};
use camdalf_ptz::{PtzHandle, PtzOptions};
use camdalf_video::{HwPolicy, VideoConfig, VideoHandle};
use parking_lot::Mutex;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use tokio::runtime::Runtime;

#[derive(Debug, Clone)]
pub struct E2eOptions {
    pub width: usize,
    pub height: usize,
    pub fps: u32,
    pub encoder: String,
    pub ffmpeg: String,
    pub mediamtx: PathBuf,
    pub rtsp_port: u16,
    pub hw: HwPolicy,
    /// Retardo extra simulado de la cámara (ISP/codificador/arranque de motor).
    pub camera_delay_ms: u64,
    /// Recorrido completo del foco simulado.
    pub travel_ms: u64,
}

impl Default for E2eOptions {
    fn default() -> Self {
        E2eOptions {
            width: 1280,
            height: 720,
            fps: 30,
            encoder: "libopenh264".into(),
            ffmpeg: "ffmpeg".into(),
            mediamtx: crate::stream::default_mediamtx().unwrap_or_else(|| PathBuf::from("mediamtx")),
            rtsp_port: 18654,
            hw: HwPolicy::Auto,
            camera_delay_ms: 0,
            travel_ms: 10_000,
        }
    }
}

/// Un fotograma decodificado tal como lo vio el observador.
#[derive(Debug, Clone, Copy)]
pub struct FrameRec {
    pub seq: u64,
    pub t_recv: Instant,
    pub t_decoded: Instant,
    pub t_seen: Instant,
    pub ts_us: Option<u64>,
    /// Diferencia media absoluta de luma con el fotograma anterior (zona central).
    pub diff: f32,
}

/// Consume el FrameSlot como lo haría la interfaz y anota cada fotograma.
pub struct Watcher {
    recs: Arc<Mutex<VecDeque<FrameRec>>>,
    stop: Arc<AtomicBool>,
    th: Option<JoinHandle<()>>,
}

const REC_CAP: usize = 20_000;

fn region_diff(prev: &mut Vec<u8>, y: &[u8], stride: usize, w: usize, h: usize) -> Option<f32> {
    let top = (barcode::rows(w) + 8).max(h * 15 / 100);
    let (bot, l, r) = (h * 85 / 100, w / 10, w * 9 / 10);
    let mut cur = Vec::with_capacity((bot - top) / 4 * (r - l) / 4 + 1);
    for yy in (top..bot).step_by(4) {
        for xx in (l..r).step_by(4) {
            cur.push(*y.get(yy * stride + xx)?);
        }
    }
    let d = (prev.len() == cur.len() && !cur.is_empty())
        .then(|| cur.iter().zip(prev.iter()).map(|(a, b)| a.abs_diff(*b) as u64).sum::<u64>() as f32 / cur.len() as f32);
    *prev = cur;
    d
}

impl Watcher {
    pub fn start(slot: Arc<FrameSlot>) -> Result<Watcher> {
        let recs = Arc::new(Mutex::new(VecDeque::with_capacity(REC_CAP)));
        let stop = Arc::new(AtomicBool::new(false));
        let (r2, s2) = (recs.clone(), stop.clone());
        let th = std::thread::Builder::new().name("camdalf-e2e-watch".into()).spawn(move || {
            let mut last = None;
            let mut prev = Vec::new();
            while !s2.load(Ordering::Relaxed) {
                let Some(f) = slot.wait_newer(last, Duration::from_millis(100)) else { continue };
                let t_seen = Instant::now();
                last = Some(f.seq);
                let (w, h) = (f.width as usize, f.height as usize);
                let ts_us = barcode::read(&f.y, f.y_stride, w);
                let Some(diff) = region_diff(&mut prev, &f.y, f.y_stride, w, h) else { continue };
                let mut g = r2.lock();
                if g.len() >= REC_CAP {
                    g.pop_front();
                }
                g.push_back(FrameRec { seq: f.seq, t_recv: f.t_recv, t_decoded: f.t_decoded, t_seen, ts_us, diff });
            }
        })?;
        Ok(Watcher { recs, stop, th: Some(th) })
    }

    pub fn since(&self, t: Instant) -> Vec<FrameRec> {
        self.recs.lock().iter().filter(|r| r.t_seen >= t).copied().collect()
    }

    pub fn last(&self) -> Option<FrameRec> {
        self.recs.lock().back().copied()
    }

    /// Espera a que la imagen esté quieta durante `window` (al menos 3 fotogramas).
    pub fn wait_still(&self, thr: f32, window: Duration, timeout: Duration) -> bool {
        let end = Instant::now() + timeout;
        while Instant::now() < end {
            let now = Instant::now();
            if let Some(from) = now.checked_sub(window) {
                let f = self.since(from);
                if f.len() >= 3 && f.iter().all(|r| r.diff < thr) {
                    return true;
                }
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        false
    }

    /// Percentiles 50/95/100 de la diferencia entre fotogramas durante `dur`.
    pub fn diff_stats(&self, dur: Duration) -> (f32, f32, f32) {
        let t = Instant::now();
        std::thread::sleep(dur);
        let mut v: Vec<f32> = self.since(t).iter().map(|r| r.diff).collect();
        if v.is_empty() {
            return (f32::NAN, f32::NAN, f32::NAN);
        }
        v.sort_by(|a, b| a.total_cmp(b));
        let q = |p: f32| v[((v.len() - 1) as f32 * p).round() as usize];
        (q(0.5), q(0.95), q(1.0))
    }
}

impl Drop for Watcher {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.th.take() {
            let _ = t.join();
        }
    }
}

/// Cámara simulada + vídeo real + observador. Los PtzHandle se crean por prueba.
pub struct Harness {
    pub opts: E2eOptions,
    pub cam: SimCamera,
    pub slot: Arc<FrameSlot>,
    pub video: VideoHandle,
    pub watch: Watcher,
}

pub fn mock_config(latency_ms: u64, focus: MockFocus) -> MockConfig {
    MockConfig {
        latency: Duration::from_millis(latency_ms),
        dvrip_latency: Duration::from_millis(latency_ms),
        stale_xaddr: false,
        focus,
        ..MockConfig::default()
    }
}

impl Harness {
    pub fn start(rt: &Runtime, opts: E2eOptions) -> Result<Harness> {
        if !opts.mediamtx.is_file() {
            bail!("no encuentro mediamtx en {} (usa --mediamtx o CAMDALF_MEDIAMTX)", opts.mediamtx.display());
        }
        let base = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
        let cfg = SimConfig {
            mock: mock_config(0, MockFocus { travel_s: opts.travel_ms as f64 / 1000.0, ..MockFocus::default() }),
            stream: StreamConfig {
                width: opts.width,
                height: opts.height,
                fps: opts.fps,
                encoder: opts.encoder.clone(),
                ffmpeg: opts.ffmpeg.clone(),
                mediamtx: Some(opts.mediamtx.clone()),
                rtsp_port: opts.rtsp_port,
                sub_path: None,
                work_dir: base.join(format!("camdalf-e2e-{}", std::process::id())),
                ..StreamConfig::default()
            },
            camera_delay: Duration::from_millis(opts.camera_delay_ms),
            ..SimConfig::default()
        };
        let cam = rt.block_on(SimCamera::start(cfg))?;
        cam.wait_publishing(Duration::from_secs(15))?;
        let slot = FrameSlot::new();
        let mut vc = VideoConfig::new(cam.rtsp_url());
        vc.hw = opts.hw;
        // ffmpeg necesita un momento para anunciar el stream en mediamtx.
        std::thread::sleep(Duration::from_millis(700));
        let video = VideoHandle::start(rt.handle(), vc, slot.clone(), None);
        let watch = Watcher::start(slot.clone())?;
        let end = Instant::now() + Duration::from_secs(20);
        while watch.last().is_none() {
            if Instant::now() > end {
                let st = video.stats();
                bail!("no llega vídeo: {} {:?}", st.state_text, st.last_error);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        Ok(Harness { opts, cam, slot, video, watch })
    }

    pub fn profile(&self, backend: PtzBackendKind) -> CameraProfile {
        let onvif = self.cam.onvif_addr().map(|a| a.port()).unwrap_or(0);
        CameraProfile {
            name: "Simulada".into(),
            host: "127.0.0.1".into(),
            onvif_port: onvif,
            user: "admin".into(),
            pass: "admin".into(),
            rtsp_port: self.opts.rtsp_port,
            rtsp_main: self.cam.rtsp_url(),
            use_main_stream: true,
            backend,
            // Puerto 1 = cerrado: en Auto, DVRIP no responde si el simulador no lo tiene.
            dvrip_port: self.cam.dvrip_addr().map(|a| a.port()).unwrap_or(1),
            ..CameraProfile::default()
        }
    }

    pub fn connect_ptz(&self, rt: &Runtime, backend: PtzBackendKind) -> Result<PtzHandle> {
        let h = PtzHandle::connect_with(rt.handle(), self.profile(backend), PtzOptions::default(), None);
        wait_connected(&h, Duration::from_secs(15)).context("conectando PtzHandle con el simulador")?;
        Ok(h)
    }

    pub fn set_mock(&self, rt: &Runtime, cfg: MockConfig) -> Result<()> {
        // El PtzHandle anterior manda una parada de cortesía al cerrarse: que llegue.
        std::thread::sleep(Duration::from_millis(300));
        rt.block_on(self.cam.restart_mock(Some(cfg)))
    }

/// Umbral de "la imagen se mueve": entre el ruido con la imagen quieta
    /// (incluidos los fotogramas clave, que cambian el ruido de compresión) y la
    /// diferencia típica con la cámara en movimiento. Mueve la cámara para medirla.
    pub fn motion_threshold(&self, ptz: &PtzHandle) -> Threshold {
        // Tras un salto de escena el codificador tarda en refinar la calidad.
        std::thread::sleep(Duration::from_millis(2000));
        let (still_med, still_p95, still_max) = self.watch.diff_stats(Duration::from_millis(2000));
        let v = camdalf_core::Velocity::new(1.0, 0.0, 0.0);
        let p = ptz.clone();
        let mover = std::thread::spawn(move || {
            let end = Instant::now() + Duration::from_millis(900);
            while Instant::now() < end {
                p.set_velocity(v);
                std::thread::sleep(Duration::from_millis(16));
            }
            p.stop();
        });
        std::thread::sleep(Duration::from_millis(300));
        let (moving_med, _, _) = self.watch.diff_stats(Duration::from_millis(500));
        let _ = mover.join();
        let mut thr = (still_p95 * 1.5).max(still_med * 3.0) + 0.5;
        let low_margin = thr > 0.5 * moving_med;
        if low_margin {
            thr = 0.5 * moving_med;
        }
        std::thread::sleep(Duration::from_millis(1500));
        Threshold { still_med, still_p95, still_max, moving_med, thr, low_margin }
    }
}

#[derive(Debug, Clone, Copy, Default, serde::Serialize)]
pub struct Threshold {
    pub still_med: f32,
    pub still_p95: f32,
    pub still_max: f32,
    pub moving_med: f32,
    pub thr: f32,
    /// El ruido quieto se acerca a la diferencia en movimiento: detección menos fiable.
    pub low_margin: bool,
}

pub fn wait_connected(h: &PtzHandle, timeout: Duration) -> Result<()> {
    let end = Instant::now() + timeout;
    while Instant::now() < end {
        if h.state().status.is_connected() {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let st = h.state();
    bail!("sin conexión tras {:?}: {} {:?}", timeout, st.status.label(), st.last_error.as_ref().map(|e| e.message.clone()))
}
