//! El actor por cámara: la parte sensible a la latencia.
//!
//! - Velocidad deseada "la última gana", como mucho una petición de
//!   movimiento en vuelo (carril Move).
//! - Las paradas van por su propio carril (Stop) y nunca esperan detrás de
//!   un movimiento, un preset ni nada lento; se envían dos veces.
//! - Órdenes lentas (presets, home, codificador) en el carril Slow; imaging
//!   (AF, foco absoluto, lectura de posición) en el carril Aux.
//! - Vigilante: si la interfaz deja de refrescar la intención, se para.

use crate::backend::{Backend, Lane};
use crate::cgi::{DahuaBackend, FormBackend};
use crate::dvrip::DvripBackend;
use crate::http::TransportError;
use crate::onvif::{pick_profiles, OnvifBackend, OnvifClient};
use crate::rtsp;
use crate::state::*;
use crate::util::quantize_axis;
use anyhow::{anyhow, bail, Result};
use camdalf_core::{CameraProfile, FocusActuator, FocusCaps, FocusDrive, MotionProbe, PtzBackendKind, Velocity};
use parking_lot::{Mutex, RwLock};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};
use tokio::runtime::Handle;
use tokio::sync::{mpsc, oneshot, watch, Notify};
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};

/// Ajustes del actor. Los valores por defecto son los de producción.
#[derive(Debug, Clone)]
pub struct PtzOptions {
    /// Si la interfaz no refresca una velocidad distinta de cero en este
    /// tiempo, se para (vigilante del lado de la aplicación).
    pub watchdog: Duration,
    /// Igual para el foco continuo (el motor de enfoque mantiene barridos largos).
    pub focus_watchdog: Duration,
    /// Zona muerta por eje (0..1).
    pub deadband: f32,
    /// Pasos de cuantización por eje.
    pub quant_steps: u32,
    /// Segunda parada: como mínimo este tiempo después de la primera...
    pub second_stop_after: Duration,
    /// ...y como mucho este, aunque siga una orden en vuelo.
    pub second_stop_max: Duration,
    /// Cada cuánto revisar las conexiones inactivas.
    pub keepalive_every: Duration,
    /// Duración estimada de un GotoPreset/Home/absoluto (la mayoría de estas
    /// cámaras no informan de MoveStatus fiable).
    pub preset_motion: Duration,
    /// Tiempo máximo para probar DVRIP en modo automático.
    pub vendor_probe_timeout: Duration,
    pub reconnect_max: Duration,
    /// Timeout de ContinuousMove (hombre muerto en la cámara), en segundos.
    pub deadman_s: u32,
    /// Invertir el sentido del foco (cerca/lejos) en los canales temporizados.
    pub invert_focus: bool,
}

impl Default for PtzOptions {
    fn default() -> Self {
        PtzOptions {
            watchdog: Duration::from_millis(1000),
            focus_watchdog: Duration::from_secs(30),
            deadband: 0.04,
            quant_steps: 16,
            second_stop_after: Duration::from_millis(150),
            second_stop_max: Duration::from_millis(1500),
            keepalive_every: Duration::from_secs(5),
            preset_motion: Duration::from_secs(3),
            vendor_probe_timeout: Duration::from_millis(1200),
            reconnect_max: Duration::from_secs(30),
            deadman_s: 1,
            invert_focus: false,
        }
    }
}

pub type Notifier = Arc<dyn Fn() + Send + Sync>;

/// Órdenes discretas (no críticas en latencia).
#[derive(Debug, Clone, PartialEq)]
pub enum Command {
    GotoPreset(String),
    /// token None = la cámara asigna uno nuevo.
    SetPreset { token: Option<String>, name: String },
    RemovePreset(String),
    RefreshPresets,
    Home,
    AbsoluteMove { pan: f32, tilt: f32, zoom: f32 },
    /// Vista general: AbsoluteMove(0, 0, 0).
    Center,
    /// Vuelve a leer información, perfiles, URLs y codificadores.
    RefreshInfo,
    /// Cambia GovLength y/o FPS y relee la configuración.
    SetEncoder { token: String, gov_length: Option<u32>, fps: Option<u32> },
    /// Busca el puerto ONVIF del host configurado (funciona sin conexión);
    /// el resultado aparece en `PtzState::detected_onvif_port`.
    DetectOnvifPort,
}

