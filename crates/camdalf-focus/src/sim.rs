//! Lente motorizada y escena simuladas para probar el AF sin cámara.
//!
//! Unidades: posición de la lente en "segundos de motor" a la velocidad de AF
//! (0 = tope cercano, `travel` = tope lejano). El tiempo es `f64` en segundos.

use crate::algo::Action;
use camdalf_core::FocusDrive;
use std::collections::VecDeque;

#[derive(Debug, Clone)]
pub struct SimConfig {
    pub travel: f64,
    /// Posición de la lente con la imagen nítida.
    pub focus: f64,
    pub start: f64,
    /// Holgura: tiempo de motor perdido al invertir.
    pub backlash: f64,
    /// El motor tarda esto en arrancar tras recibir la orden (los pulsos cortos casi no mueven).
    pub dead_time: f64,
    /// Red + cámara: orden -> motor.
    pub cmd_latency: f64,
    /// Captura -> fotograma recibido.
    pub video_latency: f64,
    /// Variación uniforme añadida a ambas latencias.
    pub jitter: f64,
    pub fps: f64,
    /// Ruido relativo (desv. típica) de la nitidez por fotograma.
    pub noise: f64,
    /// Semianchura (HWHM) de la cresta lorentziana estrecha.
    pub curve_w: f64,
    /// Desviación típica de la componente gaussiana ancha.
    pub broad_w: f64,
    pub broad_frac: f64,
    pub peak: f64,
    pub floor: f64,
    /// Factor de nitidez de los fotogramas tomados con la lente en movimiento.
    pub motion_blur: f64,
    pub luma: f32,
    /// Velocidad de los movimientos absolutos (segundos de motor por segundo).
    pub abs_rate: f64,
    /// (instante, desplazamiento): la placa de la lente reenfoca sola (seguimiento de zoom).
    pub refocus_event: Option<(f64, f64)>,
    /// Si la cámara tiene AF propio que converge cuando se activa.
    pub camera_af: bool,
    pub seed: u64,
}

impl Default for SimConfig {
    fn default() -> Self {
        SimConfig {
            travel: 20.0,
            focus: 7.3,
            start: 5.0,
            backlash: 0.5,
            dead_time: 0.04,
            cmd_latency: 0.15,
            video_latency: 0.25,
            jitter: 0.03,
            fps: 25.0,
            noise: 0.02,
            curve_w: 0.1,
            broad_w: 2.0,
            broad_frac: 0.3,
            peak: 1.0,
            floor: 0.01,
            motion_blur: 0.9,
            luma: 110.0,
            abs_rate: 5.0,
            refocus_event: None,
            camera_af: false,
            seed: 1,
        }
    }
}

/// Generador determinista (splitmix64) para que las pruebas sean reproducibles.
#[derive(Debug, Clone)]
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Rng {
        Rng(seed ^ 0x9E37_79B9_7F4A_7C15)
    }
    pub fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    pub fn uniform(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 / (1u64 << 53) as f64
    }
    pub fn normal(&mut self) -> f64 {
        let u1 = self.uniform().max(1e-12);
        let u2 = self.uniform();
        (-2.0 * u1.ln()).sqrt() * (2.0 * std::f64::consts::PI * u2).cos()
    }
}

#[derive(Debug, Clone, Copy)]
pub struct SimFrame {
    /// Instante de recepción.
    pub t: f64,
    pub fv: f32,
    pub luma: f32,
}

pub struct SimLens {
    pub cfg: SimConfig,
    t: f64,
    motor: f64,
    lens: f64,
    cmds: VecDeque<(f64, Action)>,
    dir: f64,
    move_from: f64,
    abs_target: Option<f64>,
    camera_af_on: bool,
    next_capture: f64,
    lens_at_last_capture: f64,
    in_flight: VecDeque<SimFrame>,
    event_done: bool,
    rng: Rng,
}

const DT: f64 = 0.001;

impl SimLens {
    pub fn new(cfg: SimConfig) -> SimLens {
        let start = cfg.start.clamp(0.0, cfg.travel);
        let rng = Rng::new(cfg.seed);
        SimLens {
            t: 0.0,
            motor: start,
            lens: start,
            cmds: VecDeque::new(),
            dir: 0.0,
            move_from: 0.0,
            abs_target: None,
            camera_af_on: false,
            next_capture: 0.0,
            lens_at_last_capture: start,
            in_flight: VecDeque::new(),
            event_done: false,
            rng,
            cfg,
        }
    }

    pub fn lens(&self) -> f64 {
        self.lens
    }

    pub fn focus(&self) -> f64 {
        self.cfg.focus
    }

    /// Error de enfoque actual (lente - foco), en segundos de motor.
    pub fn error(&self) -> f64 {
        self.lens - self.cfg.focus
    }

    /// Lectura de posición 0..1 (del motor, como haría el encoder de la cámara).
    pub fn readback(&self) -> f32 {
        (self.motor / self.cfg.travel).clamp(0.0, 1.0) as f32
    }

