//! Estado de la aplicación y bucle de cada fotograma. El orden importa para
//! la latencia: primero se construye la interfaz (que es donde se detectan
//! las pulsaciones) y al final, en el mismo fotograma, se envía la velocidad.

use crate::config_glue::{sync_active, template_for, ProfileForm};
use crate::input::{self, FocusAction, FocusHold, HoldTracker, MotionSources, PtzAction, WheelZoom};
use crate::lagtest::{LagCmd, LagResult, LagTest};
use crate::logbuf;
use crate::prefs::{PresentPref, UiPrefs};
use crate::selftest::{self, SelfTest};
use crate::session::{drop_in_background, Session};
use crate::util;
use crate::video_view::VideoGpu;
use camdalf_core::{AppConfig, CameraProfile, FrameSlot, ObsSettings, Velocity, VideoFrame};
use camdalf_focus::{Calibration, Dir, FocusStatus, PeakingConfig, PeakingMask};
use camdalf_obs::{ObsEvent, ObsHandle, ObsSnapshot};
use camdalf_ptz::{Command, PtzState};
use camdalf_video::{DecodeCaps, ObsOutput, ObsOutputConfig, ObsOutputStatus, VideoStats};
use eframe::egui_wgpu::{self, wgpu};
use egui::Key;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant, SystemTime};
use tokio::runtime::Handle;
use tracing::Level;

pub struct AppOptions {
    pub config_path: PathBuf,
    /// `--selftest N`: segundos de prueba automática.
    pub selftest: Option<f32>,
    pub selftest_lag_runs: u32,
    /// Fuerza el modo de presentación (si no, el de las preferencias).
    pub present: Option<PresentPref>,
    pub exit_code: Arc<AtomicI32>,
    /// Sin PipeWire, OBS ni mando (capturas de pantalla y pruebas).
    pub no_outputs: bool,
}

impl AppOptions {
    pub fn new(config_path: PathBuf) -> Self {
        AppOptions {
            config_path,
            selftest: None,
            selftest_lag_runs: 3,
            present: None,
            exit_code: Arc::new(AtomicI32::new(0)),
            no_outputs: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Control,
    Enfoque,
    Conexion,
    Obs,
    Diagnostico,
}

impl Tab {
    pub const ALL: [Tab; 5] = [Tab::Control, Tab::Enfoque, Tab::Conexion, Tab::Obs, Tab::Diagnostico];
    pub fn label(self) -> &'static str {
        match self {
            Tab::Control => "Control",
            Tab::Enfoque => "Enfoque",
            Tab::Conexion => "Conexión",
            Tab::Obs => "OBS",
            Tab::Diagnostico => "Diagnóstico",
        }
    }
}

/// Lo que los controles en pantalla piden en este fotograma.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct FrameInput {
    pub pad: (f32, f32),
    pub zoom: f32,
    pub focus: Option<Dir>,
    pub drag: (f32, f32),
    pub wheel_dy: f32,
    pub stop: bool,
}

/// Resultados de tareas en segundo plano.
pub(crate) enum BgMsg {
    Snapshot(Result<PathBuf, String>),
    DecodeCaps(DecodeCaps),
    OnvifPort { host: String, port: Option<u16> },
}

pub fn choose_present(pref: PresentPref, supported: &[wgpu::PresentMode]) -> wgpu::PresentMode {
    match pref {
        PresentPref::Fifo => wgpu::PresentMode::Fifo,
        PresentPref::Auto | PresentPref::Mailbox => {
            if supported.contains(&wgpu::PresentMode::Mailbox) {
                wgpu::PresentMode::Mailbox
            } else {
                // Fifo es el único modo que toda superficie garantiza.
                wgpu::PresentMode::Fifo
            }
        }
    }
}