impl Command {
    fn is_positioning(&self) -> bool {
        matches!(self, Command::GotoPreset(_) | Command::Home | Command::AbsoluteMove { .. } | Command::Center)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CommandError {
    #[error("sin conexión con la cámara")]
    NotConnected,
    #[error("hay demasiadas órdenes pendientes")]
    Busy,
}

struct Intent {
    velocity: Velocity,
    touched: Instant,
    /// Contador global de paradas (PTZ o foco).
    gen: u64,
    ptz_gen: u64,
    focus_gen: u64,
    stop_pending: bool,
    stop_requested_at: Option<Instant>,
    focus: FocusDrive,
    focus_touched: Instant,
    focus_stop_pending: bool,
    abs_focus: Option<f32>,
    af_mode: Option<bool>,
    one_push: bool,
}

pub(crate) struct Session {
    motion: Arc<dyn Backend>,
    focus_drive: Option<Arc<dyn Backend>>,
    lens: Option<Arc<dyn Backend>>,
    slow: Arc<dyn Backend>,
    onvif: Option<Arc<OnvifClient>>,
    dead: AtomicBool,
    tasks: Mutex<Vec<JoinHandle<()>>>,
}

impl Session {
    fn fail(&self, why: &str) {
        if !self.dead.swap(true, Ordering::SeqCst) {
            warn!("sesión PTZ caída: {why}");
        }
    }
    fn is_dead(&self) -> bool {
        self.dead.load(Ordering::SeqCst)
    }
}

pub(crate) struct Shared {
    profile: CameraProfile,
    opts: PtzOptions,
    notifier: Option<Notifier>,
    rt: Handle,
    intent: Mutex<Intent>,
    wake_mover: Notify,
    wake_stopper: Notify,
    wake_aux: Notify,
    shutdown: AtomicBool,
    shutdown_notify: Notify,
    state: RwLock<Arc<PtzState>>,
    session: RwLock<Option<Arc<Session>>>,
    moving: AtomicBool,
    zooming: AtomicBool,
    focusing: AtomicBool,
    move_inflight: AtomicBool,
    last_motion_end: Mutex<Option<Instant>>,
    preset_until: Mutex<Option<Instant>>,
    /// f32 en bits; NaN = desconocida.
    focus_pos: AtomicU32,
    focus_caps: Mutex<FocusCaps>,
    stop_done: watch::Sender<u64>,
    /// Última orden de posicionamiento (preset/home/absoluto) y de foco
    /// absoluto/AF: la segunda parada no debe anularlas.
    ptz_positioned_at: Mutex<Option<Instant>>,
    focus_positioned_at: Mutex<Option<Instant>>,
    cmd_rx: Arc<tokio::sync::Mutex<mpsc::Receiver<Command>>>,
}

impl Shared {
    fn update(&self, f: impl FnOnce(&mut PtzState)) {
        {
            let mut g = self.state.write();
            let s = Arc::make_mut(&mut g);
            f(s);
        }
        if let Some(n) = &self.notifier {
            n();
        }
    }

    fn error(&self, msg: impl Into<String>) {
        let message = msg.into();
        warn!("{message}");
        self.update(|s| s.last_error = Some(LastError { message, at: SystemTime::now() }));
    }

    fn session(&self) -> Option<Arc<Session>> {
        self.session.read().clone()
    }

    fn is_shutdown(&self) -> bool {
        self.shutdown.load(Ordering::SeqCst)
    }

    fn request_stop(&self, ptz: bool, focus: bool) {
        {
            let mut i = self.intent.lock();
            i.gen += 1;
            if ptz {
                i.velocity = Velocity::ZERO;
                i.ptz_gen = i.gen;
                i.stop_pending = true;
                i.stop_requested_at = Some(Instant::now());
            }
            if focus {
                i.focus = FocusDrive::Stop;
                i.focus_gen = i.gen;
                i.focus_stop_pending = true;
            }
        }
        self.wake_stopper.notify_one();
        self.wake_mover.notify_one();
    }

    fn set_motion_flags(&self, v: Velocity) {
        let was = self.moving.swap(!v.is_zero(), Ordering::SeqCst);
        self.zooming.store(v.zoom != 0.0, Ordering::SeqCst);
        if was && v.is_zero() {
            *self.last_motion_end.lock() = Some(Instant::now());
        }
        self.update(|s| {
            s.moving = !v.is_zero();
            s.zooming = v.zoom != 0.0;
            if was && v.is_zero() {
                s.last_motion_end = Some(Instant::now());
            }
        });
    }

    fn set_focusing(&self, on: bool) {
        if self.focusing.swap(on, Ordering::SeqCst) != on {
            self.update(|s| s.focusing = on);
            if on {
                self.wake_aux.notify_one();
            }
        }
    }

    fn record_rtt(&self, ms: f32, stop_ms: Option<f32>) {
        self.update(|s| {
            s.rtt.add(ms);
            if let Some(st) = stop_ms {
                s.rtt.last_stop_ms = st;
            }
        });
    }

    fn set_focus_pos(&self, p: Option<f32>) {
        self.focus_pos.store(p.unwrap_or(f32::NAN).to_bits(), Ordering::Relaxed);
        self.update(|s| s.focus_position = p);
    }

    fn preset_moving(&self) -> bool {
        self.preset_until.lock().map(|t| Instant::now() < t).unwrap_or(false)
    }
}

/// Handle barato de clonar. Todos los métodos son no bloqueantes y se pueden
/// llamar desde el hilo de la interfaz.
#[derive(Clone)]
pub struct PtzHandle {
    inner: Arc<HandleInner>,
}

struct HandleInner {
    shared: Arc<Shared>,
    cmd_tx: mpsc::Sender<Command>,
}

impl Drop for HandleInner {
    fn drop(&mut self) {
        self.shared.shutdown.store(true, Ordering::SeqCst);
        self.shared.shutdown_notify.notify_waiters();
        self.shared.shutdown_notify.notify_one();
    }
}

impl PtzHandle {
    pub fn connect(rt: &Handle, profile: CameraProfile) -> PtzHandle {
        Self::connect_with(rt, profile, PtzOptions::default(), None)
    }

    pub fn connect_with(rt: &Handle, profile: CameraProfile, opts: PtzOptions, notifier: Option<Notifier>) -> PtzHandle {
        let (cmd_tx, cmd_rx) = mpsc::channel(16);
        let now = Instant::now();
        let shared = Arc::new(Shared {
            opts,
            notifier,
            rt: rt.clone(),
            intent: Mutex::new(Intent {
                velocity: Velocity::ZERO,
                touched: now,
                gen: 0,
                ptz_gen: 0,
                focus_gen: 0,
                stop_pending: false,
                stop_requested_at: None,
                focus: FocusDrive::Stop,
                focus_touched: now,
                focus_stop_pending: false,
                abs_focus: None,
                af_mode: None,
                one_push: false,
            }),
            wake_mover: Notify::new(),
            wake_stopper: Notify::new(),
            wake_aux: Notify::new(),
            shutdown: AtomicBool::new(false),
            shutdown_notify: Notify::new(),
            state: RwLock::new(Arc::new(PtzState { onvif_port: profile.onvif_port, ..Default::default() })),
            session: RwLock::new(None),
            moving: AtomicBool::new(false),
            zooming: AtomicBool::new(false),
            focusing: AtomicBool::new(false),
            move_inflight: AtomicBool::new(false),
            last_motion_end: Mutex::new(None),
            preset_until: Mutex::new(None),
            focus_pos: AtomicU32::new(f32::NAN.to_bits()),
            focus_caps: Mutex::new(FocusCaps::default()),
            stop_done: watch::channel(0).0,
            ptz_positioned_at: Mutex::new(None),
            focus_positioned_at: Mutex::new(None),
            cmd_rx: Arc::new(tokio::sync::Mutex::new(cmd_rx)),
            profile,
        });
        rt.spawn(supervisor(shared.clone()));
        PtzHandle { inner: Arc::new(HandleInner { shared, cmd_tx }) }
    }

    fn sh(&self) -> &Arc<Shared> {
        &self.inner.shared
    }

    pub fn profile(&self) -> &CameraProfile {
        &self.sh().profile
    }

    /// Instantánea del estado (clonar un `Arc`).
    pub fn state(&self) -> Arc<PtzState> {
        self.sh().state.read().clone()
    }

    /// Velocidad deseada (-1..1). Hay que llamarla de forma continua (cada
    /// fotograma de la interfaz) mientras se mantenga el mando: si deja de
    /// llegar durante `PtzOptions::watchdog`, la cámara se para.
    pub fn set_velocity(&self, v: Velocity) {
        let sh = self.sh();
        let p = &sh.profile;
        let o = &sh.opts;
        let v = v.clamped();
        let mut q = Velocity {
            pan: quantize_axis(v.pan, o.deadband, o.quant_steps),
            tilt: quantize_axis(v.tilt, o.deadband, o.quant_steps),
            zoom: quantize_axis(v.zoom, o.deadband, o.quant_steps),
        };
        if p.invert_pan {
            q.pan = -q.pan;
        }
        if p.invert_tilt {
            q.tilt = -q.tilt;
        }
        let mut i = sh.intent.lock();
        i.touched = Instant::now();
        if q.is_zero() {
            let was = !i.velocity.is_zero();
            drop(i);
            if was {
                sh.request_stop(true, false);
            }
            return;
        }
        if q != i.velocity {
            i.velocity = q;
            drop(i);
            if q.zoom != 0.0 {
                sh.zooming.store(true, Ordering::SeqCst);
            }
            sh.wake_mover.notify_one();
        }
    }

    /// Parada inmediata de pan/tilt/zoom (prioridad absoluta).
    pub fn stop(&self) {
        self.sh().request_stop(true, false);
    }

    /// Parada de todo, foco incluido.
    pub fn stop_all(&self) {
        self.sh().request_stop(true, true);
    }

    pub fn focus_drive(&self, d: FocusDrive) {
        let sh = self.sh();
        match d {
            FocusDrive::Stop => sh.request_stop(false, true),
            FocusDrive::Near(s) | FocusDrive::Far(s) => {
                let s = s.clamp(0.0, 1.0);
                let d = if matches!(d, FocusDrive::Near(_)) { FocusDrive::Near(s) } else { FocusDrive::Far(s) };
                let mut i = sh.intent.lock();
                i.focus_touched = Instant::now();
                if i.focus != d {
                    i.focus = d;
                    drop(i);
                    sh.wake_mover.notify_one();
                }
            }
        }
    }

    /// Encola una orden lenta. Falla al instante si no hay conexión o la cola
    /// está llena (nunca se acumulan órdenes viejas).
    pub fn command(&self, c: Command) -> Result<(), CommandError> {
        let sh = self.sh();
        if c == Command::DetectOnvifPort {
            let sh2 = sh.clone();
            sh.rt.spawn(async move {
                let found = crate::discovery::detect_onvif_port(&sh2.profile.host).await;
                match found {
                    Some(p) => sh2.update(|s| s.detected_onvif_port = Some(p)),
                    None => sh2.error(format!("no se encontró ONVIF en {}", sh2.profile.host)),
                }
            });
            return Ok(());
        }
        if sh.session().is_none() {
            return Err(CommandError::NotConnected);
        }
        self.inner.cmd_tx.try_send(c).map_err(|_| CommandError::Busy)
    }

    /// Descarga una instantánea JPEG (URL manual del perfil o GetSnapshotUri).
    pub fn snapshot(&self) -> oneshot::Receiver<Result<Vec<u8>>> {
        let (tx, rx) = oneshot::channel();
        let sh = self.sh().clone();
        self.sh().rt.spawn(async move {
            let r = snapshot(&sh).await;
            let _ = tx.send(r);
        });
        rx
    }

    /// Cierra la conexión (también ocurre al soltar el último clon).
    pub fn shutdown(&self) {
        let sh = self.sh();
        sh.shutdown.store(true, Ordering::SeqCst);
        sh.shutdown_notify.notify_waiters();
        sh.shutdown_notify.notify_one();
    }
}

impl MotionProbe for PtzHandle {
    fn is_moving(&self) -> bool {
        let sh = self.sh();
        sh.moving.load(Ordering::SeqCst) || sh.preset_moving() || !sh.intent.lock().velocity.is_zero()
    }

    fn is_zooming(&self) -> bool {
        let sh = self.sh();
        sh.zooming.load(Ordering::SeqCst) || sh.intent.lock().velocity.zoom != 0.0
    }

    fn last_motion_end(&self) -> Option<Instant> {
        let sh = self.sh();
        let a = *sh.last_motion_end.lock();
        let b = sh.preset_until.lock().filter(|t| *t <= Instant::now());
        match (a, b) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        }
    }
}

impl FocusActuator for PtzHandle {
    fn caps(&self) -> FocusCaps {
        *self.sh().focus_caps.lock()
    }

