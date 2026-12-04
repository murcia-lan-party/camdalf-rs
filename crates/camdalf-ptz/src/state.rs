//! Instantánea de estado que lee la interfaz (barata: un `Arc` clonado).

use crate::rtsp::RtspTarget;
use camdalf_core::FocusCaps;
use std::time::{Instant, SystemTime};

/// Canal que mueve la cámara de verdad.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ActiveBackend {
    Onvif,
    Dvrip,
    FormCgi,
    DahuaCgi,
}

impl ActiveBackend {
    pub fn label(&self) -> &'static str {
        match self {
            ActiveBackend::Onvif => "ONVIF",
            ActiveBackend::Dvrip => "DVRIP (Sofia, TCP 34567)",
            ActiveBackend::FormCgi => "/form/setPTZCfg",
            ActiveBackend::DahuaCgi => "Dahua ptz.cgi",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub enum ConnStatus {
    #[default]
    Disconnected,
    Connecting {
        attempt: u32,
    },
    Connected,
    /// Se perdió la conexión; el siguiente intento es dentro de `retry_in_ms`.
    Reconnecting {
        attempt: u32,
        retry_in_ms: u64,
    },
    /// El handle se ha cerrado.
    Closed,
}

impl ConnStatus {
    pub fn is_connected(&self) -> bool {
        matches!(self, ConnStatus::Connected)
    }

    pub fn label(&self) -> String {
        match self {
            ConnStatus::Disconnected => "desconectada".into(),
            ConnStatus::Connecting { attempt } if *attempt == 0 => "conectando…".into(),
            ConnStatus::Connecting { attempt } => format!("conectando (intento {})…", attempt + 1),
            ConnStatus::Connected => "conectada".into(),
            ConnStatus::Reconnecting { retry_in_ms, .. } => {
                format!("sin conexión, reintento en {:.0} s", *retry_in_ms as f32 / 1000.0)
            }
            ConnStatus::Closed => "cerrada".into(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct DeviceInfo {
    pub manufacturer: String,
    pub model: String,
    pub firmware: String,
    pub serial: String,
    pub hardware_id: String,
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct PtzCaps {
    pub continuous: bool,
    pub absolute: bool,
    pub home: bool,
    pub presets: bool,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Preset {
    pub token: String,
    pub name: String,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct EncoderInfo {
    pub token: String,
    pub name: String,
    /// H264, H265, JPEG...
    pub encoding: String,
    pub width: u32,
    pub height: u32,
    pub fps: Option<u32>,
    /// Distancia entre fotogramas clave (GovLength).
    pub gov_length: Option<u32>,
    pub bitrate_kbps: Option<u32>,
    pub quality: Option<f32>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct StreamUrls {
    pub main: Option<RtspTarget>,
    pub sub: Option<RtspTarget>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct RttStats {
    /// Última ida y vuelta de una orden de movimiento o parada (ms).
    pub last_ms: f32,
    /// Media móvil exponencial (ms).
    pub avg_ms: f32,
    /// Última parada: desde `stop()` hasta la respuesta de la cámara (ms).
    pub last_stop_ms: f32,
    pub samples: u64,
}

impl RttStats {
    pub fn add(&mut self, ms: f32) {
        self.last_ms = ms;
        self.avg_ms = if self.samples == 0 { ms } else { self.avg_ms * 0.8 + ms * 0.2 };
        self.samples += 1;
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct LastError {
    pub message: String,
    pub at: SystemTime,
}

/// Detalles de enfoque que no caben en `FocusCaps`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct FocusInfo {
    /// Quién mueve el foco (p. ej. "ONVIF Imaging", "DVRIP").
    pub drive_via: Option<ActiveBackend>,
    /// Modos de AF anunciados (AUTO, MANUAL).
    pub af_modes: Vec<String>,
    /// La cámara anuncia AFMode="OnceAfterMove".
    pub once_after_move: bool,
    /// Rango nativo de posición absoluta (ONVIF), si existe.
    pub absolute_range: Option<(f32, f32)>,
    /// Último modo AF leído/escrito en la cámara.
    pub camera_af_on: Option<bool>,
    pub video_source_token: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct PtzState {
    pub status: ConnStatus,
    pub active_backend: Option<ActiveBackend>,
    /// Por qué se eligió ese canal (texto para el operador).
    pub backend_reason: String,
    pub onvif_port: u16,
    /// Puerto ONVIF detectado por `Command::DetectOnvifPort`.
    pub detected_onvif_port: Option<u16>,
    pub device: Option<DeviceInfo>,
    pub ptz_caps: PtzCaps,
    pub focus_caps: FocusCaps,
    pub focus: FocusInfo,
    pub profile_token: Option<String>,
    pub presets: Vec<Preset>,
    pub streams: StreamUrls,
    pub encoders: Vec<EncoderInfo>,
    /// Resultado legible de la última escritura de codificador.
    pub encoder_result: Option<String>,
    pub last_error: Option<LastError>,
    pub rtt: RttStats,
    pub moving: bool,
    pub zooming: bool,
    pub focusing: bool,
    pub last_motion_end: Option<Instant>,
    /// Posición de foco 0..1 (0 = cerca) si la cámara la informa.
    pub focus_position: Option<f32>,
}
