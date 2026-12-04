//! Tipos compartidos por todos los crates de Camdalf.
//!
//! Regla de oro de latencia: nada de colas FIFO entre la entrada del operador
//! y la cámara, ni entre el decodificador y la pantalla. Todo estado que
//! cruza hilos es "el último gana" (`FrameSlot`, velocidad deseada, etc.).

pub mod config;
pub mod focus;
pub mod frame;
pub mod ptz;

pub use config::{AppConfig, CameraProfile, FocusSettings, ObsSettings, PtzBackendKind};
pub use focus::{FocusActuator, FocusCaps, FocusDrive, FocusMode, MotionProbe, Roi};
pub use frame::{FrameSlot, VideoFrame};
pub use ptz::Velocity;
