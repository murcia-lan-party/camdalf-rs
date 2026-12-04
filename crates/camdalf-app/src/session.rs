//! Una cámara conectada: PTZ + vídeo + motor de enfoque, con arranque y
//! parada limpios al cambiar de cámara. Nada aquí bloquea el hilo de la UI.

use camdalf_core::{CameraProfile, FocusCaps, FocusSettings, FrameSlot};
use camdalf_focus::{EngineConfig, FocusEngine};
use camdalf_ptz::{Notifier, PtzHandle, PtzOptions, PtzState};
use camdalf_video::{VideoConfig, VideoHandle, VideoStats};
use std::sync::Arc;
use tokio::runtime::Handle;

/// Suelta algo cuyo Drop puede esperar (une hilos) fuera del hilo de la UI.
pub fn drop_in_background<T: Send + 'static>(t: T) {
    let _ = std::thread::Builder::new().name("camdalf-drop".into()).spawn(move || drop(t));
}

#[derive(Debug, Clone, PartialEq)]
struct VideoKey {
    url: String,
    user: String,
    udp: bool,
}

/// De dónde sale la URL del vídeo (para el operador).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamSource {
    Manual,
    Onvif,
}

pub struct Session {
    rt: Handle,
    pub profile: CameraProfile,
    pub ptz: PtzHandle,
    slot: Arc<FrameSlot>,
    notifier: Notifier,
    video: Option<VideoHandle>,
    video_key: Option<VideoKey>,
    pub stream_source: Option<StreamSource>,
    /// URL en uso, sin contraseña.
    pub stream_url: Option<String>,
    focus: Option<FocusEngine>,
    focus_caps: Option<FocusCaps>,
    pub focus_error: Option<String>,
    /// Se ha pedido el flujo principal pero la cámara sólo anuncia el otro.
    pub stream_fallback: bool,
}

fn ptz_options(p: &CameraProfile) -> PtzOptions {
    PtzOptions { invert_focus: p.focus.invert, ..PtzOptions::default() }
}

impl Session {
    pub fn start(rt: &Handle, profile: CameraProfile, slot: Arc<FrameSlot>, notifier: Notifier) -> Session {
        tracing::info!("conectando con {} ({})", profile.name, profile.host);
        slot.clear();
        let ptz = PtzHandle::connect_with(rt, profile.clone(), ptz_options(&profile), Some(notifier.clone()));
        let mut s = Session {
            rt: rt.clone(),
            profile,
            ptz,
            slot,
            notifier,
            video: None,
            video_key: None,
            stream_source: None,
            stream_url: None,
            focus: None,
            focus_caps: None,
            focus_error: None,
            stream_fallback: false,
        };
        // Con ruta manual el vídeo arranca ya, sin esperar a ONVIF.
        s.tick_video(&PtzState::default());
        s
    }

    /// Reconecta sólo el PTZ (p. ej. al invertir el foco); el vídeo sigue.
    pub fn restart_ptz(&mut self) {
        self.ptz.stop_all();
        if let Some(e) = self.focus.take() {
            drop_in_background(e);
        }
        self.focus_caps = None;
        let old = std::mem::replace(
            &mut self.ptz,
            PtzHandle::connect_with(&self.rt, self.profile.clone(), ptz_options(&self.profile), Some(self.notifier.clone())),
        );
        retire_ptz(old);
    }

    pub fn focus(&self) -> Option<&FocusEngine> {
        self.focus.as_ref()
    }

    /// Mantenimiento de cada fotograma: arranca/cambia el vídeo cuando se
    /// conoce la URL y el motor de enfoque cuando se conocen las capacidades.
    pub fn tick(&mut self) -> Arc<PtzState> {
        let st = self.ptz.state();
        self.tick_video(&st);
        self.tick_focus(&st);
        st
    }