pub struct CamdalfApp {
    pub(crate) rt: Handle,
    pub(crate) ctx: egui::Context,
    pub(crate) opts: AppOptions,
    pub(crate) cfg: AppConfig,
    cfg_dirty: Option<Instant>,
    pub(crate) prefs: UiPrefs,
    prefs_dirty: Option<Instant>,
    pub(crate) slot: Arc<FrameSlot>,
    pub(crate) session: Session,
    notifier: Arc<dyn Fn() + Send + Sync>,
    pub(crate) obs: ObsHandle,
    pub(crate) obs_out: Option<ObsOutput>,
    pub(crate) obs_out_status: Option<ObsOutputStatus>,
    pub(crate) obs_snap: Arc<ObsSnapshot>,
    pub(crate) obs_form: ObsSettings,
    pub(crate) decode_caps: Option<DecodeCaps>,
    bg_tx: mpsc::Sender<BgMsg>,
    bg_rx: mpsc::Receiver<BgMsg>,
    // Instantáneas de este fotograma.
    pub(crate) ptz_state: Arc<PtzState>,
    pub(crate) vstats: Option<VideoStats>,
    pub(crate) focus_status: Option<FocusStatus>,
    pub(crate) latest: Option<Arc<VideoFrame>>,
    pub(crate) peaking_mask: Option<Arc<PeakingMask>>,
    // Entrada.
    hold: HoldTracker,
    focus_hold: FocusHold,
    pub(crate) wheel: WheelZoom,
    was_focused: bool,
    pub(crate) joystick: Option<(egui::Pos2, egui::Pos2)>,
    // Interfaz.
    pub(crate) tab: Tab,
    /// Desplazamiento pedido para el panel lateral (capturas de prueba).
    pub(crate) side_scroll: Option<f32>,
    pub(crate) clean: bool,
    pub(crate) help_open: bool,
    pub(crate) form: ProfileForm,
    pub(crate) form_template: Option<usize>,
    pub(crate) show_pass: bool,
    pub(crate) obs_show_pass: bool,
    pub(crate) selected_saved: Option<usize>,
    pub(crate) selected_preset: Option<usize>,
    pub(crate) preset_name: String,
    pub(crate) detect_pending: bool,
    pub(crate) snapshot_pending: bool,
    pub(crate) lagtest: LagTest,
    pub(crate) lag_history: Vec<LagResult>,
    selftest: Option<SelfTest>,
    pub(crate) present_mode: Option<wgpu::PresentMode>,
    pub(crate) present_supported: Vec<wgpu::PresentMode>,
    present_probed: bool,
    pub(crate) gpu_ok: bool,
    pub(crate) frames_shown: u64,
    shown_times: VecDeque<Instant>,
    last_shown_seq: Option<u64>,
    pub(crate) presented_fps: f32,
    pub(crate) sharp_hist: VecDeque<(Instant, f32)>,
    pub(crate) last_calibration: Option<Calibration>,
    pub(crate) status_msg: Option<(Instant, String, bool)>,
    /// Último texto de estado del vídeo (para registrar el detalle una vez).
    last_video_text: String,
    #[cfg(feature = "gamepad")]
    pub(crate) gamepad: Option<crate::gamepad::Gamepad>,
    pub(crate) pad_state_name: Option<String>,
    pub(crate) pad_error: Option<String>,
}

pub(crate) fn speed_of(cfg: &AppConfig) -> f32 {
    cfg.speed.unwrap_or(0.5).clamp(0.05, 1.0)
}

impl CamdalfApp {
    pub fn new(cc: &eframe::CreationContext<'_>, rt: Handle, opts: AppOptions) -> CamdalfApp {
        let ctx = cc.egui_ctx.clone();
        crate::ui::theme::apply(&ctx);
        let gpu_ok = match cc.wgpu_render_state.as_ref() {
            Some(rs) => {
                VideoGpu::install(rs);
                tracing::info!(
                    "wgpu: {} ({:?}), formato {:?}",
                    rs.adapter.get_info().name,
                    rs.adapter.get_info().backend,
                    rs.target_format
                );
                true
            }
            None => {
                tracing::error!("sin wgpu: no se puede dibujar el vídeo");
                false
            }
        };
        let cfg = AppConfig::load_from(&opts.config_path);
        let prefs = UiPrefs::load_from(&UiPrefs::path_for(&opts.config_path));
        let slot = FrameSlot::new();
        let rctx = ctx.clone();
        let notifier: Arc<dyn Fn() + Send + Sync> = Arc::new(move || rctx.request_repaint());
        let profile = cfg.active();
        let session = Session::start(&rt, profile.clone(), slot.clone(), notifier.clone());
        let obs_settings = if opts.no_outputs { ObsSettings { enabled: false, ..cfg.obs.clone() } } else { cfg.obs.clone() };
        let obs = ObsHandle::start(&rt, obs_settings, Some(notifier.clone()));
        let obs_out = (cfg.obs.pipewire_camera && !opts.no_outputs).then(|| ObsOutput::start(slot.clone(), ObsOutputConfig::default()));
        let (bg_tx, bg_rx) = mpsc::channel();
        {
            let tx = bg_tx.clone();
            let n = notifier.clone();
            rt.spawn_blocking(move || {
                let caps = camdalf_video::cached_caps().clone();
                tracing::info!("decodificadores: {}", caps.summary());
                let _ = tx.send(BgMsg::DecodeCaps(caps));
                n();
            });
        }
        #[cfg(feature = "gamepad")]
        let gamepad = (!opts.no_outputs).then(|| crate::gamepad::Gamepad::start(notifier.clone()));
        let selftest = opts.selftest.map(|s| SelfTest::new(s, opts.selftest_lag_runs));
        let form = ProfileForm::from_profile(&profile);
        let form_template = template_for(&form.rtsp_main, &form.rtsp_sub);
        CamdalfApp {
            rt,
            ctx,
            obs_form: cfg.obs.clone(),
            cfg,
            cfg_dirty: None,
            prefs,
            prefs_dirty: None,
            slot,
            session,
            notifier,
            obs,
            obs_out,
            obs_out_status: None,
            obs_snap: Arc::new(ObsSnapshot::default()),
            decode_caps: None,
            bg_tx,
            bg_rx,
            ptz_state: Arc::new(PtzState::default()),
            vstats: None,
            focus_status: None,
            latest: None,
            peaking_mask: None,
            hold: HoldTracker::default(),
            focus_hold: FocusHold::default(),
            wheel: WheelZoom::default(),
            was_focused: true,
            joystick: None,
            tab: Tab::Control,
            side_scroll: None,
            clean: false,
            help_open: false,
            form,
            form_template,
            show_pass: false,
            obs_show_pass: false,
            selected_saved: None,
            selected_preset: None,
            preset_name: String::new(),
            detect_pending: false,
            snapshot_pending: false,
            lagtest: LagTest::default(),
            lag_history: Vec::new(),
            selftest,
            present_mode: None,
            present_supported: Vec::new(),
            present_probed: false,
            gpu_ok,
            frames_shown: 0,
            shown_times: VecDeque::new(),
            last_shown_seq: None,
            presented_fps: 0.0,
            sharp_hist: VecDeque::new(),
            last_calibration: None,
            status_msg: None,
            last_video_text: String::new(),
            #[cfg(feature = "gamepad")]
            gamepad,
            pad_state_name: None,
            pad_error: None,
            opts,
        }
    }

