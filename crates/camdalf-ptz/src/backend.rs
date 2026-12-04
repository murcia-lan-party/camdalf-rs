//! Rasgo interno común a todos los canales de control.

use crate::state::ActiveBackend;
use anyhow::{anyhow, Result};
use camdalf_core::{FocusCaps, Velocity};
use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

pub type BoxFut<'a, T> = Pin<Box<dyn Future<Output = Result<T>> + Send + 'a>>;

/// Cada carril es una conexión propia, para que una orden lenta nunca
/// retrase a otra más urgente.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lane {
    /// Movimiento continuo y foco continuo (como mucho una petición en vuelo).
    Move = 0,
    /// Paradas: nunca esperan detrás de nada.
    Stop = 1,
    /// Presets, home, absolutos, configuración: pueden tardar segundos.
    Slow = 2,
    /// Imaging: modo AF, foco absoluto, lectura de posición.
    Aux = 3,
}

pub const LANES: usize = 4;

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct FocusStatus {
    /// Posición 0..1 (0 = cerca).
    pub position: Option<f32>,
    pub moving: Option<bool>,
}

fn unsupported<'a, T: Send + 'a>(what: &'static str) -> BoxFut<'a, T> {
    Box::pin(async move { Err(anyhow!("este canal no admite {what}")) })
}

pub trait Backend: Send + Sync {
    fn kind(&self) -> ActiveBackend;

    /// Cada cuánto reenviar la velocidad mientras se mantiene (hombre muerto
    /// del lado de la cámara). None = la cámara sigue hasta recibir Stop.
    fn refresh_interval(&self) -> Option<Duration> {
        None
    }

    /// true si la cámara solo ejecuta una orden de movimiento a la vez
    /// (pan/tilt, zoom y foco se cancelan entre sí).
    fn exclusive_motion(&self) -> bool {
        false
    }

    fn focus_caps(&self) -> FocusCaps {
        FocusCaps::default()
    }

    /// Mantiene caliente la conexión del carril (abre si hace falta).
    fn warm(&self, lane: Lane) -> BoxFut<'_, ()>;

    /// Velocidad ya cuantizada e invertida según el perfil.
    fn continuous(&self, lane: Lane, v: Velocity) -> BoxFut<'_, ()>;
    fn stop(&self, lane: Lane) -> BoxFut<'_, ()>;

    /// speed > 0 = lejos, < 0 = cerca, en -1..1.
    fn focus_move(&self, _lane: Lane, _speed: f32) -> BoxFut<'_, ()> {
        unsupported("mover el foco")
    }
    fn focus_stop(&self, _lane: Lane) -> BoxFut<'_, ()> {
        unsupported("parar el foco")
    }
    fn focus_absolute(&self, _lane: Lane, _pos: f32) -> BoxFut<'_, ()> {
        unsupported("foco absoluto")
    }
    fn focus_status(&self, _lane: Lane) -> BoxFut<'_, FocusStatus> {
        unsupported("leer el foco")
    }
    fn set_camera_af(&self, _lane: Lane, _on: bool) -> BoxFut<'_, ()> {
        unsupported("cambiar el modo AF")
    }
    /// AF de un toque nativo (bloquea hasta terminar o rendirse).
    fn one_push(&self, _lane: Lane) -> BoxFut<'_, ()> {
        unsupported("AF de un toque")
    }

    fn goto_preset(&self, _lane: Lane, _token: &str) -> BoxFut<'_, ()> {
        unsupported("presets")
    }
    fn set_preset(&self, _lane: Lane, _token: &str, _name: &str) -> BoxFut<'_, String> {
        unsupported("presets")
    }
    fn remove_preset(&self, _lane: Lane, _token: &str) -> BoxFut<'_, ()> {
        unsupported("borrar presets")
    }
    fn home(&self, _lane: Lane) -> BoxFut<'_, ()> {
        unsupported("posición inicial")
    }
}
