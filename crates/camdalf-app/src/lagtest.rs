//! Prueba de retardo de entrada: pulso corto de pan y tiempo hasta que la
//! imagen empieza a moverse (energía de diferencia entre fotogramas sobre la
//! luma, por encima del ruido medido antes del pulso).
//!
//! Se alimenta desde el hilo de la interfaz en cada fotograma; no bloquea.

use crate::util::min_med_max;
use camdalf_core::{VideoFrame, Velocity};
use std::time::{Duration, Instant};

const GRID_W: usize = 64;
const GRID_H: usize = 36;
const BASELINE: Duration = Duration::from_millis(900);
const PULSE: Duration = Duration::from_millis(400);
const TIMEOUT: Duration = Duration::from_millis(3000);
const SETTLE_MIN: Duration = Duration::from_millis(900);
const SETTLE_MAX: Duration = Duration::from_millis(4000);
/// Fotogramas tranquilos seguidos para dar la cámara por parada.
const QUIET_FRAMES: u32 = 6;

/// Muestrea la luma en una rejilla fija (suficiente para detectar un paneo y barato).
pub fn luma_grid(f: &VideoFrame, out: &mut Vec<u8>) -> bool {
    let (w, h) = (f.width as usize, f.height as usize);
    if w < GRID_W || h < GRID_H || f.y_stride < w || f.y.len() < f.y_stride * (h - 1) + w {
        return false;
    }
    out.clear();
    for gy in 0..GRID_H {
        let y = (gy * 2 + 1) * h / (GRID_H * 2);
        let row = &f.y[y * f.y_stride..y * f.y_stride + w];
        for gx in 0..GRID_W {
            let x = (gx * 2 + 1) * w / (GRID_W * 2);
            // Media de 2x1 para no depender de un único píxel ruidoso.
            let a = row[x] as u16;
            let b = row[(x + 1).min(w - 1)] as u16;
            out.push(((a + b) / 2) as u8);
        }
    }
    true
}

/// Diferencia media absoluta entre dos rejillas (0..255).
pub fn diff_energy(a: &[u8], b: &[u8]) -> f32 {
    if a.len() != b.len() || a.is_empty() {
        return 0.0;
    }
    let s: u64 = a.iter().zip(b).map(|(x, y)| (*x as i32 - *y as i32).unsigned_abs() as u64).sum();
    s as f32 / a.len() as f32
}

/// Umbral de movimiento a partir del ruido de la imagen quieta.
pub fn threshold_from_noise(noise: &[f32]) -> f32 {
    if noise.is_empty() {
        return 2.0;
    }
    let n = noise.len() as f32;
    let mean = noise.iter().sum::<f32>() / n;
    let var = noise.iter().map(|e| (e - mean) * (e - mean)).sum::<f32>() / n;
    let max = noise.iter().copied().fold(0.0, f32::max);
    (mean + 6.0 * var.sqrt()).max(max * 1.5).max(1.0)
}

#[derive(Debug, Clone, PartialEq)]
pub enum Phase {
    Idle,
    Baseline { until: Instant },
    Pulse { t0: Instant },
    Settle { since: Instant, quiet: u32 },
    Done,
    Failed(String),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum LagCmd {
    None,
    Move(Velocity),
    Stop,
}

#[derive(Debug, Clone)]
pub struct LagResult {
    pub backend: String,
    pub samples_ms: Vec<f32>,
    /// Orden -> llegada por red del fotograma que ya se mueve.
    pub net_ms: Vec<f32>,
    pub failures: u32,
    pub threshold: f32,
}

impl LagResult {
    pub fn stats(&self) -> Option<(f32, f32, f32)> {
        min_med_max(&self.samples_ms)
    }
}

pub struct LagTest {
    pub phase: Phase,
    runs: u32,
    speed: f32,
    dir: f32,
    noise: Vec<f32>,
    threshold: f32,
    prev: Vec<u8>,
    cur: Vec<u8>,
    have_prev: bool,
    last_seq: Option<u64>,
    stop_sent: bool,
    pub result: LagResult,
    pub last_energy: f32,
}

impl Default for LagTest {
    fn default() -> Self {
        LagTest {
            phase: Phase::Idle,
            runs: 0,
            speed: 0.5,
            dir: 1.0,
            noise: Vec::new(),
            threshold: 0.0,
            prev: Vec::new(),
            cur: Vec::new(),
            have_prev: false,
            last_seq: None,
            stop_sent: true,
            result: LagResult { backend: String::new(), samples_ms: vec![], net_ms: vec![], failures: 0, threshold: 0.0 },
            last_energy: 0.0,
        }
    }
}

impl LagTest {
    pub fn start(&mut self, runs: u32, speed: f32, backend: &str, now: Instant) {
        *self = LagTest {
            runs: runs.clamp(1, 50),
            speed: speed.clamp(0.1, 1.0),
            phase: Phase::Baseline { until: now + BASELINE },
            ..Default::default()
        };
        self.result.backend = backend.to_string();
    }