    // ------------------------------------------------------------ utilidades

    pub(crate) fn msg(&mut self, text: impl Into<String>) {
        let t = text.into();
        tracing::info!("{t}");
        logbuf::global().push(Level::INFO, "camdalf", t.clone());
        self.status_msg = Some((Instant::now(), t, false));
    }

    pub(crate) fn err(&mut self, text: impl Into<String>) {
        let t = text.into();
        tracing::warn!("{t}");
        self.status_msg = Some((Instant::now(), t, true));
    }

    pub(crate) fn mark_cfg_dirty(&mut self) {
        self.cfg_dirty = Some(Instant::now());
    }

    pub(crate) fn mark_prefs_dirty(&mut self) {
        self.prefs_dirty = Some(Instant::now());
    }

    pub(crate) fn speed(&self) -> f32 {
        speed_of(&self.cfg)
    }

    pub(crate) fn ptz_command(&mut self, c: Command, what: &str) {
        match self.session.ptz.command(c) {
            Ok(()) => self.msg(what.to_string()),
            Err(e) => self.err(format!("{what}: {e}")),
        }
    }

    pub(crate) fn goto_preset_index(&mut self, i: usize) {
        let Some(p) = self.ptz_state.presets.get(i).cloned() else {
            self.err(format!("No hay preset {} en la lista", i + 1));
            return;
        };
        self.selected_preset = Some(i);
        let label = if p.name.is_empty() { p.token.clone() } else { p.name.clone() };
        self.ptz_command(Command::GotoPreset(p.token), &format!("Preset {} · {label}", i + 1));
    }

    /// Parar absolutamente todo: PTZ, foco, pasada de AF y prueba de retardo.
    pub(crate) fn stop_everything(&mut self) {
        self.session.ptz.stop_all();
        self.hold.reset();
        self.focus_hold.reset();
        self.wheel.cancel();
        if let Some(e) = self.session.focus() {
            e.release();
            e.abort();
        }
        if self.lagtest.running() {
            self.lagtest.cancel();
        }
    }

    /// Cambia de cámara: desmonta la sesión anterior y arranca otra.
    pub(crate) fn connect_profile(&mut self, p: CameraProfile) {
        self.stop_everything();
        let new = Session::start(&self.rt, p.clone(), self.slot.clone(), self.notifier.clone());
        let old = std::mem::replace(&mut self.session, new);
        old.shutdown();
        self.ptz_state = Arc::new(PtzState::default());
        self.selected_preset = None;
        self.sharp_hist.clear();
        self.last_shown_seq = None;
        self.cfg.last = Some(p.clone());
        self.form = ProfileForm::from_profile(&p);
        self.form_template = template_for(&self.form.rtsp_main, &self.form.rtsp_sub);
        self.mark_cfg_dirty();
        self.msg(format!("Conectando con {} ({})…", p.name, p.host));
    }

    pub(crate) fn set_pipewire_output(&mut self, on: bool) {
        self.cfg.obs.pipewire_camera = on;
        self.obs_form.pipewire_camera = on;
        self.mark_cfg_dirty();
        if on && self.obs_out.is_none() {
            self.obs_out = Some(ObsOutput::start(self.slot.clone(), ObsOutputConfig::default()));
            self.msg("Salida de cámara PipeWire activada");
        } else if !on {
            if let Some(o) = self.obs_out.take() {
                o.stop();
                drop_in_background(o);
                self.msg("Salida de cámara PipeWire desactivada");
            }
        }
    }

    pub(crate) fn apply_obs_settings(&mut self) {
        let mut s = self.obs_form.clone();
        s.pipewire_camera = self.cfg.obs.pipewire_camera;
        self.cfg.obs = s.clone();
        if !self.opts.no_outputs {
            self.obs.update_settings(s);
        }
        self.mark_cfg_dirty();
    }

