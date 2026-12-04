//! Camdalf 3: consola de control PTZ de baja latencia.
//!
//! La lógica pura (curvas de mando, teclado, prueba de retardo, formularios)
//! vive en módulos sin egui para poder probarla; `app` y `ui` montan la
//! interfaz y `video_view` pinta el NV12 directamente en la GPU.

pub mod app;
pub mod config_glue;
#[cfg(feature = "gamepad")]
pub mod gamepad;
pub mod input;
pub mod lagtest;
pub mod logbuf;
pub mod prefs;
pub mod selftest;
pub mod session;
pub(crate) mod ui;
#[cfg(test)]
mod shots;
pub mod util;
pub mod video_view;

pub use app::{AppOptions, CamdalfApp};
pub use prefs::PresentPref;
