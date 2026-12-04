//! `--selftest <segundos>`: conecta, reproduce, mueve y para, opcionalmente
//! mide el retardo, e imprime un resumen JSON. Lo conduce la propia UI.

use serde::Serialize;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Serialize, Default)]
pub struct SelfTestReport {
    pub ok: bool,
    pub camera: String,
    pub connected: bool,
    pub ptz_status: String,
    pub backend: Option<String>,
    pub backend_reason: String,
    pub device: Option<String>,
    pub presets: usize,
    pub frames_shown: u64,
    pub presented_fps: f32,
    pub video_state: String,
    pub video_fps: f32,
    pub video_size: String,
    pub decoder: Option<String>,
    pub video_recv_to_decoded_avg_ms: f32,
    pub video_recv_to_decoded_max_ms: f32,
    pub decode_avg_ms: f32,
    pub ptz_rtt_last_ms: f32,
    pub ptz_rtt_avg_ms: f32,
    pub ptz_stop_rtt_ms: f32,
    pub ptz_rtt_samples: u64,
    pub move_sent: bool,
    pub move_acknowledged: bool,
    pub focus_engine: bool,
    pub focus_state: Option<String>,
    pub sharpness: Option<f32>,
    pub lag_ms: Vec<f32>,
    pub lag_failures: u32,
    pub lag_min_med_max_ms: Option<(f32, f32, f32)>,
    pub present_mode: String,
    pub warnings: Vec<String>,
    pub errors: Vec<String>,
    pub elapsed_s: f32,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Phase {
    /// Esperar conexión PTZ y unos cuantos fotogramas.
    Warmup,
    Moving { until: Instant },
    Settle { until: Instant },
    Lag,
    Finish,
}

pub struct SelfTest {
    pub started: Instant,
    pub deadline: Instant,
    pub phase: Phase,
    pub lag_runs: u32,
    pub rtt_before: u64,
    pub report: SelfTestReport,
}

impl SelfTest {
    pub fn new(seconds: f32, lag_runs: u32) -> SelfTest {
        let now = Instant::now();
        SelfTest {
            started: now,
            deadline: now + Duration::from_secs_f32(seconds.max(3.0)),
            phase: Phase::Warmup,
            lag_runs,
            rtt_before: 0,
            report: SelfTestReport::default(),
        }
    }

    /// Tiempo que queda.
    pub fn remaining(&self, now: Instant) -> Duration {
        self.deadline.saturating_duration_since(now)
    }

    /// Criterio de éxito: conectada, con imagen y la orden de movimiento respondida.
    pub fn judge(r: &SelfTestReport) -> bool {
        r.connected && r.frames_shown > 0 && r.move_sent && r.move_acknowledged
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn judge_requires_everything() {
        let mut r = SelfTestReport { connected: true, frames_shown: 10, move_sent: true, ..Default::default() };
        assert!(!SelfTest::judge(&r));
        r.move_acknowledged = true;
        assert!(SelfTest::judge(&r));
        r.frames_shown = 0;
        assert!(!SelfTest::judge(&r));
    }
}