    pub(crate) fn detect_onvif(&mut self) {
        let host = self.form.host.trim().to_string();
        if host.is_empty() {
            self.err("Escribe primero la IP de la cámara");
            return;
        }
        self.detect_pending = true;
        let rx = camdalf_ptz::detect_onvif_port(&self.rt, &host);
        let tx = self.bg_tx.clone();
        let n = self.notifier.clone();
        self.rt.spawn(async move {
            let port = rx.await.ok().flatten();
            let _ = tx.send(BgMsg::OnvifPort { host, port });
            n();
        });
        self.msg("Buscando el puerto ONVIF…");
    }

    /// Instantánea: primero la de la cámara (resolución completa), si no el fotograma actual.
    pub(crate) fn take_snapshot(&mut self) {
        if self.snapshot_pending {
            return;
        }
        self.snapshot_pending = true;
        let dir = util::snapshot_dir();
        let base = format!("camdalf_{}", util::stamp(SystemTime::now()));
        let cam = self.ptz_state.status.is_connected().then(|| self.session.ptz.snapshot());
        let slot = self.slot.clone();
        let tx = self.bg_tx.clone();
        let n = self.notifier.clone();
        let rt = self.rt.clone();
        self.rt.spawn(async move {
            let mut why = String::new();
            if let Some(rx) = cam {
                match tokio::time::timeout(Duration::from_secs(6), rx).await {
                    Ok(Ok(Ok(bytes))) if bytes.len() > 100 => {
                    why.clear();
                        let path = dir.join(format!("{base}.jpg"));
                        let p2 = path.clone();
                        let r = rt
                            .spawn_blocking(move || -> std::io::Result<()> {
                                std::fs::create_dir_all(p2.parent().unwrap_or(&p2))?;
                                std::fs::write(&p2, bytes)
                            })
                            .await;
                        if let Ok(Ok(())) = r {
                            let _ = tx.send(BgMsg::Snapshot(Ok(path)));
                            n();
                            return;
                        }
                        why = "no se pudo escribir la foto de la cámara".into();
                    }
                    Ok(Ok(Err(e))) => why = format!("{e:#}"),
                    Ok(Ok(Ok(_))) => why = "la cámara devolvió una imagen vacía".into(),
                    Ok(Err(_)) => why = "la conexión se cerró".into(),
                    Err(_) => why = "la cámara no respondió a tiempo".into(),
                }
                tracing::info!("instantánea de la cámara no disponible ({why}); se guarda el fotograma actual");
            }
            let path = dir.join(format!("{base}.png"));
            let p2 = path.clone();
            let r = rt
                .spawn_blocking(move || -> anyhow::Result<()> {
                    std::fs::create_dir_all(p2.parent().unwrap_or(&p2))?;
                    camdalf_video::save_snapshot(&slot, &p2)
                })
                .await;
            let res = match r {
                Ok(Ok(())) => Ok(path),
                Ok(Err(e)) => Err(format!("{e:#}")),
                Err(e) => Err(e.to_string()),
            };
            let _ = tx.send(BgMsg::Snapshot(res));
            n();
        });
    }

    // ------------------------------------------------------------ cada fotograma

    fn probe_present(&mut self, frame: &mut eframe::Frame) {
        self.present_probed = true;
        let Some(rs) = frame.wgpu_render_state() else { return };
        let pref = self.opts.present.unwrap_or(self.prefs.present);
        // SAFETY: la ventana vive más que esta superficie temporal, que sólo se usa para
        // preguntar qué modos admite y se suelta al salir del bloque.
        let supported = match unsafe { wgpu::SurfaceTargetUnsafe::from_window(frame) } {
            Ok(target) => match unsafe { rs.instance.create_surface_unsafe(target) } {
                Ok(s) => s.get_capabilities(&rs.adapter).present_modes,
                Err(e) => {
                    tracing::warn!("no se pudieron consultar los modos de presentación: {e}");
                    Vec::new()
                }
            },
            Err(e) => {
                tracing::debug!("sin ventana para consultar modos de presentación: {e}");
                Vec::new()
            }
        };
        if supported.is_empty() && frame.wgpu_surface_config().is_none() {
            return;
        }
        let mode = choose_present(pref, &supported);
        tracing::info!("presentación: {mode:?} (admitidos {supported:?}), latencia máxima 1 fotograma");
        frame.set_wgpu_surface_config(egui_wgpu::SurfaceConfig { present_mode: mode, desired_maximum_frame_latency: Some(1) });
        self.present_mode = Some(mode);
        self.present_supported = supported;
    }

