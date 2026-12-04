//! Control de cámaras PTZ de baja latencia para Camdalf.
//!
//! Entrada principal: [`PtzHandle::connect`]. Todos los métodos del handle
//! son no bloqueantes y se pueden llamar desde el hilo de la interfaz.
//!
//! Canales: ONVIF SOAP, Xiongmai DVRIP/Sofia (TCP 34567), Jidtech
//! "/form/setPTZCfg" y Dahua ptz.cgi. En modo `Auto` se usa ONVIF para
//! información, presets y URLs, y el canal de fabricante más rápido que
//! responda para movimiento y foco.

mod auth;
mod backend;
mod cgi;
mod discovery;
mod dvrip;
mod handle;
mod http;
mod onvif;
mod rtsp;
mod state;
mod util;
mod xml;

#[doc(hidden)]
pub mod mock;

pub use backend::FocusStatus;
pub use cgi::FORM_DEFAULTS;
pub use discovery::{detect_with as detect_onvif_port_with, COMMON_PORTS};
pub use dvrip::sofia_hash;
pub use handle::{detect_onvif_port, Command, CommandError, Notifier, PtzHandle, PtzOptions};
pub use rtsp::RtspTarget;
pub use state::{
    ActiveBackend, ConnStatus, DeviceInfo, EncoderInfo, FocusInfo, LastError, Preset, PtzCaps, PtzState, RttStats,
    StreamUrls,
};

/// Utilidades expuestas para el simulador y las pruebas.
#[doc(hidden)]
pub mod testing {
    pub use crate::auth::wsse_digest;
    pub use crate::util::format_utc;
}