    fn desired_video(&mut self, st: &PtzState) -> Option<(VideoConfig, StreamSource)> {
        let p = &self.profile;
        if let Some(path) = VideoConfig::manual_path(p) {
            self.stream_fallback = false;
            return Some((VideoConfig::from_profile(p, path), StreamSource::Manual));
        }
        let (want, other) = if p.use_main_stream { (&st.streams.main, &st.streams.sub) } else { (&st.streams.sub, &st.streams.main) };
        self.stream_fallback = want.is_none() && other.is_some();
        let t = want.as_ref().or(other.as_ref())?;
        let mut cfg = VideoConfig::new(t.url.clone());
        cfg.username = t.user.clone();
        cfg.password = t.pass.clone();
        cfg.udp = p.rtsp_udp;
        Some((cfg, StreamSource::Onvif))
    }

    fn tick_video(&mut self, st: &PtzState) {
        let Some((cfg, src)) = self.desired_video(st) else { return };
        let key = VideoKey { url: cfg.url.clone(), user: cfg.username.clone(), udp: cfg.udp };
        if self.video_key.as_ref() == Some(&key) && self.video.is_some() {
            return;
        }
        if let Some(v) = self.video.take() {
            v.stop();
            drop_in_background(v);
        }
        self.slot.clear();
        self.stream_url = Some(camdalf_video::redact_url(&cfg.url));
        self.stream_source = Some(src);
        let n = self.notifier.clone();
        self.video = Some(VideoHandle::start(&self.rt, cfg, self.slot.clone(), Some(n)));
        self.video_key = Some(key);
    }

    fn tick_focus(&mut self, st: &PtzState) {
        if !st.status.is_connected() || self.focus_caps == Some(st.focus_caps) {
            return;
        }
        // El motor lee las capacidades al crearse: si cambian, se rehace.
        if let Some(e) = self.focus.take() {
            drop_in_background(e);
        }
        self.focus_caps = Some(st.focus_caps);
        let s = &self.profile.focus;
        let mut cfg = EngineConfig::default();
        if s.travel_ms > 0 {
            cfg.travel_ms = s.travel_ms;
        }
        if s.zoom_settle_ms > 0 {
            cfg.zoom_settle_ms = s.zoom_settle_ms;
        }
        let act = Arc::new(self.ptz.clone());
        match FocusEngine::spawn(self.slot.clone(), act.clone(), act, s.clone(), cfg) {
            Ok(e) => {
                self.focus = Some(e);
                self.focus_error = None;
            }
            Err(e) => {
                tracing::error!("no se pudo arrancar el motor de enfoque: {e:#}");
                self.focus_error = Some(format!("{e:#}"));
            }
        }
    }

    pub fn video_stats(&self) -> Option<VideoStats> {
        self.video.as_ref().map(|v| v.stats())
    }

    /// Fuerza un nuevo arranque del vídeo (cambio de flujo, TCP/UDP o reintento manual).
    pub fn restart_video(&mut self) {
        self.video_key = None;
        let st = self.ptz.state();
        self.tick_video(&st);
    }

    pub fn set_focus_settings(&mut self, s: FocusSettings) {
        let invert_changed = s.invert != self.profile.focus.invert;
        self.profile.focus = s.clone();
        if invert_changed {
            // PtzOptions.invert_focus sólo se lee al conectar.
            self.restart_ptz();
        } else if let Some(e) = &self.focus {
            e.update_settings(s);
        }
    }

    pub fn shutdown(mut self) {
        if let Some(v) = self.video.take() {
            v.stop();
            drop_in_background(v);
        }
        if let Some(e) = self.focus.take() {
            drop_in_background(e);
        }
        retire_ptz(self.ptz.clone());
    }
}

/// Deja tiempo a que salga la parada antes de cerrar la conexión vieja.
fn retire_ptz(ptz: PtzHandle) {
    ptz.stop_all();
    let _ = std::thread::Builder::new().name("camdalf-retire".into()).spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(400));
        ptz.shutdown();
    });
}