    fn poll_background(&mut self) {
        while let Ok(m) = self.bg_rx.try_recv() {
            match m {
                BgMsg::DecodeCaps(c) => self.decode_caps = Some(c),
                BgMsg::Snapshot(r) => {
                    self.snapshot_pending = false;
                    match r {
                        Ok(p) => self.msg(format!("Foto guardada en {}", p.display())),
                        Err(e) => self.err(format!("No se pudo guardar la foto: {e}")),
                    }
                }
                BgMsg::OnvifPort { host, port } => {
                    self.detect_pending = false;
                    match port {
                        Some(p) => {
                            if self.form.host.trim() == host {
                                self.form.onvif_port = p.to_string();
                            }
                            self.msg(format!("ONVIF encontrado en {host}:{p}"));
                        }
                        None => self.err(format!("No se encontró ONVIF en {host} (puertos habituales y WS-Discovery)")),
                    }
                }
            }
        }
    }

    fn handle_obs_events(&mut self) {
        for ev in self.obs.poll_events() {
            match ev {
                ObsEvent::RecallPreset { scene, preset, camera_on_program } => {
                    if camera_on_program && self.cfg.obs.block_recall_on_program {
                        self.msg(format!("Escena «{scene}»: la cámara está en programa, no se mueve"));
                    } else {
                        let name = self
                            .ptz_state
                            .presets
                            .iter()
                            .find(|p| p.token == preset)
                            .map(|p| p.name.clone())
                            .unwrap_or_else(|| preset.clone());
                        self.ptz_command(Command::GotoPreset(preset), &format!("Escena «{scene}»: preset {name}"));
                    }
                }
                ObsEvent::Info(s) => self.msg(format!("OBS: {s}")),
                ObsEvent::Error(s) => self.err(format!("OBS: {s}")),
            }
        }
    }

    fn handle_focus_engine(&mut self, now: Instant) {
        let Some(e) = self.session.focus() else {
            self.focus_status = None;
            self.peaking_mask = None;
            return;
        };
        e.set_peaking(
            self.prefs.peaking,
            PeakingConfig { sensitivity: self.prefs.peaking_sensitivity, ..PeakingConfig::default() },
        );
        self.peaking_mask = if self.prefs.peaking { e.peaking() } else { None };
        let st = e.status();
        let cal = e.take_calibration();
        if self.sharp_hist.back().is_none_or(|(t, _)| now.duration_since(*t) >= Duration::from_millis(50)) {
            self.sharp_hist.push_back((now, st.sharpness));
            while self.sharp_hist.front().is_some_and(|(t, _)| now.duration_since(*t) > Duration::from_secs(20)) {
                self.sharp_hist.pop_front();
            }
        }
        self.focus_status = Some(st);
        if let Some(c) = cal {
            let mut s = self.session.profile.focus.clone();
            s.latency_ms = c.latency_ms;
            s.backlash_ms = c.backlash_ms;
            if c.travel_ms > 0 {
                s.travel_ms = c.travel_ms;
            }
            self.session.set_focus_settings(s);
            self.last_calibration = Some(c);
            self.mark_cfg_dirty();
            self.msg(format!("Calibración guardada: retardo {} ms, holgura {} ms", c.latency_ms, c.backlash_ms));
        }
    }

    fn count_frames(&mut self, now: Instant) {
        if let Some(f) = &self.latest {
            if self.last_shown_seq != Some(f.seq) {
                self.last_shown_seq = Some(f.seq);
                self.frames_shown += 1;
                self.shown_times.push_back(now);
            }
        }
        while self.shown_times.front().is_some_and(|t| now.duration_since(*t) > Duration::from_secs(1)) {
            self.shown_times.pop_front();
        }
        self.presented_fps = self.shown_times.len() as f32;
    }

    /// Atajos de teclado discretos. Nunca mientras se escribe en un campo.
    fn shortcuts(&mut self, ctx: &egui::Context, fi: &mut FrameInput) {
        if ctx.input(|i| i.key_pressed(Key::F1)) {
            self.help_open = !self.help_open;
        }
        if ctx.input(|i| i.key_pressed(Key::F11)) {
            self.toggle_clean(ctx, true);
        }
        if self.help_open || ctx.egui_wants_keyboard_input() {
            return;
        }
        let pressed: Vec<Key> = ctx.input(|i| {
            i.events
                .iter()
                .filter_map(|e| match e {
                    egui::Event::Key { key, pressed: true, repeat: false, .. } => Some(*key),
                    _ => None,
                })
                .collect()
        });
        for k in pressed {
            if let Some(i) = input::preset_key_index(k) {
                self.goto_preset_index(i);
                continue;
            }
            match k {
                Key::Space | Key::Escape => fi.stop = true,
                Key::H => self.ptz_command(Command::Home, "Posición inicial"),
                Key::T => self.focus_now(),
                Key::P => {
                    self.prefs.peaking = !self.prefs.peaking;
                    self.mark_prefs_dirty();
                }
                Key::M => {
                    self.prefs.magnifier = match self.prefs.magnifier {
                        0 => 2,
                        2 => 4,
                        _ => 0,
                    };
                    self.mark_prefs_dirty();
                }
                _ => {}
            }
        }
    }

