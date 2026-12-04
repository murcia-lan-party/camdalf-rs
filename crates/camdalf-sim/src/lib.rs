//! camdalf-sim: cámara PTZ simulada con vídeo real y pruebas extremo a extremo.
//!
//! - [`SimCamera`]: arranca el simulador de `camdalf_ptz::mock` en este proceso
//!   (o sondea uno externo), pinta una escena que se mueve con pan/tilt/zoom y
//!   se desenfoca con el foco, y la publica por RTSP (ffmpeg + mediamtx).
//! - [`e2e`]: mide con los clientes reales (PtzHandle, VideoHandle,
//!   FocusEngine) el retardo de entrada, el AF sobre vídeo decodificado y la
//!   recuperación tras cortes.

pub mod barcode;
pub mod camera;
pub mod e2e;
pub mod scene;
pub mod source;
pub mod stream;

pub use camera::{SimCamera, SimConfig};
pub use scene::{LensState, SceneParams};
pub use stream::{default_mediamtx, RenderRecord, StreamConfig, StreamStats};
