//! Simulación física mínima de una PTZ con lente motorizada.

use serde::Serialize;
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub struct FocusSim {
    /// Segundos de recorrido completo a velocidad 1.
    pub travel_s: f64,
    /// Segundos de motor perdidos al invertir el sentido.
    pub backlash_s: f64,
    /// GetStatus informa de la posición (si no, como XM: siempre 0/UNKNOWN).
    pub readback: bool,
    /// MoveOptions anuncia Absolute.
    pub absolute: bool,
    /// MoveOptions anuncia Continuous.
    pub continuous: bool,
    /// AutoFocusModes anunciados (vacío = sin AF en la cámara).
    pub af_modes: Vec<String>,
}

impl Default for FocusSim {
    fn default() -> Self {
        FocusSim {
            travel_s: 20.0,
            backlash_s: 0.6,
            readback: true,
            absolute: true,
            continuous: true,
            af_modes: vec!["AUTO".into(), "MANUAL".into()],
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct EncCfg {
    pub token: String,
    pub name: String,
    pub encoding: String,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub gov: u32,
    pub bitrate: u32,
}

#[derive(Debug, Clone, Serialize)]
pub struct PresetPos {
    pub name: String,
    pub pan: f64,
    pub tilt: f64,
    pub zoom: f64,
}

#[derive(Debug)]
pub struct Sim {
    pub pan: f64,
    pub tilt: f64,
    pub zoom: f64,
    pub vel: (f64, f64, f64),
    pub deadline: Option<Instant>,
    pub target: Option<(f64, f64, f64)>,
    pub presets: BTreeMap<String, PresetPos>,
    pub focus_pos: f64,
    /// -1..1; > 0 = lejos (la posición crece).
    pub focus_drive: f64,
    pub focus_target: Option<f64>,
    pub backlash_left: f64,
    pub last_dir: i8,
    pub af_auto: bool,
    pub encoders: Vec<EncCfg>,
    pub cfg: FocusSim,
    last: Instant,
}

/// Unidades de pan/tilt (-1..1) por segundo a velocidad 1.
const PT_RATE: f64 = 0.2;
const ZOOM_RATE: f64 = 0.2;
const PRESET_RATE: f64 = 0.5;

impl Sim {
    pub fn new(cfg: FocusSim) -> Sim {
        let mut presets = BTreeMap::new();
        presets.insert("1".into(), PresetPos { name: "Escenario".into(), pan: 0.2, tilt: -0.1, zoom: 0.3 });
        presets.insert("2".into(), PresetPos { name: "Atril".into(), pan: -0.4, tilt: 0.0, zoom: 0.6 });
        Sim {
            pan: 0.0,
            tilt: 0.0,
            zoom: 0.0,
            vel: (0.0, 0.0, 0.0),
            deadline: None,
            target: None,
            presets,
            focus_pos: 0.5,
            focus_drive: 0.0,
            focus_target: None,
            backlash_left: 0.0,
            last_dir: 0,
            af_auto: false,
            encoders: vec![
                EncCfg { token: "ENC_MAIN".into(), name: "MainStream".into(), encoding: "H264".into(), width: 1920, height: 1080, fps: 25, gov: 50, bitrate: 4096 },
                EncCfg { token: "ENC_SUB".into(), name: "SubStream".into(), encoding: "H264".into(), width: 640, height: 360, fps: 25, gov: 50, bitrate: 512 },
            ],
            cfg,
            last: Instant::now(),
        }
    }

    /// Punto de foco nítido simulado: depende del zoom.
    pub fn sharp_pos(&self) -> f64 {
        0.3 + 0.4 * self.zoom
    }

    pub fn moving(&self) -> bool {
        self.vel != (0.0, 0.0, 0.0) || self.target.is_some()
    }

    pub fn advance(&mut self, now: Instant) {
        while self.last < now {
            let end = match self.deadline {
                Some(d) if d < now && d > self.last => d,
                _ => now,
            };
            let dt = (end - self.last).as_secs_f64();
            self.integrate(dt);
            self.last = end;
            if self.deadline.is_some_and(|d| d <= end) {
                self.vel = (0.0, 0.0, 0.0);
                self.deadline = None;
            }
        }
    }

    fn integrate(&mut self, dt: f64) {
        if let Some((tp, tt, tz)) = self.target {
            let step = PRESET_RATE * dt;
            let mv = |cur: &mut f64, tgt: f64| {
                let d = tgt - *cur;
                *cur += d.clamp(-step, step);
                (tgt - *cur).abs() < 1e-6
            };
            let a = mv(&mut self.pan, tp);
            let b = mv(&mut self.tilt, tt);
            let c = mv(&mut self.zoom, tz);
            if a && b && c {
                self.target = None;
            }
        } else {
            self.pan = (self.pan + self.vel.0 * PT_RATE * dt).clamp(-1.0, 1.0);
            self.tilt = (self.tilt + self.vel.1 * PT_RATE * dt).clamp(-1.0, 1.0);
            self.zoom = (self.zoom + self.vel.2 * ZOOM_RATE * dt).clamp(0.0, 1.0);
        }
        // Foco: holgura al invertir, luego recorrido proporcional.
        let mut drive = self.focus_drive;
        if let Some(t) = self.focus_target {
            let d = t - self.focus_pos;
            if d.abs() < 1e-4 {
                self.focus_target = None;
                drive = 0.0;
            } else {
                drive = d.signum();
            }
        } else if drive == 0.0 && self.af_auto {
            let d = self.sharp_pos() - self.focus_pos;
            if d.abs() > 1e-3 {
                drive = d.signum() * 0.5;
            }
        }
        if drive != 0.0 {
            let dir = drive.signum() as i8;
            if dir != self.last_dir {
                if self.last_dir != 0 {
                    self.backlash_left = self.cfg.backlash_s;
                }
                self.last_dir = dir;
            }
            let lost = self.backlash_left.min(dt);
            self.backlash_left -= lost;
            let eff = dt - lost;
            let delta = drive * eff / self.cfg.travel_s.max(0.1);
            if let Some(t) = self.focus_target {
                let nd = (t - self.focus_pos).abs();
                self.focus_pos += delta.clamp(-nd, nd);
            } else {
                self.focus_pos += delta;
            }
            self.focus_pos = self.focus_pos.clamp(0.0, 1.0);
        }
    }

    pub fn set_velocity(&mut self, now: Instant, v: (f64, f64, f64), timeout: Option<Duration>) {
        self.advance(now);
        self.target = None;
        self.vel = v;
        self.deadline = timeout.filter(|_| v != (0.0, 0.0, 0.0)).map(|t| now + t);
    }

    pub fn goto(&mut self, now: Instant, p: (f64, f64, f64)) {
        self.advance(now);
        self.vel = (0.0, 0.0, 0.0);
        self.deadline = None;
        self.target = Some(p);
    }

    pub fn snapshot(&mut self, now: Instant) -> serde_json::Value {
        self.advance(now);
        serde_json::json!({
            "pan": self.pan,
            "tilt": self.tilt,
            "zoom": self.zoom,
            "velocity": {"pan": self.vel.0, "tilt": self.vel.1, "zoom": self.vel.2},
            "moving": self.moving(),
            "focus": {
                "position": self.focus_pos,
                "drive": self.focus_drive,
                "sharp_position": self.sharp_pos(),
                "error": (self.focus_pos - self.sharp_pos()).abs(),
                "af_auto": self.af_auto,
                "backlash_left_ms": self.backlash_left * 1000.0,
            },
            "presets": self.presets,
            "encoders": self.encoders,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backlash_eats_reversal() {
        let mut s = Sim::new(FocusSim { travel_s: 10.0, backlash_s: 0.5, ..Default::default() });
        s.focus_drive = 1.0;
        s.integrate(1.0);
        let p1 = s.focus_pos;
        assert!((p1 - 0.6).abs() < 1e-9);
        s.focus_drive = -1.0;
        s.integrate(0.5);
        assert!((s.focus_pos - p1).abs() < 1e-9, "la holgura no debe mover la lente");
        s.integrate(1.0);
        assert!((s.focus_pos - (p1 - 0.1)).abs() < 1e-9);
    }

    #[test]
    fn deadman_timeout() {
        let mut s = Sim::new(FocusSim::default());
        let t0 = Instant::now();
        s.set_velocity(t0, (1.0, 0.0, 0.0), Some(Duration::from_secs(1)));
        s.advance(t0 + Duration::from_secs(3));
        assert!((s.pan - 0.2).abs() < 1e-6, "{}", s.pan);
        assert!(!s.moving());
    }
}