    pub fn running(&self) -> bool {
        matches!(self.phase, Phase::Baseline { .. } | Phase::Pulse { .. } | Phase::Settle { .. })
    }

    /// Progreso legible.
    pub fn describe(&self) -> String {
        let done = self.result.samples_ms.len() as u32 + self.result.failures;
        match &self.phase {
            Phase::Idle => "Lista".into(),
            Phase::Baseline { .. } => "Midiendo el ruido de la imagen quieta…".into(),
            Phase::Pulse { .. } => format!("Pulso {} de {}: esperando movimiento…", done + 1, self.runs),
            Phase::Settle { .. } => format!("Esperando a que la imagen se quede quieta ({done}/{})…", self.runs),
            Phase::Done => format!("Terminado: {} medidas, {} fallos", self.result.samples_ms.len(), self.result.failures),
            Phase::Failed(m) => format!("Fallo: {m}"),
        }
    }

    pub fn cancel(&mut self) -> LagCmd {
        let was = self.running();
        self.phase = Phase::Failed("cancelada".into());
        if was {
            LagCmd::Stop
        } else {
            LagCmd::None
        }
    }

    /// Paso de cada fotograma de la interfaz. `frame` es el último del buzón.
    pub fn step(&mut self, now: Instant, frame: Option<&VideoFrame>) -> LagCmd {
        let mut energy = None;
        if let Some(f) = frame {
            if self.last_seq != Some(f.seq) {
                self.last_seq = Some(f.seq);
                if luma_grid(f, &mut self.cur) {
                    if self.have_prev {
                        energy = Some((diff_energy(&self.prev, &self.cur), f.t_recv));
                    }
                    std::mem::swap(&mut self.prev, &mut self.cur);
                    self.have_prev = true;
                }
            }
        }
        if let Some((e, _)) = energy {
            self.last_energy = e;
        }
        match self.phase.clone() {
            Phase::Idle | Phase::Done | Phase::Failed(_) => LagCmd::None,
            Phase::Baseline { until } => {
                if let Some((e, _)) = energy {
                    self.noise.push(e);
                }
                if now >= until {
                    if self.noise.len() < 5 {
                        self.phase = Phase::Failed("no llegan fotogramas suficientes (¿hay vídeo?)".into());
                        return LagCmd::None;
                    }
                    self.threshold = threshold_from_noise(&self.noise);
                    self.result.threshold = self.threshold;
                    return self.begin_pulse(now);
                }
                LagCmd::None
            }
            Phase::Pulse { t0 } => {
                if let Some((e, t_recv)) = energy {
                    if e > self.threshold && t_recv > t0 {
                        self.result.samples_ms.push(now.duration_since(t0).as_secs_f32() * 1000.0);
                        self.result.net_ms.push(t_recv.duration_since(t0).as_secs_f32() * 1000.0);
                        return self.end_pulse(now);
                    }
                }
                let el = now.duration_since(t0);
                if el >= TIMEOUT {
                    self.result.failures += 1;
                    return self.end_pulse(now);
                }
                if el < PULSE {
                    LagCmd::Move(Velocity::new(self.dir * self.speed, 0.0, 0.0))
                } else if !self.stop_sent {
                    self.stop_sent = true;
                    LagCmd::Stop
                } else {
                    LagCmd::None
                }
            }
            Phase::Settle { since, quiet } => {
                let mut quiet = quiet;
                if let Some((e, _)) = energy {
                    quiet = if e <= self.threshold { quiet + 1 } else { 0 };
                    self.phase = Phase::Settle { since, quiet };
                }
                let el = now.duration_since(since);
                if el >= SETTLE_MIN && (quiet >= QUIET_FRAMES || el >= SETTLE_MAX) {
                    let done = self.result.samples_ms.len() as u32 + self.result.failures;
                    if done >= self.runs {
                        self.phase = Phase::Done;
                        return LagCmd::None;
                    }
                    return self.begin_pulse(now);
                }
                LagCmd::None
            }
        }
    }

