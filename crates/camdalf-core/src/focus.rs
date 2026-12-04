use serde::{Deserialize, Serialize};
use std::time::Instant;

/// Modos de enfoque que ofrece la aplicación.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum FocusMode {
    /// AF continuo de la propia cámara (solo si la cámara lo anuncia).
    CameraAuto,
    /// Manual: cerca/lejos mantenido, pasos finos, deslizador si hay posición absoluta.
    #[default]
    Manual,
    /// Un toque: una pasada de AF (nativa si existe, si no por software en el centro) y bloqueo.
    OnePush,
    /// AF por contraste en software sobre la zona que el operador marca en el vídeo; luego bloqueo.
    SoftwareRoi,
    /// Reenfoque automático cuando termina un movimiento PTZ/zoom o un preset; luego bloqueo.
    AfterMove,
}

impl FocusMode {
    pub const ALL: [FocusMode; 5] = [
        FocusMode::CameraAuto,
        FocusMode::Manual,
        FocusMode::OnePush,
        FocusMode::SoftwareRoi,
        FocusMode::AfterMove,
    ];
}

/// Orden al motor de enfoque. Como la velocidad PTZ: la última gana.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum FocusDrive {
    Stop,
    /// velocidad 0..1
    Near(f32),
    Far(f32),
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct FocusCaps {
    /// Se puede mover el foco de forma continua (cerca/lejos + stop).
    pub continuous: bool,
    /// Posición absoluta legible y fijable (0..1).
    pub absolute: bool,
    /// La cámara tiene AF continuo conmutable.
    pub camera_af: bool,
    /// La cámara tiene disparo de AF de un toque nativo.
    pub native_one_push: bool,
}

/// Lo que el motor de enfoque necesita del backend de cámara.
/// Todas las llamadas son no bloqueantes (encolan "lo último gana").
pub trait FocusActuator: Send + Sync {
    fn caps(&self) -> FocusCaps;
    fn drive(&self, d: FocusDrive);
    /// Posición 0..1 (0 = cerca) si la cámara la informa; puede ir retrasada.
    fn position(&self) -> Option<f32>;
    fn set_absolute(&self, pos: f32);
    fn set_camera_af(&self, on: bool);
    /// Devuelve false si no hay disparo nativo.
    fn trigger_native_one_push(&self) -> bool;
}

/// Estado de movimiento PTZ visto por el motor de enfoque.
pub trait MotionProbe: Send + Sync {
    /// true mientras haya pan/tilt/zoom en curso (orden del operador o preset).
    fn is_moving(&self) -> bool;
    /// true si el zoom está en marcha (nunca enviar foco durante un zoom).
    fn is_zooming(&self) -> bool;
    /// Instante en que terminó el último movimiento (None si nunca se movió).
    fn last_motion_end(&self) -> Option<Instant>;
}

/// Zona de interés normalizada (0..1 sobre el fotograma).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Roi {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Roi {
    pub const CENTER: Roi = Roi { x: 0.35, y: 0.35, w: 0.30, h: 0.30 };

    pub fn around(cx: f32, cy: f32, size: f32) -> Roi {
        let s = size.clamp(0.05, 1.0);
        Roi {
            x: (cx - s / 2.0).clamp(0.0, 1.0 - s),
            y: (cy - s / 2.0).clamp(0.0, 1.0 - s),
            w: s,
            h: s,
        }
    }
}