    pub fn is_driving(&self) -> bool {
        self.dir != 0.0 || self.abs_target.is_some() || self.cmds.iter().any(|c| !matches!(c.1, Action::Drive(FocusDrive::Stop)))
    }

    pub fn camera_af_on(&self) -> bool {
        self.camera_af_on
    }

    /// Nitidez sin ruido con la lente quieta en `lens`.
    pub fn sharpness_at(&self, lens: f64) -> f64 {
        let c = &self.cfg;
        let d = lens - c.focus;
        let narrow = 1.0 / (1.0 + (d / c.curve_w).powi(2));
        let broad = (-(d * d) / (2.0 * c.broad_w * c.broad_w)).exp();
        c.floor + c.peak * ((1.0 - c.broad_frac) * narrow + c.broad_frac * broad)
    }

    pub fn command(&mut self, t: f64, a: Action) {
        let lat = self.cfg.cmd_latency + self.cfg.jitter * self.rng.uniform();
        // Las órdenes de una conexión llegan en orden.
        let at = self.cmds.back().map_or(t + lat, |b| b.0.max(t + lat));
        self.cmds.push_back((at, a));
    }

    fn apply(&mut self, a: Action) {
        match a {
            Action::Drive(FocusDrive::Stop) => {
                self.dir = 0.0;
                self.abs_target = None;
            }
            Action::Drive(d) => {
                let nd = if matches!(d, FocusDrive::Far(_)) { 1.0 } else { -1.0 };
                if nd != self.dir {
                    self.dir = nd;
                    self.move_from = self.t + self.cfg.dead_time;
                }
                self.abs_target = None;
                self.camera_af_on = false;
            }
            Action::SetAbsolute(p) => {
                self.abs_target = Some(p.clamp(0.0, 1.0) as f64 * self.cfg.travel);
                self.dir = 0.0;
            }
            Action::CameraAf(on) => self.camera_af_on = on && self.cfg.camera_af,
            Action::NativeOnePush => {}
        }
    }

    /// Avanza la física hasta `t` y devuelve los fotogramas recibidos en ese intervalo.
    pub fn advance_to(&mut self, t: f64) -> Vec<SimFrame> {
        let mut got = Vec::new();
        while self.t + DT <= t + 1e-9 {
            self.t += DT;
            while self.cmds.front().is_some_and(|c| c.0 <= self.t) {
                if let Some((_, a)) = self.cmds.pop_front() {
                    self.apply(a);
                }
            }
            let c = &self.cfg;
            let v = if let Some(target) = self.abs_target {
                let d = target - self.motor;
                if d.abs() <= c.abs_rate * DT {
                    self.motor = target;
                    self.abs_target = None;
                    0.0
                } else {
                    d.signum() * c.abs_rate
                }
            } else if self.camera_af_on {
                let d = c.focus - self.lens;
                if d.abs() < 0.01 { 0.0 } else { d.signum() }
            } else if self.dir != 0.0 && self.t >= self.move_from {
                self.dir
            } else {
                0.0
            };
            self.motor = (self.motor + v * DT).clamp(0.0, c.travel + c.backlash);
            if self.camera_af_on {
                self.lens = (self.lens + v * DT).clamp(0.0, c.travel);
                self.motor = self.lens + c.backlash * 0.5;
            } else {
                self.lens = self.lens.clamp(self.motor - c.backlash, self.motor).clamp(0.0, c.travel);
            }
            if let Some((te, delta)) = c.refocus_event {
                if !self.event_done && self.t >= te {
                    self.event_done = true;
                    self.lens = (self.lens + delta).clamp(0.0, c.travel);
                    self.motor = (self.motor + delta).clamp(0.0, c.travel + c.backlash);
                }
            }
            if self.t >= self.next_capture {
                let moving = (self.lens - self.lens_at_last_capture).abs() > 1e-4;
                self.lens_at_last_capture = self.lens;
                let mut fv = self.sharpness_at(self.lens);
                if moving {
                    fv *= self.cfg.motion_blur;
                }
                fv *= 1.0 + self.cfg.noise * self.rng.normal();
                fv += self.cfg.noise * 0.02 * self.cfg.peak * self.rng.normal();
                let lat = self.cfg.video_latency + self.cfg.jitter * self.rng.uniform();
                let deliver = self.in_flight.back().map_or(self.t + lat, |b| b.t.max(self.t + lat));
                self.in_flight.push_back(SimFrame { t: deliver, fv: fv.max(0.0) as f32, luma: self.cfg.luma });
                let period = 1.0 / self.cfg.fps;
                self.next_capture += period * (1.0 + 0.1 * (self.rng.uniform() - 0.5));
            }
            while self.in_flight.front().is_some_and(|f| f.t <= self.t) {
                if let Some(f) = self.in_flight.pop_front() {
                    got.push(f);
                }
            }
        }
        got
    }
}
