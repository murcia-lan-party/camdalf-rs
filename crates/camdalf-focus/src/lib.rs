//! Motor de enfoque de Camdalf: métrica de nitidez, AF por contraste en software
//! (con y sin lectura de posición), modos de enfoque y calibración.
//!
//! - [`metric`]: Tenengrad sobre la luma NV12, medidor 0..100 y máscara de peaking.
//! - [`algo`]: la pasada de AF como máquina de estados determinista.
//! - [`controller`]: los cinco modos, manual y rearme tras movimiento, sin hilos.
//! - [`engine`]: hilos y manejadores no bloqueantes para la UI.

pub mod algo;
pub mod controller;
pub mod engine;
pub mod metric;
pub mod status;

#[cfg(any(test, feature = "sim"))]
pub mod sim;

#[cfg(test)]
mod tests;

pub use algo::{AfParams, AfRun, Action, Dir, RunEnd, Sample};
pub use controller::{Command, Controller, EngineConfig, MotionSnapshot, NudgeSize, TickInput};
pub use engine::FocusEngine;
pub use metric::{peaking_mask, Measurement, MetricConfig, PeakingConfig, PeakingMask, SharpnessMeter};
pub use status::{mode_availability, Calibration, FocusState, FocusStatus, SearchStrategy};