    fn drive(&self, d: FocusDrive) {
        self.focus_drive(d);
    }

    fn position(&self) -> Option<f32> {
        let p = f32::from_bits(self.sh().focus_pos.load(Ordering::Relaxed));
        (!p.is_nan()).then_some(p)
    }

    fn set_absolute(&self, pos: f32) {
        let sh = self.sh();
        sh.intent.lock().abs_focus = Some(pos.clamp(0.0, 1.0));
        sh.wake_aux.notify_one();
    }

    fn set_camera_af(&self, on: bool) {
        let sh = self.sh();
        sh.intent.lock().af_mode = Some(on);
        sh.wake_aux.notify_one();
    }

    fn trigger_native_one_push(&self) -> bool {
        let sh = self.sh();
        if !sh.focus_caps.lock().native_one_push || sh.session().is_none() {
            return false;
        }
        sh.intent.lock().one_push = true;
        sh.wake_aux.notify_one();
        true
    }
}

/// Detección del puerto ONVIF sin handle (p. ej. desde el diálogo de conexión).
pub fn detect_onvif_port(rt: &Handle, host: &str) -> oneshot::Receiver<Option<u16>> {
    let (tx, rx) = oneshot::channel();
    let host = host.to_string();
    rt.spawn(async move {
        let _ = tx.send(crate::discovery::detect_onvif_port(&host).await);
    });
    rx
}

// ------------------------------------------------------------------ tareas

fn is_transport(e: &anyhow::Error) -> bool {
    e.downcast_ref::<TransportError>().is_some() || e.downcast_ref::<std::io::Error>().is_some()
}

async fn supervisor(sh: Arc<Shared>) {
    let mut attempt: u32 = 0;
    loop {
        if sh.is_shutdown() {
            break;
        }
        sh.update(|s| s.status = ConnStatus::Connecting { attempt });
        match connect_session(&sh).await {
            Ok(sess) => {
                attempt = 0;
                {
                    // Lo que el operador pidió mientras no había conexión ya no vale.
                    let mut i = sh.intent.lock();
                    i.velocity = Velocity::ZERO;
                    i.focus = FocusDrive::Stop;
                    i.abs_focus = None;
                    i.one_push = false;
                }
                // Parada al (re)conectar: si la red cayó con la cámara en marcha y el
                // operador soltó el mando durante el corte, esa parada se perdió. DVRIP
                // y los firmwares que ignoran el Timeout de ONVIF seguirían moviéndose.
                sh.request_stop(true, true);
                *sh.session.write() = Some(sess.clone());
                let tasks = vec![
                    sh.rt.spawn(mover(sh.clone(), sess.clone())),
                    sh.rt.spawn(stopper(sh.clone(), sess.clone())),
                    sh.rt.spawn(slow_worker(sh.clone(), sess.clone())),
                    sh.rt.spawn(aux_worker(sh.clone(), sess.clone())),
                    sh.rt.spawn(keepalive(sh.clone(), sess.clone())),
                ];
                *sess.tasks.lock() = tasks;
                sh.update(|s| s.status = ConnStatus::Connected);
                info!("PTZ conectada: {}", sh.state().active_backend.map(|b| b.label()).unwrap_or("?"));
                while !sess.is_dead() && !sh.is_shutdown() {
                    tokio::select! {
                        _ = tokio::time::sleep(Duration::from_millis(200)) => {}
                        _ = sh.shutdown_notify.notified() => {}
                    }
                }
                *sh.session.write() = None;
                if sh.is_shutdown() {
                    // Última parada de cortesía antes de cerrar.
                    let _ = tokio::time::timeout(Duration::from_millis(800), sess.motion.stop(Lane::Stop)).await;
                }
                for t in sess.tasks.lock().drain(..) {
                    t.abort();
                }
                sh.moving.store(false, Ordering::SeqCst);
                sh.zooming.store(false, Ordering::SeqCst);
                sh.focusing.store(false, Ordering::SeqCst);
                if sh.is_shutdown() {
                    break;
                }
            }
            Err(e) => {
                sh.error(format!("no se pudo conectar con {}: {e:#}", sh.profile.host));
            }
        }
        let wait = Duration::from_secs(1u64 << attempt.min(5)).min(sh.opts.reconnect_max);
        attempt += 1;
        sh.update(|s| s.status = ConnStatus::Reconnecting { attempt, retry_in_ms: wait.as_millis() as u64 });
        tokio::select! {
            _ = tokio::time::sleep(wait) => {}
            _ = sh.shutdown_notify.notified() => {}
        }
    }
    sh.update(|s| s.status = ConnStatus::Closed);
}

impl Shared {
    fn state(&self) -> Arc<PtzState> {
        self.state.read().clone()
    }
}

/// Lo que se lee por ONVIF al conectar.
#[derive(Default)]
struct OnvifInit {
    device: Option<DeviceInfo>,
    has_ptz: bool,
    ptz_caps: PtzCaps,
    presets: Vec<Preset>,
    streams: StreamUrls,
    encoders: Vec<EncoderInfo>,
    focus: FocusInfo,
    profile_token: Option<String>,
}

async fn init_onvif(sh: &Shared, c: &OnvifClient) -> Result<OnvifInit> {
    let p = &sh.profile;
    let lane = Lane::Slow;
    c.sync_clock(lane).await?;
    if let Err(e) = c.discover_services(lane).await {
        debug!("sin XAddrs ({e:#}); uso {}", crate::onvif::DEVICE_PATH);
    }
    let mut out = OnvifInit::default();
    match c.device_info(lane).await {
        Ok(d) => out.device = Some(d),
        Err(e) => sh.error(format!("GetDeviceInformation: {e:#}")),
    }
    let profiles = c.profiles(lane).await?;
    let (main, sub) = pick_profiles(&profiles);
    let ptz_prof = main.filter(|m| m.has_ptz).or_else(|| profiles.iter().find(|x| x.has_ptz)).or(main);
    out.has_ptz = profiles.iter().any(|x| x.has_ptz);
    out.profile_token = ptz_prof.map(|x| x.token.clone());
    *c.ptz_token.write() = out.profile_token.clone();
    let mut vs = main.and_then(|m| m.video_source_token.clone());
    if vs.is_none() {
        vs = c.video_sources(lane).await.ok().and_then(|v| v.into_iter().next());
    }
    *c.video_source.write() = vs.clone();
    out.focus.video_source_token = vs.clone();

    if out.has_ptz {
        out.ptz_caps = c.ptz_caps(lane).await;
        match c.presets(lane).await {
            Ok(ps) => out.presets = ps,
            Err(e) => debug!("GetPresets: {e:#}"),
        }
    }
    // URLs: plantilla manual si la hay; si no, GetStreamUri.
    out.streams.main = rtsp::from_template(p, true);
    out.streams.sub = rtsp::from_template(p, false);
    if out.streams.main.is_none() {
        if let Some(m) = main {
            match c.stream_uri(lane, &m.token).await {
                Ok(u) => out.streams.main = Some(rtsp::from_onvif(&u, p)),
                Err(e) => debug!("GetStreamUri main: {e:#}"),
            }
        }
    }
    if out.streams.sub.is_none() {
        if let Some(s) = sub {
            match c.stream_uri(lane, &s.token).await {
                Ok(u) => out.streams.sub = Some(rtsp::from_onvif(&u, p)),
                Err(e) => debug!("GetStreamUri sub: {e:#}"),
            }
        }
    }
    match c.encoders(lane).await {
        Ok(e) => out.encoders = e,
        Err(e) => debug!("GetVideoEncoderConfigurations: {e:#}"),
    }
    if c.has_imaging() && vs.is_some() {
        match c.probe_imaging(lane).await {
            Ok(f) => {
                out.focus.af_modes = f.af_modes.clone();
                out.focus.once_after_move = f.once_after_move;
                out.focus.absolute_range = f.absolute;
            }
            Err(e) => debug!("Imaging: {e:#}"),
        }
        out.focus.camera_af_on = c.camera_af_mode(lane).await.ok().flatten();
    }
    Ok(out)
}

fn model_looks_jidtech(d: &Option<DeviceInfo>) -> bool {
    let Some(d) = d else { return false };
    let s = format!("{} {}", d.manufacturer, d.model).to_ascii_lowercase();
    ["ipd-", "e2a5", "jidtech", "secuplug", "boavision", "inesun"].iter().any(|k| s.contains(k))
}

fn model_looks_dahua(d: &Option<DeviceInfo>) -> bool {
    let Some(d) = d else { return false };
    let s = d.manufacturer.to_ascii_lowercase();
    ["dahua", "amcrest", "lorex"].iter().any(|k| s.contains(k))
}

async fn connect_session(sh: &Arc<Shared>) -> Result<Arc<Session>> {
    let p = &sh.profile;
    let mut port = p.onvif_port;
    if port == 0 {
        port = crate::discovery::detect_onvif_port(&p.host)
            .await
            .ok_or_else(|| anyhow!("no se encontró el puerto ONVIF"))?;
        sh.update(|s| s.detected_onvif_port = Some(port));
    }
    sh.update(|s| s.onvif_port = port);

    let mut client = OnvifClient::new(&p.host, port, &p.user, &p.pass);
    if matches!(p.backend, PtzBackendKind::Dvrip | PtzBackendKind::FormCgi | PtzBackendKind::DahuaCgi) {
        client.fast_timeout = Duration::from_millis(2000);
    }
    let client = Arc::new(client);
    let onvif_init = init_onvif(sh, &client).await;
    let (onvif, init) = match onvif_init {
        Ok(i) => (Some(client.clone()), i),
        Err(e) => {
            if p.backend == PtzBackendKind::Onvif {
                return Err(e.context("ONVIF"));
            }
            sh.error(format!("ONVIF no disponible: {e:#}"));
            (None, OnvifInit::default())
        }
    };
    let onvif_backend: Option<Arc<OnvifBackend>> = onvif
        .as_ref()
        .map(|c| Arc::new(OnvifBackend { client: c.clone(), deadman_s: sh.opts.deadman_s }));
    let onvif_ptz: Option<Arc<dyn Backend>> = onvif_backend
        .as_ref()
        .filter(|_| init.has_ptz)
        .map(|b| b.clone() as Arc<dyn Backend>);

    let dvrip = || {
        let mut d = DvripBackend::new(&p.host, p.dvrip_port, &p.user, &p.pass);
        d.invert_focus = sh.opts.invert_focus;
        Arc::new(d)
    };
    let http_port = if p.http_port == 0 { 80 } else { p.http_port };
    let probe_t = sh.opts.vendor_probe_timeout;

    let (motion, reason): (Arc<dyn Backend>, String) = match p.backend {
        PtzBackendKind::Onvif => (
            onvif_ptz.clone().ok_or_else(|| anyhow!("la cámara no tiene perfil PTZ ONVIF"))?,
            "elegido en el perfil".into(),
        ),
        PtzBackendKind::Dvrip => {
            let d = dvrip();
            d.probe().await.map_err(|e| e.context("DVRIP"))?;
            (d, "elegido en el perfil".into())
        }
        PtzBackendKind::FormCgi => {
            let f = Arc::new(FormBackend::new(&p.host, http_port, &p.user, &p.pass, &p.form_commands));
            f.probe().await.map_err(|e| e.context("/form/setPTZCfg"))?;
            (f, "elegido en el perfil".into())
        }
        PtzBackendKind::DahuaCgi => {
            let d = Arc::new(DahuaBackend::new(&p.host, http_port, &p.user, &p.pass));
            d.probe().await.map_err(|e| e.context("Dahua ptz.cgi"))?;
            (d, "elegido en el perfil".into())
        }
        PtzBackendKind::Auto => {
            let d = dvrip();
            match tokio::time::timeout(probe_t, d.probe()).await {
                Ok(Ok(())) => (d as Arc<dyn Backend>, format!("DVRIP responde en el puerto {} (más rápido que ONVIF)", p.dvrip_port)),
                other => {
                    let why = match other {
                        Ok(Err(e)) => format!("{e:#}"),
                        _ => "sin respuesta".into(),
                    };
                    debug!("DVRIP no disponible: {why}");
                    let mut chosen: Option<(Arc<dyn Backend>, String)> = None;
                    if model_looks_jidtech(&init.device) {
                        let f = Arc::new(FormBackend::new(&p.host, http_port, &p.user, &p.pass, &p.form_commands));
                        if let Ok(Ok(())) = tokio::time::timeout(probe_t, f.probe()).await {
                            chosen = Some((f, "modelo Jidtech/IPD: /form/setPTZCfg responde".into()));
                        }
                    } else if model_looks_dahua(&init.device) {
                        let dh = Arc::new(DahuaBackend::new(&p.host, http_port, &p.user, &p.pass));
                        if let Ok(Ok(())) = tokio::time::timeout(probe_t, dh.probe()).await {
                            chosen = Some((dh, "Dahua: ptz.cgi responde".into()));
                        }
                    }
                    match chosen {
                        Some(c) => c,
                        None => (
                            onvif_ptz.clone().ok_or_else(|| anyhow!("ningún canal PTZ disponible (ONVIF sin PTZ, DVRIP: {why})"))?,
                            format!("ONVIF (DVRIP: {why})"),
                        ),
                    }
                }
            }
        }
    };

    // Foco: el canal de movimiento si es de fabricante (más rápido); si no,
    // ONVIF Imaging. Posición/AF: ONVIF Imaging o Dahua.
    let onvif_lens: Option<Arc<dyn Backend>> = onvif_backend
        .as_ref()
        .filter(|b| b.client.has_imaging() && b.client.video_source.read().is_some())
        .map(|b| b.clone() as Arc<dyn Backend>);
    let focus_drive: Option<Arc<dyn Backend>> = if motion.kind() != ActiveBackend::Onvif && motion.focus_caps().continuous {
        Some(motion.clone())
    } else {
        onvif_lens.clone().filter(|l| l.focus_caps().continuous)
    };
    let lens: Option<Arc<dyn Backend>> = if motion.kind() == ActiveBackend::DahuaCgi {
        Some(motion.clone())
    } else {
        onvif_lens.clone()
    };
    let lens_caps = lens.as_ref().map(|l| l.focus_caps()).unwrap_or_default();
    let caps = FocusCaps {
        continuous: focus_drive.is_some(),
        absolute: lens_caps.absolute,
        camera_af: lens_caps.camera_af,
        native_one_push: lens_caps.native_one_push,
    };
    *sh.focus_caps.lock() = caps;
    let slow = onvif_ptz.clone().unwrap_or_else(|| motion.clone());

    // Conexiones calientes antes de la primera pulsación.
    let (a, b) = tokio::join!(motion.warm(Lane::Move), motion.warm(Lane::Stop));
    if let Err(e) = a.and(b) {
        bail!("no se pudo abrir el canal de control: {e:#}");
    }

    let kind = motion.kind();
    let focus_via = focus_drive.as_ref().map(|f| f.kind());
    let mut ptz_caps = init.ptz_caps;
    if !init.has_ptz {
        ptz_caps = PtzCaps { continuous: true, absolute: false, home: false, presets: kind != ActiveBackend::FormCgi };
    }
    info!("canal PTZ: {} ({reason})", kind.label());
    sh.update(|s| {
        s.active_backend = Some(kind);
        s.backend_reason = reason;
        s.device = init.device;
        s.ptz_caps = ptz_caps;
        s.focus_caps = caps;
        s.focus = init.focus;
        s.focus.drive_via = focus_via;
        s.profile_token = init.profile_token;
        s.presets = init.presets;
        s.streams = if onvif.is_some() {
            init.streams
        } else {
            StreamUrls { main: rtsp::from_template(p, true), sub: rtsp::from_template(p, false) }
        };
        s.encoders = init.encoders;
    });
    Ok(Arc::new(Session {
        motion,
        focus_drive,
        lens,
        slow,
        onvif,
        dead: AtomicBool::new(false),
        tasks: Mutex::new(Vec::new()),
    }))
}

enum Action {
    Move(Velocity),
    Focus(FocusDrive),
}

async fn mover(sh: Arc<Shared>, sess: Arc<Session>) {
    let backend = sess.motion.clone();
    let refresh = backend.refresh_interval();
    let exclusive = backend.exclusive_motion();
    let o = sh.opts.clone();
    let mut sent = Velocity::ZERO;
    let mut focus_sent = FocusDrive::Stop;
    // Centinela: la primera vuelta espera siempre a que salga la parada de
    // (re)conexión, para que ningún arranque la adelante por la otra conexión.
    let (mut seen_ptz_gen, mut seen_focus_gen) = (u64::MAX, u64::MAX);
    let mut last_send = Instant::now();
    let mut errors = 0u32;
    let mut stop_done = sh.stop_done.subscribe();
    loop {
        if sess.is_dead() {
            return;
        }
        let (want, ptz_gen, touched, fwant, focus_gen, ftouched) = {
            let i = sh.intent.lock();
            (i.velocity, i.ptz_gen, i.touched, i.focus, i.focus_gen, i.focus_touched)
        };
        // Tras una parada, no arrancar hasta que la parada haya salido: así
        // un arranque nunca adelanta a su parada por la otra conexión.
        let max_gen = ptz_gen.max(focus_gen);
        if ptz_gen != seen_ptz_gen || focus_gen != seen_focus_gen {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
            while *stop_done.borrow_and_update() < max_gen {
                tokio::select! {
                    r = stop_done.changed() => if r.is_err() { return },
                    _ = tokio::time::sleep_until(deadline) => break,
                }
            }
            if ptz_gen != seen_ptz_gen {
                sent = Velocity::ZERO;
                seen_ptz_gen = ptz_gen;
            }
            if focus_gen != seen_focus_gen {
                focus_sent = FocusDrive::Stop;
                seen_focus_gen = focus_gen;
            }
        }
        if !want.is_zero() && touched.elapsed() > o.watchdog {
            warn!("vigilante: la interfaz dejó de refrescar la velocidad; parada");
            sh.request_stop(true, false);
            continue;
        }
        if fwant != FocusDrive::Stop && ftouched.elapsed() > o.focus_watchdog {
            warn!("vigilante: foco continuo demasiado largo; parada");
            sh.request_stop(false, true);
            continue;
        }
        let zoom_active = want.zoom != 0.0 || sent.zoom != 0.0;
        let motion_active = !want.is_zero() || !sent.is_zero();
        // Nunca foco durante un zoom (en XM una orden de foco cancela el zoom).
        if focus_sent != FocusDrive::Stop && (zoom_active || (exclusive && motion_active)) {
            debug!("movimiento en curso: se para el foco");
            sh.request_stop(false, true);
            continue;
        }
        let refresh_due = refresh.map(|r| last_send.elapsed() >= r).unwrap_or(false);
        let action = if !want.is_zero() && (want != sent || refresh_due) {
            Some(Action::Move(want))
        } else if fwant != FocusDrive::Stop
            && fwant != focus_sent
            && !zoom_active
            && !(exclusive && motion_active)
            && sess.focus_drive.is_some()
        {
            Some(Action::Focus(fwant))
        } else {
            None
        };
        match action {
            Some(Action::Move(v)) => {
                sh.move_inflight.store(true, Ordering::SeqCst);
                // La cámara puede empezar a moverse aunque la respuesta llegue tarde.
                sh.moving.store(true, Ordering::SeqCst);
                if v.zoom != 0.0 {
                    sh.zooming.store(true, Ordering::SeqCst);
                }
                let t0 = Instant::now();
                let r = backend.continuous(Lane::Move, v).await;
                sh.move_inflight.store(false, Ordering::SeqCst);
                let rtt = t0.elapsed().as_secs_f32() * 1000.0;
                let stale = sh.intent.lock().ptz_gen != ptz_gen;
                match r {
                    Ok(()) => {
                        errors = 0;
                        last_send = Instant::now();
                        sh.record_rtt(rtt, None);
                        if !stale {
                            sent = v;
                            sh.set_motion_flags(v);
                        }
                    }
                    Err(e) => {
                        errors += 1;
                        sh.error(format!("movimiento: {e:#}"));
                        if is_transport(&e) && errors >= 3 {
                            sess.fail("el canal de movimiento no responde");
                            return;
                        }
                        last_send = Instant::now();
                        if !is_transport(&e) {
                            // La cámara rechazó la orden: no martillearla con la misma.
                            sent = v;
                        }
                        // Con un fallo de transporte (conexión inactiva cerrada por la
                        // cámara) `sent` no cambia y la orden se reintenta.
                        tokio::time::sleep(Duration::from_millis(150)).await;
                    }
                }
            }
            Some(Action::Focus(d)) => {
                let Some(fb) = sess.focus_drive.clone() else { continue };
                let speed = match d {
                    FocusDrive::Near(s) => -s.max(0.05),
                    FocusDrive::Far(s) => s.max(0.05),
                    FocusDrive::Stop => 0.0,
                };
                sh.move_inflight.store(true, Ordering::SeqCst);
                let t0 = Instant::now();
                let r = fb.focus_move(Lane::Move, speed).await;
                sh.move_inflight.store(false, Ordering::SeqCst);
                let stale = sh.intent.lock().focus_gen != focus_gen;
                match r {
                    Ok(()) => {
                        sh.record_rtt(t0.elapsed().as_secs_f32() * 1000.0, None);
                        if !stale {
                            focus_sent = d;
                            sh.set_focusing(true);
                        }
                    }
                    Err(e) => {
                        sh.error(format!("foco: {e:#}"));
                        focus_sent = d;
                        tokio::time::sleep(Duration::from_millis(150)).await;
                    }
                }
            }
            None => {
                let now = Instant::now();
                let mut deadline = now + Duration::from_secs(1);
                if !want.is_zero() {
                    deadline = deadline.min(touched + o.watchdog + Duration::from_millis(5));
                    if let Some(r) = refresh {
                        deadline = deadline.min(last_send + r);
                    }
                }
                if fwant != FocusDrive::Stop {
                    deadline = deadline.min(ftouched + o.focus_watchdog + Duration::from_millis(5));
                }
                tokio::select! {
                    _ = sh.wake_mover.notified() => {}
                    _ = tokio::time::sleep_until(deadline.into()) => {}
                }
            }
        }
    }
}

async fn stopper(sh: Arc<Shared>, sess: Arc<Session>) {
    let o = sh.opts.clone();
    let mut rearm = false;
    loop {
        if !rearm {
            sh.wake_stopper.notified().await;
        }
        rearm = false;
        if sess.is_dead() {
            return;
        }
        let (gen, do_ptz, do_focus, requested_at) = {
            let mut i = sh.intent.lock();
            let r = (i.gen, i.stop_pending, i.focus_stop_pending, i.stop_requested_at.take());
            i.stop_pending = false;
            i.focus_stop_pending = false;
            r
        };
        if !do_ptz && !do_focus {
            continue;
        }
        let t_req = Instant::now();
        if do_ptz {
            let t0 = Instant::now();
            match sess.motion.stop(Lane::Stop).await {
                Ok(()) => {
                    let since_req = requested_at.map(|t| t.elapsed().as_secs_f32() * 1000.0);
                    sh.record_rtt(t0.elapsed().as_secs_f32() * 1000.0, since_req);
                }
                Err(e) => {
                    sh.error(format!("parada: {e:#}"));
                    if is_transport(&e) {
                        sess.fail("el canal de parada no responde");
                    }
                }
            }
            sh.set_motion_flags(Velocity::ZERO);
        }
        if do_focus {
            if let Some(fb) = &sess.focus_drive {
                if let Err(e) = fb.focus_stop(Lane::Stop).await {
                    sh.error(format!("parada de foco: {e:#}"));
                }
            }
            sh.set_focusing(false);
        }
        sh.stop_done.send_replace(gen);

        // Segunda parada: cubre un arranque que salió antes que la parada
        // por la otra conexión y llegó después.
        let t_first = Instant::now();
        tokio::select! {
            _ = tokio::time::sleep(o.second_stop_after) => {}
            _ = sh.wake_stopper.notified() => { rearm = true; continue; }
        }
        while sh.move_inflight.load(Ordering::SeqCst) && t_first.elapsed() < o.second_stop_max {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let after = |m: &Mutex<Option<Instant>>| m.lock().is_some_and(|t| t >= t_req);
        let (still_ptz, still_focus) = {
            let i = sh.intent.lock();
            (
                do_ptz && i.ptz_gen == gen && i.velocity.is_zero() && !after(&sh.ptz_positioned_at),
                do_focus && i.focus_gen == gen && i.focus == FocusDrive::Stop && !after(&sh.focus_positioned_at),
            )
        };
        if still_ptz {
            if let Err(e) = sess.motion.stop(Lane::Stop).await {
                debug!("segunda parada: {e:#}");
            }
        }
        if still_focus {
            if let Some(fb) = &sess.focus_drive {
                let _ = fb.focus_stop(Lane::Stop).await;
            }
        }
    }
}

async fn slow_worker(sh: Arc<Shared>, sess: Arc<Session>) {
    let rx = sh.cmd_rx.clone();
    let mut rx = rx.lock().await;
    let mut queue: VecDeque<Command> = VecDeque::new();
    loop {
        if sess.is_dead() {
            return;
        }
        if queue.is_empty() {
            match rx.recv().await {
                Some(c) => queue.push_back(c),
                None => return,
            }
        }
        while let Ok(c) = rx.try_recv() {
            queue.push_back(c);
        }
        let Some(c) = queue.pop_front() else { continue };
        if c.is_positioning() && queue.iter().any(Command::is_positioning) {
            debug!("{c:?} sustituida por una orden más reciente");
            continue;
        }
        if let Err(e) = run_command(&sh, &sess, c.clone()).await {
            sh.error(format!("{c:?}: {e:#}"));
            if is_transport(&e) && sess.onvif.is_none() {
                sess.fail("el canal lento no responde");
            }
        }
    }
}

async fn run_command(sh: &Arc<Shared>, sess: &Arc<Session>, c: Command) -> Result<()> {
    let positioned = c.is_positioning();
    if positioned {
        let now = Instant::now();
        *sh.ptz_positioned_at.lock() = Some(now);
        // Se considera movimiento desde que sale la orden.
        *sh.preset_until.lock() = Some(now + sh.opts.preset_motion);
        sh.update(|s| s.moving = true);
    }
    let r = run_command_inner(sh, sess, c).await;
    if positioned {
        if r.is_err() {
            *sh.preset_until.lock() = None;
            let moving = sh.moving.load(Ordering::SeqCst);
            sh.update(|s| s.moving = moving);
        } else {
            let until = Instant::now() + sh.opts.preset_motion;
            *sh.preset_until.lock() = Some(until);
            let sh2 = sh.clone();
            sh.rt.spawn(async move {
                tokio::time::sleep_until(until.into()).await;
                if *sh2.preset_until.lock() == Some(until) {
                    let moving = sh2.moving.load(Ordering::SeqCst);
                    sh2.update(|s| {
                        s.moving = moving;
                        s.last_motion_end = Some(until);
                    });
                }
            });
        }
    }
    r
}

async fn run_command_inner(sh: &Arc<Shared>, sess: &Arc<Session>, c: Command) -> Result<()> {
    let lane = Lane::Slow;
    match c {
        Command::GotoPreset(t) => sess.slow.goto_preset(lane, &t).await?,
        Command::SetPreset { token, name } => {
            let t = sess.slow.set_preset(lane, token.as_deref().unwrap_or(""), &name).await?;
            debug!("preset guardado: {t}");
            refresh_presets(sh, sess).await;
        }
        Command::RemovePreset(t) => {
            sess.slow.remove_preset(lane, &t).await?;
            refresh_presets(sh, sess).await;
        }
        Command::RefreshPresets => refresh_presets(sh, sess).await,
        Command::Home => sess.slow.home(lane).await?,
        Command::Center => onvif(sess)?.absolute_move(lane, 0.0, 0.0, 0.0).await?,
        Command::AbsoluteMove { pan, tilt, zoom } => onvif(sess)?.absolute_move(lane, pan, tilt, zoom).await?,
        Command::RefreshInfo => {
            let c = onvif(sess)?;
            let info = init_onvif(sh, c).await?;
            sh.update(|s| {
                s.device = info.device;
                s.presets = info.presets;
                s.streams = info.streams;
                s.encoders = info.encoders;
            });
        }
        Command::SetEncoder { token, gov_length, fps } => {
            let c = onvif(sess)?;
            let back = c.set_encoder(lane, &token, gov_length, fps).await?;
            let mut msg = format!("codificador {token}: GOP {:?}, {:?} fps", back.gov_length, back.fps);
            let mismatch = gov_length.is_some_and(|g| back.gov_length != Some(g)) || fps.is_some_and(|f| back.fps != Some(f));
            if mismatch {
                msg.push_str(" (la cámara no aplicó todo lo pedido)");
            }
            let encs = c.encoders(lane).await.unwrap_or_default();
            sh.update(|s| {
                s.encoder_result = Some(msg);
                if !encs.is_empty() {
                    s.encoders = encs;
                }
            });
        }
        Command::DetectOnvifPort => {}
    }
    Ok(())
}

fn onvif(sess: &Session) -> Result<&OnvifClient> {
    sess.onvif.as_deref().ok_or_else(|| anyhow!("esta orden necesita ONVIF"))
}

async fn refresh_presets(sh: &Shared, sess: &Session) {
    if let Some(c) = &sess.onvif {
        match c.presets(Lane::Slow).await {
            Ok(ps) => sh.update(|s| s.presets = ps),
            Err(e) => sh.error(format!("GetPresets: {e:#}")),
        }
    }
}

async fn aux_worker(sh: Arc<Shared>, sess: Arc<Session>) {
    let mut poll_until: Option<Instant> = None;
    loop {
        if sess.is_dead() {
            return;
        }
        let (abs, af, one) = {
            let mut i = sh.intent.lock();
            (i.abs_focus.take(), i.af_mode.take(), std::mem::take(&mut i.one_push))
        };
        let lens = sess.lens.clone();
        if abs.is_some() || one || af.is_some() {
            // Una parada de foco pendiente va por otra conexión: si llegara
            // después de esta orden, la anularía. Se espera a que haya salido.
            let want = sh.intent.lock().focus_gen;
            let mut done = sh.stop_done.subscribe();
            let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
            while *done.borrow_and_update() < want {
                tokio::select! {
                    r = done.changed() => if r.is_err() { break },
                    _ = tokio::time::sleep_until(deadline) => break,
                }
            }
            *sh.focus_positioned_at.lock() = Some(Instant::now());
        }
        if abs.is_some() || one {
            // Nunca foco durante un zoom.
            let t0 = Instant::now();
            while sh.zooming.load(Ordering::SeqCst) && t0.elapsed() < Duration::from_secs(10) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
        if let Some(on) = af {
            match &lens {
                Some(l) => match l.set_camera_af(Lane::Aux, on).await {
                    Ok(()) => sh.update(|s| s.focus.camera_af_on = Some(on)),
                    Err(e) => sh.error(format!("modo AF: {e:#}")),
                },
                None => sh.error("la cámara no permite cambiar el modo AF"),
            }
        }
        if let Some(p) = abs {
            match &lens {
                Some(l) => match l.focus_absolute(Lane::Aux, p).await {
                    Ok(()) => poll_until = Some(Instant::now() + Duration::from_secs(2)),
                    Err(e) => sh.error(format!("foco absoluto: {e:#}")),
                },
                None => sh.error("la cámara no admite foco absoluto"),
            }
        }
        if one {
            if let Some(l) = &lens {
                sh.set_focusing(true);
                if let Err(e) = l.one_push(Lane::Aux).await {
                    sh.error(format!("AF de un toque: {e:#}"));
                }
                sh.set_focusing(false);
                poll_until = Some(Instant::now() + Duration::from_secs(1));
            }
        }
        let can_read = lens.as_ref().map(|l| l.focus_caps().absolute).unwrap_or(false);
        let active = sh.focusing.load(Ordering::SeqCst) || poll_until.is_some_and(|t| Instant::now() < t);
        if can_read && active {
            if let Some(l) = &lens {
                match l.focus_status(Lane::Aux).await {
                    Ok(st) => {
                        if st.position.is_some() {
                            sh.set_focus_pos(st.position);
                        }
                    }
                    Err(e) => debug!("estado de foco: {e:#}"),
                }
            }
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_millis(200)) => {}
                _ = sh.wake_aux.notified() => {}
            }
            if !sh.focusing.load(Ordering::SeqCst) && poll_until.is_none() {
                poll_until = Some(Instant::now() + Duration::from_millis(600));
            }
        } else {
            poll_until = None;
            sh.wake_aux.notified().await;
        }
    }
}

async fn keepalive(sh: Arc<Shared>, sess: Arc<Session>) {
    let mut failures = 0u32;
    loop {
        tokio::time::sleep(sh.opts.keepalive_every).await;
        if sess.is_dead() {
            return;
        }
        // Con el mando en uso no se toca ningún carril: un keepalive en
        // vuelo retrasaría una parada una ida y vuelta.
        let busy = sh.moving.load(Ordering::SeqCst)
            || sh.focusing.load(Ordering::SeqCst)
            || sh.move_inflight.load(Ordering::SeqCst)
            || !sh.intent.lock().velocity.is_zero();
        if busy {
            continue;
        }
        let mut ok = true;
        for lane in [Lane::Move, Lane::Stop] {
            if let Err(e) = sess.motion.warm(lane).await {
                debug!("keepalive {lane:?}: {e:#}");
                ok = false;
            }
        }
        if ok {
            failures = 0;
        } else {
            failures += 1;
            if failures >= 3 {
                sess.fail("la cámara no responde al keepalive");
                return;
            }
        }
    }
}

async fn snapshot(sh: &Shared) -> Result<Vec<u8>> {
    let p = &sh.profile;
    let t = Duration::from_secs(10);
    if !p.snap_url.trim().is_empty() {
        let url = p
            .snap_url
            .trim()
            .replace("{user}", &crate::util::url_encode(&p.user))
            .replace("{pass}", &crate::util::url_encode(&p.pass));
        return crate::onvif::http_get_auth(&url, None, &p.user, &p.pass, t).await;
    }
    let sess = sh.session().ok_or_else(|| anyhow!("sin conexión"))?;
    let c = sess.onvif.as_ref().ok_or_else(|| anyhow!("sin ONVIF ni URL de instantánea"))?;
    let token = sh.state().profile_token.clone().ok_or_else(|| anyhow!("sin perfil de medios"))?;
    let uri = c.snapshot_uri(Lane::Aux, &token).await?;
    c.http_get(&uri, t).await
}
