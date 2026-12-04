//! camdalf-video: RTSP (retina) -> libavcodec (VAAPI o software) -> NV12 en
//! un `FrameSlot` de un solo hueco, más la salida a OBS por PipeWire.
//!
//! Uso desde la interfaz (todas las llamadas vuelven al instante):
//! ```ignore
//! let slot = FrameSlot::new();
//! let video = VideoHandle::start(&rt, VideoConfig::from_profile(&perfil, &url), slot.clone(), Some(repintar));
//! let obs = ObsOutput::start(slot.clone(), ObsOutputConfig::default());
//! let st = video.stats();           // estado, fps, latencias, avisos
//! save_snapshot(&slot, Path::new("captura.png"))?;
//! ```

pub mod annexb;
pub mod convert;
pub mod decoder;
pub mod pipeline;
pub mod pw_out;
pub mod snapshot;
pub mod sps;
pub mod stats;

pub use decoder::{probe_decoders, Codec, DecodeCaps, Decoder, DecoderKind, HwPolicy, Nv12Picture};
pub use pipeline::{cached_caps, redact_url, Notify, VideoConfig, VideoHandle};
pub use pw_out::{ObsOutput, ObsOutputConfig, ObsOutputStatus, PwFormat};
pub use snapshot::{save_jpeg, save_png, save_snapshot};
pub use stats::{VideoState, VideoStats};