    pub(crate) fn focus_now(&mut self) {
        match self.session.focus() {
            Some(e) => {
                e.trigger_now();
                self.msg("Enfocando…");
            }
            None => self.err("El enfoque no está disponible (sin conexión con la cámara)"),
        }
    }

    pub(crate) fn toggle_clean(&mut self, ctx: &egui::Context, fullscreen: bool) {
        self.clean = !self.clean;
        if fullscreen || !self.clean {
            ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(self.clean && fullscreen));
        }
    }

    /// Mezcla todas las fuentes de movimiento y envía en este mismo fotograma.
    fn apply_motion(&mut self, ctx: &egui::Context, fi: FrameInput, now: Instant) {
        // La autoprueba corre a menudo en un compositor sin foco de teclado.
        let focused = ctx.input(|i| i.viewport().focused.unwrap_or(true)) || self.selftest.is_some();
        let blocked = !focused || self.help_open;
        if fi.stop {
            self.stop_everything();
            self.msg("PARADA");
        }
        if blocked {
            // Una tecla soltada fuera de la ventana nunca llega: parar ya.
            let was = self.hold.reset() | self.focus_hold.reset() | self.wheel.active();
            if was || (self.was_focused && !focused) {
                self.session.ptz.stop_all();
                if let Some(e) = self.session.focus() {
                    e.release();
                }
            }
            self.wheel.cancel();
            self.was_focused = focused;
            if self.lagtest.running() {
                self.lagtest.cancel();
            }
            return;
        }
        self.was_focused = focused;
        let typing = ctx.egui_wants_keyboard_input();
        let keys = if typing || blocked { Default::default() } else { ctx.input(|i| i.keys_down.clone()) };
        let shift = ctx.input(|i| i.modifiers.shift);
        let km = input::keyboard_motion(&keys);
        self.wheel.on_scroll(fi.wheel_dy, now);
        #[cfg(feature = "gamepad")]
        let pad = self.gamepad.as_ref().map(|g| g.state()).unwrap_or_default();
        #[cfg(feature = "gamepad")]
        let (pad_v, pad_focus) = (pad.velocity(), pad.focus());
        #[cfg(not(feature = "gamepad"))]
        let (pad_v, pad_focus) = (Velocity::ZERO, None);
        let src = MotionSources {
            pad: fi.pad,
            zoom_buttons: fi.zoom,
            keys: km,
            drag: fi.drag,
            wheel: self.wheel.zoom(now),
            gamepad: pad_v,
        };
        let operator = input::mix(&src, self.speed(), shift);

        let mut v = operator;
        if self.lagtest.running() {
            if !operator.is_zero() && self.selftest.is_none() {
                self.lagtest.cancel();
                self.err("Prueba de retardo cancelada: has movido la cámara");
            } else {
                v = match self.lagtest.step(now, self.latest.as_deref()) {
                    LagCmd::Move(lv) => lv,
                    LagCmd::Stop | LagCmd::None => Velocity::ZERO,
                };
                if !self.lagtest.running() {
                    self.lag_finished();
                }
            }
        } else if let Some(st) = &self.selftest {
            if let selftest::Phase::Moving { until } = st.phase {
                if now < until {
                    v = Velocity::new(0.5, 0.0, 0.0);
                }
            }
        }
        match self.hold.update(v) {
            PtzAction::Send(v) => self.session.ptz.set_velocity(v),
            PtzAction::Stop => self.session.ptz.stop(),
            PtzAction::None => {}
        }

        let fspeed = self.session.profile.focus.speed.clamp(0.05, 1.0) * if shift { input::FINE_FACTOR } else { 1.0 };
        let want = fi.focus.or(km.focus).or(pad_focus).map(|d| (d, fspeed));
        if let Some(e) = self.session.focus() {
            match self.focus_hold.update(want, now) {
                FocusAction::Hold(d, s) => e.hold(d, s),
                FocusAction::Release => e.release(),
                FocusAction::None => {}
            }
        } else {
            self.focus_hold.reset();
        }
        if self.hold.active() || self.focus_hold.active() || self.wheel.active() || self.lagtest.running() {
            ctx.request_repaint();
        }
    }

    #[cfg(feature = "gamepad")]
    fn gamepad_events(&mut self) {
        let Some(g) = &self.gamepad else { return };
        let evs = g.take_events();
        let st = g.state();
        self.pad_state_name = st.name.clone();
        self.pad_error = g.error();
        if st.active() {
            self.ctx.request_repaint();
        }
        for e in evs {
            match e {
                crate::gamepad::PadEvent::AfNow => self.focus_now(),
                crate::gamepad::PadEvent::StopAll => {
                    self.stop_everything();
                    self.msg("PARADA (mando)");
                }
                crate::gamepad::PadEvent::Home => self.ptz_command(Command::Home, "Posición inicial"),
                crate::gamepad::PadEvent::Preset(i) => self.goto_preset_index(i),
            }
        }
    }

    fn maybe_save(&mut self, ctx: &egui::Context, now: Instant) {
        // No guardar mientras se arrastra un deslizador.
        if ctx.input(|i| i.pointer.any_down()) {
            return;
        }
        if self.cfg_dirty.is_some_and(|t| now.duration_since(t) > Duration::from_millis(400)) {
            self.cfg_dirty = None;
            let p = self.session.profile.clone();
            sync_active(&mut self.cfg, &p);
            if let Err(e) = self.cfg.save_to(&self.opts.config_path) {
                self.err(format!("No se pudo guardar la configuración: {e:#}"));
            }
        }
        if self.prefs_dirty.is_some_and(|t| now.duration_since(t) > Duration::from_millis(400)) {
            self.prefs_dirty = None;
            if let Err(e) = self.prefs.save_to(&UiPrefs::path_for(&self.opts.config_path)) {
                self.err(format!("No se pudieron guardar las preferencias: {e:#}"));
            }
        }
    }

    /// Al terminar la prueba de retardo: historial y, si el foco no está
    /// calibrado, su mediana sirve como retardo orden -> vídeo del enfoque.
    fn lag_finished(&mut self) {
        let r = self.lagtest.result.clone();
        self.lag_history.push(r.clone());
        let Some((_, med, _)) = r.stats() else { return };
        if self.session.profile.focus.latency_ms == 0 && self.selftest.is_none() {
            let mut s = self.session.profile.focus.clone();
            s.latency_ms = med.round().max(1.0) as u32;
            self.session.set_focus_settings(s);
            self.mark_cfg_dirty();
            self.msg(format!("Retardo medido {med:.0} ms: guardado como retardo del enfoque de esta cámara"));
        } else {
            self.msg(format!("Prueba de retardo: mediana {med:.0} ms"));
        }
    }

    pub(crate) fn start_lag_test(&mut self) {
        let backend = self.ptz_state.active_backend.map(|b| b.label().to_string()).unwrap_or_else(|| "?".into());
        if !self.ptz_state.status.is_connected() {
            self.err("La prueba de retardo necesita la cámara conectada");
            return;
        }
        let runs = self.selftest.as_ref().map(|s| s.lag_runs).unwrap_or(self.prefs.lag_runs);
        self.lagtest.start(runs, self.prefs.lag_pulse_speed, &backend, Instant::now());
        self.msg(format!("Prueba de retardo ({backend}): no toques los mandos"));
    }

    fn selftest_step(&mut self, ctx: &egui::Context, now: Instant) {
        let Some(mut st) = self.selftest.take() else { return };
        ctx.request_repaint();
        let ptz = self.ptz_state.clone();
        let connected = ptz.status.is_connected();
        let remaining = st.remaining(now);
        match st.phase {
            selftest::Phase::Warmup => {
                if connected && self.frames_shown >= 15 {
                    st.rtt_before = ptz.rtt.samples;
                    st.report.move_sent = true;
                    st.phase = selftest::Phase::Moving { until: now + Duration::from_millis(700) };
                } else if remaining.is_zero() {
                    st.phase = selftest::Phase::Finish;
                }
            }
            selftest::Phase::Moving { until } => {
                if now >= until {
                    st.phase = selftest::Phase::Settle { until: now + Duration::from_millis(900) };
                }
            }
            selftest::Phase::Settle { until } => {
                if now >= until {
                    st.report.move_acknowledged = ptz.rtt.samples > st.rtt_before;
                    if st.lag_runs > 0 && remaining > Duration::from_secs(4 + 3 * st.lag_runs as u64) {
                        self.start_lag_test();
                        st.phase = selftest::Phase::Lag;
                    } else {
                        st.phase = selftest::Phase::Finish;
                    }
                }
            }
            selftest::Phase::Lag => {
                if !self.lagtest.running() || remaining.is_zero() {
                    if self.lagtest.running() {
                        self.lagtest.cancel();
                        self.session.ptz.stop();
                    }
                    st.phase = selftest::Phase::Finish;
                }
            }
            selftest::Phase::Finish => {}
        }
        if st.phase == selftest::Phase::Finish && (remaining.is_zero() || connected) {
            self.finish_selftest(&mut st, ctx, now);
            return;
        }
        self.selftest = Some(st);
    }

    fn finish_selftest(&mut self, st: &mut SelfTest, ctx: &egui::Context, now: Instant) {
        let ptz = &self.ptz_state;
        let r = &mut st.report;
        r.camera = format!("{} ({})", self.session.profile.name, self.session.profile.host);
        r.connected = ptz.status.is_connected();
        r.ptz_status = ptz.status.label();
        r.backend = ptz.active_backend.map(|b| b.label().to_string());
        r.backend_reason = ptz.backend_reason.clone();
        r.device = ptz.device.as_ref().map(|d| format!("{} {} ({})", d.manufacturer, d.model, d.firmware));
        r.presets = ptz.presets.len();
        r.frames_shown = self.frames_shown;
        r.presented_fps = self.presented_fps;
        if let Some(v) = &self.vstats {
            r.video_state = v.state_text.clone();
            r.video_fps = v.fps;
            r.video_size = format!("{}x{}", v.width, v.height);
            r.decoder = v.decoder.map(|d| format!("{} ({})", d.label(), v.decoder_name));
            r.video_recv_to_decoded_avg_ms = v.recv_to_decoded_avg_ms;
            r.video_recv_to_decoded_max_ms = v.recv_to_decoded_max_ms;
            r.decode_avg_ms = v.decode_avg_ms;
            r.warnings = v.warnings();
            if let Some(e) = &v.last_error {
                r.errors.push(format!("vídeo: {e}"));
            }
        }
        r.ptz_rtt_last_ms = ptz.rtt.last_ms;
        r.ptz_rtt_avg_ms = ptz.rtt.avg_ms;
        r.ptz_stop_rtt_ms = ptz.rtt.last_stop_ms;
        r.ptz_rtt_samples = ptz.rtt.samples;
        if let Some(e) = &ptz.last_error {
            r.errors.push(format!("ptz: {}", e.message));
        }
        r.focus_engine = self.session.focus().is_some();
        r.focus_state = self.focus_status.as_ref().map(|s| format!("{:?}: {}", s.state, s.message));
        r.sharpness = self.focus_status.as_ref().map(|s| s.sharpness);
        r.lag_ms = self.lagtest.result.samples_ms.clone();
        r.lag_failures = self.lagtest.result.failures;
        r.lag_min_med_max_ms = self.lagtest.result.stats();
        r.present_mode = self.present_mode.map(|m| format!("{m:?}")).unwrap_or_else(|| "desconocido".into());
        for l in logbuf::global().snapshot() {
            if l.level == Level::ERROR {
                r.errors.push(format!("{}: {}", l.target, l.msg));
            }
        }
        r.elapsed_s = now.duration_since(st.started).as_secs_f32();
        r.ok = SelfTest::judge(r);
        match serde_json::to_string_pretty(r) {
            Ok(s) => println!("{s}"),
            Err(e) => eprintln!("selftest: {e}"),
        }
        self.opts.exit_code.store(if r.ok { 0 } else { 1 }, Ordering::SeqCst);
        self.stop_everything();
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    }
}