    fn begin_pulse(&mut self, now: Instant) -> LagCmd {
        self.phase = Phase::Pulse { t0: now };
        self.stop_sent = false;
        LagCmd::Move(Velocity::new(self.dir * self.speed, 0.0, 0.0))
    }

    fn end_pulse(&mut self, now: Instant) -> LagCmd {
        // Alternar el sentido deja la cámara más o menos donde estaba.
        self.dir = -self.dir;
        self.phase = Phase::Settle { since: now, quiet: 0 };
        if self.stop_sent {
            LagCmd::None
        } else {
            self.stop_sent = true;
            LagCmd::Stop
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(seq: u64, shift: usize, noise: u8, t_recv: Instant) -> VideoFrame {
        let (w, h) = (320usize, 180usize);
        let mut y = vec![0u8; w * h];
        for r in 0..h {
            for c in 0..w {
                let v = if ((c + shift) / 16 + r / 16).is_multiple_of(2) { 200 } else { 40 };
                let n = ((c * 7 + r * 13 + seq as usize * 31) % (noise as usize + 1)) as u8;
                y[r * w + c] = v + n;
            }
        }
        VideoFrame {
            width: w as u32,
            height: h as u32,
            y,
            y_stride: w,
            uv: vec![128; w * h / 2],
            uv_stride: w,
            full_range: true,
            bt709: true,
            seq,
            t_recv,
            t_decoded: t_recv,
        }
    }

    #[test]
    fn energy_detects_shift_not_noise() {
        let t = Instant::now();
        let (mut a, mut b, mut c) = (vec![], vec![], vec![]);
        assert!(luma_grid(&frame(1, 0, 3, t), &mut a));
        assert!(luma_grid(&frame(2, 0, 3, t), &mut b));
        assert!(luma_grid(&frame(3, 6, 3, t), &mut c));
        let noise = diff_energy(&a, &b);
        let moved = diff_energy(&b, &c);
        assert!(noise < 4.0, "{noise}");
        assert!(moved > 30.0, "{moved}");
        assert!(threshold_from_noise(&[noise, noise * 0.8, noise * 1.1]) < moved);
    }

    /// Simula una cámara con 150 ms de retardo a 30 fps y comprueba la medida.
    #[test]
    fn measures_simulated_lag() {
        let t0 = Instant::now();
        let mut lt = LagTest::default();
        lt.start(3, 0.5, "simulada", t0);
        let lag = Duration::from_millis(150);
        let mut pos = 0usize;
        let mut moving_since: Option<Instant> = None;
        let mut stopped_at: Option<Instant> = None;
        let mut seq = 0;
        let mut now = t0;
        let mut moves = 0;
        while now < t0 + Duration::from_secs(30) && lt.running() {
            now += Duration::from_millis(33);
            seq += 1;
            // La imagen refleja la orden con `lag` de retraso.
            let cam_moving = moving_since.is_some_and(|s| now >= s + lag)
                && !stopped_at.is_some_and(|s| now >= s + lag);
            if cam_moving {
                pos += 4;
            }
            let f = frame(seq, pos, 2, now);
            match lt.step(now, Some(&f)) {
                LagCmd::Move(_) => {
                    if moving_since.is_none() {
                        moves += 1;
                        moving_since = Some(now);
                        stopped_at = None;
                    }
                }
                LagCmd::Stop => {
                    stopped_at = Some(now);
                    moving_since = None;
                }
                LagCmd::None => {}
            }
            if stopped_at.is_some_and(|s| now >= s + lag) {
                stopped_at = None;
            }
        }
        assert_eq!(lt.phase, Phase::Done, "{}", lt.describe());
        assert_eq!(moves, 3);
        let (min, med, max) = lt.result.stats().unwrap();
        assert!(min >= 150.0 && max <= 220.0, "{min} {med} {max}");
    }

    #[test]
    fn no_video_fails_cleanly() {
        let t0 = Instant::now();
        let mut lt = LagTest::default();
        lt.start(3, 0.5, "x", t0);
        assert_eq!(lt.step(t0 + Duration::from_secs(2), None), LagCmd::None);
        assert!(matches!(lt.phase, Phase::Failed(_)));
    }
}