impl eframe::App for CamdalfApp {
    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        let now = Instant::now();
        if !self.present_probed {
            self.probe_present(frame);
        }
        self.poll_background();
        self.ptz_state = self.session.tick();
        self.vstats = self.session.video_stats();
        if let Some(v) = &self.vstats {
            if v.state_text != self.last_video_text {
                if crate::ui::summary_text(&v.state_text) != v.state_text {
                    logbuf::global().push(Level::WARN, "vídeo", v.state_text.clone());
                }
                self.last_video_text = v.state_text.clone();
            }
        }
        self.obs_snap = self.obs.snapshot();
        self.obs_out_status = self.obs_out.as_ref().map(|o| o.status());
        self.handle_obs_events();
        self.handle_focus_engine(now);
        #[cfg(feature = "gamepad")]
        self.gamepad_events();
        self.latest = self.slot.latest();
        self.count_frames(now);

        let mut fi = FrameInput::default();
        self.shortcuts(&ctx, &mut fi);
        let mut area = ui.max_rect();
        if !self.clean {
            let bar = crate::ui::status::status_bar(self, ui);
            let side = crate::ui::side_panel(self, ui, &mut fi);
            area.max.y = area.max.y.min(bar.min.y);
            area.max.x = area.max.x.min(side.min.x);
        }
        crate::ui::video::video_area(self, ui, area, &mut fi, now);
        crate::ui::help_modal(self, &ctx);

        self.apply_motion(&ctx, fi, now);
        self.selftest_step(&ctx, now);
        self.maybe_save(&ctx, now);
        // Estadísticas vivas aunque no llegue vídeo.
        ctx.request_repaint_after(Duration::from_millis(250));
    }

    fn on_exit(&mut self) {
        self.stop_everything();
        let p = self.session.profile.clone();
        sync_active(&mut self.cfg, &p);
        if let Err(e) = self.cfg.save_to(&self.opts.config_path) {
            tracing::warn!("no se pudo guardar la configuración al salir: {e:#}");
        }
        if let Err(e) = self.prefs.save_to(&UiPrefs::path_for(&self.opts.config_path)) {
            tracing::warn!("no se pudieron guardar las preferencias al salir: {e:#}");
        }
        if let Some(o) = self.obs_out.take() {
            o.stop();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn present_mode_choice() {
        use wgpu::PresentMode as P;
        assert_eq!(choose_present(PresentPref::Auto, &[P::Fifo, P::Mailbox]), P::Mailbox);
        assert_eq!(choose_present(PresentPref::Auto, &[P::Fifo]), P::Fifo);
        assert_eq!(choose_present(PresentPref::Mailbox, &[]), P::Fifo);
        assert_eq!(choose_present(PresentPref::Fifo, &[P::Mailbox]), P::Fifo);
    }
}
