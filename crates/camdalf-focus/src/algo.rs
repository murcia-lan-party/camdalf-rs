//! AF por contraste como máquina de estados determinista.
//!
//! No tiene hilos ni reloj propio: avanza con `step(now, muestra, posición)` y
//! devuelve órdenes al motor en un `Vec<Action>`. Así se prueba con una lente
//! simulada y un reloj inyectado.
//!
//! Todas las duraciones del barrido son "tiempo de motor" a la velocidad de AF.
//! Las muestras llevan el instante de recepción del fotograma: el retardo total
//! orden->vídeo (latencia L) se compensa explícitamente.

use crate::status::{Calibration, FocusState, SearchStrategy};
use camdalf_core::FocusDrive;
use std::collections::VecDeque;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dir {
    Near,
    Far,
}

impl Dir {
    pub fn flip(self) -> Dir {
        match self {
            Dir::Near => Dir::Far,
            Dir::Far => Dir::Near,
        }
    }

    pub fn drive(self, speed: f32) -> FocusDrive {
        match self {
            Dir::Near => FocusDrive::Near(speed),
            Dir::Far => FocusDrive::Far(speed),
        }
    }

    pub fn of(d: FocusDrive) -> Option<Dir> {
        match d {
            FocusDrive::Near(_) => Some(Dir::Near),
            FocusDrive::Far(_) => Some(Dir::Far),
            FocusDrive::Stop => None,
        }
    }
}

/// Una medida de nitidez de un fotograma.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Sample {
    /// Llegada del fotograma (`VideoFrame::t_recv`).
    pub t: Instant,
    pub fv: f32,
    /// Luminancia media de la zona, 0..255.
    pub luma: f32,
}

/// Orden hacia el actuador.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Action {
    Drive(FocusDrive),
    SetAbsolute(f32),
    CameraAf(bool),
    NativeOnePush,
}

#[derive(Debug, Clone)]
pub struct AfParams {
    /// Retardo total orden -> efecto visible en el vídeo.
    pub latency: Duration,
    /// Tiempo de motor perdido al invertir el sentido.
    pub backlash: Duration,
    /// false = `latency` es una suposición: se sustituye por lo medido en la pasada.
    pub latency_known: bool,
    /// false = `backlash` es una suposición: se sustituye por lo medido en la pasada.
    pub backlash_known: bool,
    pub speed: f32,
    /// Recorrido completo del foco a la velocidad de AF.
    pub travel: Duration,
    /// Ventana del primer barrido local.
    pub local_window: Duration,
    pub extend_chunk: Duration,
    /// Nivel (fracción entre suelo y cresta) del flanco usado para cronometrar.
    pub crossing_level: f32,
    pub fine_pulse: Duration,
    pub max_reversals: u32,
    pub max_fine_steps: u32,
    /// Aceptar sin ajuste fino si la nitidez quieta >= este factor del máximo del barrido.
    pub accept_ratio: f32,
    /// Contraste mínimo (relativo) para considerar real una cresta.
    pub min_rise: f32,
    pub timeout: Duration,
    /// Usar rejilla con posición absoluta en vez de barrido temporizado.
    pub use_readback: bool,
    pub coarse_points: usize,
    pub min_abs_step: f32,
    pub pos_tolerance: f32,
    pub move_timeout: Duration,
    /// Sentido del primer barrido (el último usado evita perder holgura).
    pub first_dir: Dir,
    /// Tras enfocar, medir latencia y holgura y volver a enfocar.
    pub calibrate: bool,
    /// Por debajo de esta luminancia media no se intenta.
    pub dark_luma: f32,
    /// Sin fotogramas durante este tiempo -> fallo.
    pub sample_gap: Duration,
    /// Tiempo que lleva parado el motor de foco al empezar (para no esperar el retardo en balde).
    pub idle_for: Duration,
    /// Forzar el barrido de extremo a extremo (o la rejilla completa) en vez de buscar cerca.
    pub full_sweep: bool,
    /// El recorrido `travel` está medido (si no, es una suposición).
    pub travel_known: bool,
    /// Búsqueda local: alcance máximo en cada sentido (tiempo de motor) antes de pasar al barrido completo.
    pub local_reach: Duration,
    /// Tras ver pasar la cresta, volver directamente (ida y vuelta que anula la holgura) en vez de
    /// retroceder y aproximar con el flanco medido.
    pub direct_return: bool,
}

impl Default for AfParams {
    fn default() -> Self {
        AfParams {
            latency: Duration::from_millis(600),
            backlash: Duration::from_millis(500),
            latency_known: false,
            backlash_known: false,
            speed: 1.0,
            travel: Duration::from_secs(20),
            local_window: Duration::from_secs(4),
            extend_chunk: Duration::from_millis(1500),
            crossing_level: 0.6,
            fine_pulse: Duration::from_millis(100),
            max_reversals: 2,
            max_fine_steps: 14,
            accept_ratio: 1.05,
            min_rise: 0.25,
            timeout: Duration::from_secs(120),
            use_readback: false,
            coarse_points: 10,
            min_abs_step: 0.002,
            pos_tolerance: 0.01,
            move_timeout: Duration::from_secs(4),
            first_dir: Dir::Near,
            calibrate: false,
            dark_luma: 12.0,
            sample_gap: Duration::from_millis(2000),
            idle_for: Duration::ZERO,
            full_sweep: false,
            travel_known: false,
            local_reach: Duration::from_secs(4),
            direct_return: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum RunEnd {
    Locked { fv: f32, message: String },
    Failed(String),
    Aborted,
}

fn dt(a: Instant, b: Instant) -> f64 {
    if a >= b {
        (a - b).as_secs_f64()
    } else {
        -(b - a).as_secs_f64()
    }
}

fn add(t: Instant, s: f64) -> Instant {
    if s >= 0.0 {
        t + Duration::from_secs_f64(s)
    } else {
        t.checked_sub(Duration::from_secs_f64(-s)).unwrap_or(t)
    }
}

pub(crate) fn median(v: &[f32]) -> f32 {
    if v.is_empty() {
        return 0.0;
    }
    let mut w = v.to_vec();
    w.sort_by(|a, b| a.total_cmp(b));
    w[w.len() / 2]
}

fn mad(v: &[f32], med: f32) -> f32 {
    let d: Vec<f32> = v.iter().map(|x| (x - med).abs()).collect();
    median(&d)
}

#[derive(Debug, Clone, Copy)]
struct Pt {
    t: Instant,
    v: f32,
}

/// Mediana móvil de 3 con el instante de la muestra central.
#[derive(Debug, Default)]
struct Med3 {
    buf: VecDeque<(Instant, f32)>,
}

impl Med3 {
    fn push(&mut self, t: Instant, v: f32) -> Option<Pt> {
        self.buf.push_back((t, v));
        if self.buf.len() > 3 {
            self.buf.pop_front();
        }
        if self.buf.len() < 3 {
            return None;
        }
        let mut vs = [self.buf[0].1, self.buf[1].1, self.buf[2].1];
        vs.sort_by(|a, b| a.total_cmp(b));
        Some(Pt { t: self.buf[1].0, v: vs[1] })
    }
}

/// Datos de la cresta encontrada en el barrido.
#[derive(Debug, Clone)]
struct Crest {
    /// Sentido del barrido que la encontró (y de la aproximación final).
    dir: Dir,
    /// Nivel más bajo que debe verse antes de aproximar.
    level: f32,
    /// Niveles del flanco a cronometrar: (tiempo de motor hasta la cresta, nitidez), de menor a mayor nitidez.
    /// Cada uno queda al menos L antes de la cresta, para ver el cruce a tiempo de parar.
    marks: Vec<(f64, f32, f64)>,
    back: f64,
    /// Valor de pico (en movimiento) del barrido.
    m: f32,
    m_pre: f32,
    noise: f32,
    /// Instante de la inversión al empezar el retroceso, y lo observado durante él.
    t_rev: Instant,
    rev_log: Vec<Pt>,
    /// Flanco de subida: (tiempo de motor antes de la cresta, nitidez), de la cresta hacia atrás.
    flank: Vec<(f64, f32)>,
}

impl Crest {
    /// Nitidez del flanco a `tau` segundos de motor antes de la cresta.
    fn value_at(&self, tau: f64) -> Option<f32> {
        let f = &self.flank;
        if f.len() < 2 || tau < f[0].0 || tau > f[f.len() - 1].0 {
            return None;
        }
        let i = f.partition_point(|p| p.0 <= tau).clamp(1, f.len() - 1);
        let ((t0, v0), (t1, v1)) = (f[i - 1], f[i]);
        if t1 <= t0 {
            return Some(v0);
        }
        Some(v0 + (v1 - v0) * ((tau - t0) / (t1 - t0)) as f32)
    }

    /// Tiempo de motor hasta la cresta que corresponde a una nitidez `r` (fracción de `m`).
    fn offset_for(&self, r: f32) -> f64 {
        let target = r * self.m;
        let mut prev: Option<(f64, f32)> = None;
        for &(tau, v) in &self.flank {
            if v <= target {
                return match prev {
                    Some((pt, pv)) if pv > v => pt + (tau - pt) * ((pv - target) / (pv - v)) as f64,
                    _ => tau,
                };
            }
            prev = Some((tau, v));
        }
        self.flank.last().map_or(0.5, |f| f.0)
    }
}

/// Lo que se sabe al parar la aproximación, para corregir si quedó lejos.
#[derive(Debug, Clone)]
struct Landing {
    x: Crest,
    run_max: f32,
}

#[derive(Debug)]
struct Scan {
    dir: Dir,
    started: Instant,
    until: Instant,
    limit_at: Instant,
    /// 0 = barrido local, 1 = inverso, 2 = tercero (tras dos tramos planos).
    pass: u32,
    log: Vec<Pt>,
    /// Muestras brutas, para estimar el ruido real durante el barrido.
    raw: Vec<f32>,
}

#[derive(Debug)]
struct Approach {
    started: Instant,
    below: u32,
    prev: Option<Pt>,
    /// Siguiente marca del flanco por cruzar.
    k: usize,
    /// (cresta estimada en tiempo de observación desde el inicio, peso)
    ests: Vec<(f64, f64)>,
    /// Muestras de la aproximación ya en el flanco (para el ajuste por mínimos cuadrados).
    pts: Vec<Pt>,
    /// Nivel en reposo al empezar la aproximación.
    start_vals: Vec<f32>,
    stop_at: Option<Instant>,
    max_until: Instant,
    run_max: f32,
    x: Crest,
}

#[derive(Debug)]
enum FineStage {
    /// `next`: segundo tramo encadenado (sentido, duración).
    Pulse { until: Instant, next: Option<(Dir, f64)> },
    Measure { since: Instant, vals: Vec<f32> },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FineGoal {
    Explore,
    /// Movimiento al vértice de la parábola.
    Final,
    /// Vuelta al mejor punto medido.
    Back,
}

/// Búsqueda local por horquillado sobre una posición virtual (tiempo de motor, + = `plus`).
#[derive(Debug)]
struct Fine {
    plus: Dir,
    pos: f64,
    step: f64,
    pts: Vec<(f64, f32)>,
    goal: FineGoal,
    /// Ya se hizo la segunda vuelta con paso mitad.
    refined: bool,
    /// Puntos a medir en orden antes de decidir (escalera tras la vuelta directa).
    ladder: VecDeque<f64>,
    stage: FineStage,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SeekMode {
    /// Rejilla gruesa de todo el recorrido.
    Coarse,
    /// Buscando una horquilla desde la posición actual.
    Expand,
    /// Parábola / sección áurea dentro de la horquilla.
    Refine,
    /// Vuelta al mejor punto y comprobación.
    Final,
}

#[derive(Debug)]
enum SeekStage {
    Moving { target: f32, measure: bool, issued: Instant },
    Settle { target: f32, since: Instant, vals: Vec<f32> },
}

/// Búsqueda con lectura de posición: cada punto se mide quieto y llegando siempre desde abajo
/// (posición creciente), así la holgura no desplaza unos puntos respecto a otros.
#[derive(Debug)]
struct Seek {
    mode: SeekMode,
    x0: f32,
    pts: Vec<(f32, f32)>,
    queue: VecDeque<f32>,
    /// Último destino ordenado al motor.
    cur: f32,
    /// Destino medido pendiente tras un preposicionado.
    pending: Option<f32>,
    stage: Option<SeekStage>,
    evals: u32,
    final_try: u32,
    best_final: f32,
    /// Dispersión de las muestras de cada punto (para el ruido real durante la búsqueda).
    spreads: Vec<f32>,
}

#[derive(Debug)]
enum CalStage {
    Still { since: Instant, vals: Vec<f32> },
    Kick { t: Instant, med: f32, thr: f32, d: Detect },
    Rev { t: Instant, med: f32, thr: f32, vals: Vec<(Instant, f32)> },
}

/// Detección de salida de la banda de reposo (dos muestras seguidas fuera).
#[derive(Debug, Default)]
struct Detect {
    hits: u32,
    first: Option<Instant>,
    det: Option<Instant>,
    after: Vec<(Instant, f32)>,
}

impl Detect {
    fn feed(&mut self, raw: Option<Sample>, t: Instant, med: f32, thr: f32) {
        let Some(s) = raw.filter(|s| s.t > t) else { return };
        if self.det.is_some() {
            self.after.push((s.t, s.fv));
            return;
        }
        if (s.fv - med).abs() > thr {
            self.hits += 1;
            self.first.get_or_insert(s.t);
            self.after.push((s.t, s.fv));
            if self.hits >= 2 {
                self.det = self.first;
            }
        } else {
            self.hits = 0;
            self.first = None;
            self.after.clear();
        }
    }
}

#[derive(Debug)]
struct Calib {
    round: u32,
    dir: Dir,
    kicked: bool,
    stage: CalStage,
    /// Retardos por umbral (respaldo; llegan algo tarde cerca de la cresta).
    lats: Vec<f64>,
    /// Duración de la última patada.
    kick: f64,
    /// (orden de parada, cresta observada) de la vuelta anterior.
    prev: Option<(Instant, Instant)>,
    /// E0 = L + B (la patada sale de la cresta) y E1 = 2L + B (sale de una cresta observada).
    es: Vec<f64>,
    /// Lectura de posición al empezar la patada y recorridos completos deducidos (s).
    kick_pos: Option<f32>,
    travels: Vec<f64>,
}

#[derive(Debug)]
enum Phase {
    Baseline { vals: Vec<f32>, lumas: Vec<f32> },
    Scan(Scan),
    Backoff { until: Instant, retries: u32, x: Crest, log: Vec<Pt> },
    BackoffSettle { since: Instant, vals: Vec<f32>, retries: u32, x: Crest, log: Vec<Pt> },
    Approach(Approach),
    Verify { since: Instant, vals: Vec<Pt>, then_dir: Dir, landing: Option<Landing> },
    Fine(Fine),
    Seek(Seek),
    Calib(Calib),
    Done,
}

/// Una pasada de AF por software (y opcionalmente calibración).
#[derive(Debug)]
pub struct AfRun {
    p: AfParams,
    t0: Instant,
    /// Inicio de la pasada de AF actual (se reinicia tras calibrar).
    t_af: Instant,
    med: Med3,
    phase: Phase,
    drive_now: FocusDrive,
    last_dir: Option<Dir>,
    base_fv: f32,
    base_luma: f32,
    noise: f32,
    scan_max: f32,
    best_fv: f32,
    luma_bad: u32,
    last_sample_at: Instant,
    end: Option<RunEnd>,
    calibration: Option<Calibration>,
    note: &'static str,
    /// Retardo estimado durante la pasada (si se pudo deducir del aterrizaje).
    latency_seen: Option<Duration>,
    /// La holgura actual sale de una medida (calibración o esta pasada), no de un supuesto.
    backlash_measured: bool,
    repasses: u32,
    /// Último flanco medido (para el ajuste fino cuando no hay aterrizaje).
    last_crest: Option<Crest>,
    strategy: SearchStrategy,
}

impl AfRun {
    pub fn new(p: AfParams, now: Instant) -> AfRun {
        AfRun {
            t0: now,
            t_af: now,
            med: Med3::default(),
            phase: Phase::Baseline { vals: Vec::new(), lumas: Vec::new() },
            drive_now: FocusDrive::Stop,
            last_dir: None,
            base_fv: 0.0,
            base_luma: 0.0,
            noise: 0.0,
            scan_max: 0.0,
            best_fv: 0.0,
            luma_bad: 0,
            last_sample_at: now,
            end: None,
            calibration: None,
            note: "",
            latency_seen: None,
            backlash_measured: false,
            repasses: 0,
            last_crest: None,
            strategy: if p.full_sweep { SearchStrategy::FullSweep } else { SearchStrategy::Local },
            p,
        }
    }

    /// Estrategia de búsqueda en uso (cambia a barrido completo si la local no encuentra cresta).
    pub fn strategy(&self) -> SearchStrategy {
        self.strategy
    }

    pub fn params(&self) -> &AfParams {
        &self.p
    }

    pub fn finished(&self) -> Option<&RunEnd> {
        self.end.as_ref()
    }

    pub fn calibration(&self) -> Option<Calibration> {
        self.calibration
    }

    /// Retardo orden->vídeo deducido en esta pasada (sin calibración explícita).
    pub fn latency_seen(&self) -> Option<Duration> {
        self.latency_seen
    }

    pub fn best_fv(&self) -> f32 {
        self.best_fv
    }

    /// Último sentido en que este barrido movió el motor.
    pub fn last_dir(&self) -> Option<Dir> {
        self.last_dir
    }

    /// Cancela la pasada: siempre deja el motor parado.
    pub fn abort(&mut self, out: &mut Vec<Action>) {
        out.push(Action::Drive(FocusDrive::Stop));
        self.drive_now = FocusDrive::Stop;
        if self.end.is_none() {
            self.end = Some(RunEnd::Aborted);
        }
        self.phase = Phase::Done;
    }

    fn noise_rel(&self) -> f32 {
        if self.base_fv > 0.0 { (self.noise / self.base_fv).min(0.5) } else { 0.0 }
    }

    fn lat(&self) -> f64 {
        self.p.latency.as_secs_f64()
    }

    /// Holgura como margen (retrocesos): mejor de más.
    fn bl(&self) -> f64 {
        self.p.backlash.as_secs_f64()
    }

    fn drive(&mut self, d: Option<Dir>, out: &mut Vec<Action>) {
        let fd = match d {
            Some(dir) => dir.drive(self.p.speed),
            None => FocusDrive::Stop,
        };
        if fd != self.drive_now {
            out.push(Action::Drive(fd));
            self.drive_now = fd;
            if let Some(dir) = d {
                self.last_dir = Some(dir);
            }
        }
    }

    fn fail(&mut self, msg: impl Into<String>, out: &mut Vec<Action>) -> Phase {
        // Stop explícito aunque creamos que ya está parado.
        out.push(Action::Drive(FocusDrive::Stop));
        self.drive_now = FocusDrive::Stop;
        let msg = msg.into();
        tracing::info!(target: "camdalf_focus", "AF fallido: {msg}");
        self.end = Some(RunEnd::Failed(msg));
        Phase::Done
    }

    /// Próximo instante en que `step` debe llamarse aunque no haya muestras.
    pub fn deadline(&self) -> Option<Instant> {
        let d = match &self.phase {
            Phase::Scan(s) => Some(s.until),
            Phase::Backoff { until, .. } => Some(*until),
            Phase::Approach(a) => Some(a.stop_at.map_or(a.max_until, |s| s.min(a.max_until))),
            Phase::Fine(f) => match f.stage {
                FineStage::Pulse { until, .. } => Some(until),
                _ => None,
            },
            Phase::Seek(s) => match &s.stage {
                Some(SeekStage::Moving { issued, .. }) => Some(*issued + Duration::from_millis(50)),
                _ => None,
            },
            Phase::Calib(c) => match c.stage {
                CalStage::Kick { t, .. } => Some(t + Duration::from_millis(100)),
                CalStage::Rev { t, .. } => Some(t + Duration::from_millis(100)),
                _ => None,
            },
            _ => None,
        };
        let gap = self.last_sample_at + self.p.sample_gap;
        Some(d.map_or(gap, |d| d.min(gap)))
    }

    /// Estado, mensaje y progreso para la UI.
    pub fn report(&self) -> (FocusState, String, f32) {
        let cal = self.p.calibrate || self.calibration.is_some();
        let (st, msg, prog): (FocusState, &str, f32) = match &self.phase {
            Phase::Baseline { .. } => (FocusState::SweepingCoarse, "Midiendo nitidez inicial", 0.03),
            Phase::Scan(s) => {
                let span = dt(s.limit_at, s.started).max(0.1);
                let f = (dt(s.until.min(s.limit_at), s.started) / span).clamp(0.0, 1.0) as f32;
                let msg = if s.pass > 0 { "Barrido en sentido contrario" } else { "Buscando la cresta de nitidez" };
                (FocusState::SweepingCoarse, msg, 0.05 + 0.4 * f)
            }
            Phase::Backoff { .. } | Phase::BackoffSettle { .. } => {
                (FocusState::Refining, "Retrocediendo para aproximar siempre por el mismo lado", 0.5)
            }
            Phase::Approach { .. } => (FocusState::Refining, "Aproximación a la cresta", 0.62),
            Phase::Verify { .. } => (FocusState::Refining, "Comprobando nitidez", 0.72),
            Phase::Fine(f) => (
                FocusState::Refining,
                "Ajuste fino con pulsos cortos",
                0.75 + 0.2 * (f.pts.len() as f32 / self.p.max_fine_steps.max(1) as f32).min(1.0),
            ),
            Phase::Seek(s) => {
                let (st, msg) = match s.mode {
                    SeekMode::Coarse => (FocusState::SweepingCoarse, "Rejilla por posición absoluta"),
                    SeekMode::Expand => (FocusState::SweepingCoarse, "Buscando la cresta cerca de la posición actual"),
                    SeekMode::Refine => (FocusState::Refining, "Afinando por posición absoluta"),
                    SeekMode::Final => (FocusState::Refining, "Comprobando nitidez"),
                };
                (st, msg, (0.1 + s.evals as f32 / 20.0).min(0.95))
            }
            Phase::Calib(c) => (
                FocusState::Calibrating,
                "Midiendo retardo y holgura del motor",
                0.4 + 0.15 * c.round as f32,
            ),
            Phase::Done => (FocusState::Locked, "", 1.0),
        };
        let st = if cal && st != FocusState::Locked { FocusState::Calibrating } else { st };
        (st, msg.to_string(), prog)
    }

    pub fn step(&mut self, now: Instant, sample: Option<Sample>, pos: Option<f32>, out: &mut Vec<Action>) {
        if self.end.is_some() {
            return;
        }
        let mut sm = None;
        if let Some(s) = sample {
            self.last_sample_at = now;
            if s.t >= self.t0 {
                sm = self.med.push(s.t, s.fv);
            }
            if self.base_luma > 0.0 && (s.luma - self.base_luma).abs() > 0.25 * self.base_luma {
                self.luma_bad += 1;
            } else {
                self.luma_bad = 0;
            }
        }
        if let Some(p) = sm {
            self.best_fv = self.best_fv.max(p.v);
        }
        let phase = std::mem::replace(&mut self.phase, Phase::Done);
        let next = if self.luma_bad >= 8 {
            self.fail("La exposición ha cambiado durante el enfoque; repite cuando la imagen sea estable", out)
        } else if now.saturating_duration_since(self.last_sample_at) > self.p.sample_gap {
            self.fail("Sin vídeo: no llegan fotogramas para medir la nitidez", out)
        } else if now.saturating_duration_since(self.t0) > self.p.timeout {
            self.fail("Tiempo agotado buscando el enfoque", out)
        } else {
            self.advance(phase, now, sample, sm, pos, out)
        };
        self.phase = next;
    }

    fn advance(
        &mut self,
        phase: Phase,
        now: Instant,
        raw: Option<Sample>,
        sm: Option<Pt>,
        pos: Option<f32>,
        out: &mut Vec<Action>,
    ) -> Phase {
        match phase {
            Phase::Baseline { mut vals, mut lumas } => {
                // Si el motor llevaba parado más que el retardo, la imagen ya es la de reposo.
                let wait = (self.lat() + 0.1 - self.p.idle_for.as_secs_f64()).max(0.0);
                let from = add(self.t_af, wait);
                if let Some(p) = sm.filter(|p| p.t >= from) {
                    vals.push(p.v);
                }
                if let Some(s) = raw.filter(|s| s.t >= from) {
                    lumas.push(s.luma);
                }
                if vals.len() < 5 {
                    return Phase::Baseline { vals, lumas };
                }
                let base = median(&vals);
                self.base_fv = base;
                self.noise = (1.4826 * mad(&vals, base)).max(0.01 * base).max(1e-9);
                self.base_luma = median(&lumas);
                if self.base_luma < self.p.dark_luma {
                    let l = self.base_luma;
                    return self.fail(format!("Escena demasiado oscura para enfocar (luminancia media {l:.0})"), out);
                }
                if self.strategy == SearchStrategy::Local && self.noise_rel() >= 0.3 {
                    // La nitidez de partida es casi todo ruido: no hay pendiente local que seguir.
                    self.strategy = SearchStrategy::FullSweep;
                }
                if let (true, Some(x)) = (self.p.use_readback, pos) {
                    self.start_seek(now, x, out)
                } else {
                    self.start_scan(now, self.p.first_dir, 0, out)
                }
            }
            Phase::Scan(mut sc) => {
                if let Some(s) = raw.filter(|s| s.t >= sc.started) {
                    sc.raw.push(s.fv);
                }
                self.on_scan(sc, now, sm, out)
            }
            Phase::Backoff { until, retries, x, mut log } => {
                if let Some(p) = sm {
                    log.push(p);
                }
                if now >= until {
                    self.drive(None, out);
                    Phase::BackoffSettle { since: now, vals: Vec::new(), retries, x, log }
                } else {
                    Phase::Backoff { until, retries, x, log }
                }
            }
            Phase::BackoffSettle { since, mut vals, retries, mut x, mut log } => {
                if let Some(p) = sm {
                    if p.t < add(since, self.lat()) {
                        log.push(p);
                    }
                }
                if let Some(p) = sm.filter(|p| p.t >= add(since, self.lat() + 0.1)) {
                    vals.push(p.v);
                }
                if vals.len() < 2 {
                    return Phase::BackoffSettle { since, vals, retries, x, log };
                }
                if retries == 0 {
                    self.set_marks(&mut x, &log);
                }
                if vals.iter().all(|v| *v < x.level) || retries >= 2 {
                    self.drive(Some(x.dir), out);
                    let max_until = add(now, x.back + 2.0 + self.bl());
                    Phase::Approach(Approach {
                        started: now,
                        below: 0,
                        prev: None,
                        k: 0,
                        ests: Vec::new(),
                        pts: Vec::new(),
                        start_vals: Vec::new(),
                        stop_at: None,
                        max_until,
                        run_max: 0.0,
                        x,
                    })
                } else {
                    // No retrocedió lo bastante (holgura mayor de lo estimado): un poco más.
                    self.drive(Some(x.dir.flip()), out);
                    Phase::Backoff { until: add(now, 0.5), retries: retries + 1, x, log: Vec::new() }
                }
            }
            Phase::Approach(ap) => self.on_approach(ap, now, sm, out),
            Phase::Verify { since, mut vals, then_dir, mut landing } => {
                let Some(p) = sm.filter(|p| p.t >= since) else {
                    return Phase::Verify { since, vals, then_dir, landing };
                };
                vals.push(p);
                let stable_from = self.stable_window(&vals);
                let waited = dt(p.t, since);
                let min_wait = match self.latency_seen {
                    Some(l) => 0.8 * l.as_secs_f64(),
                    None if self.p.latency_known => self.lat(),
                    None => 0.15,
                };
                let timeout = waited > (2.0 * self.lat()).max(2.5);
                let ready = match stable_from {
                    Some(t) => dt(t, since) >= min_wait,
                    None => false,
                };
                if !ready && !timeout {
                    if let Some(l) = landing.as_mut() {
                        l.run_max = l.run_max.max(p.v);
                    }
                    return Phase::Verify { since, vals, then_dir, landing };
                }
                let k = vals.len().saturating_sub(5);
                let fv = median(&vals[k..].iter().map(|p| p.v).collect::<Vec<_>>());
                if let Some(t) = stable_from.filter(|_| !timeout && landing.is_some()) {
                    self.learn_from_stop(dt(t, since), landing.as_ref());
                }
                if fv >= self.p.accept_ratio * self.scan_max {
                    return self.lock(now, fv, out);
                }
                match landing {
                    Some(l) if fv < 0.85 * l.x.m && self.repasses < 1 => self.repass(now, fv, l, out),
                    Some(l) => {
                        // Si al aproximar se vio más nitidez que ahora, nos pasamos: empezar hacia atrás.
                        let over = l.run_max > fv * 1.1 && l.run_max >= l.x.level;
                        let dir = if over { l.x.dir.flip() } else { l.x.dir };
                        self.start_fine(now, dir, fv, Some(&l.x), out)
                    }
                    None => {
                        let x = self.last_crest.take();
                        self.start_fine(now, then_dir, fv, x.as_ref(), out)
                    }
                }
            }
            Phase::Fine(f) => self.on_fine(f, now, sm, out),
            Phase::Seek(s) => self.on_seek(s, now, sm, pos, out),
            Phase::Calib(c) => self.on_calib(c, now, raw, pos, out),
            Phase::Done => Phase::Done,
        }
    }

    fn start_scan(&mut self, now: Instant, dir: Dir, pass: u32, out: &mut Vec<Action>) -> Phase {
        self.start_scan_from(now, dir, pass, 0.0, out)
    }

    /// `prev`: tiempo que se movió el tramo anterior (para volver por encima del punto de partida).
    fn start_scan_from(&mut self, now: Instant, dir: Dir, pass: u32, prev: f64, out: &mut Vec<Action>) -> Phase {
        let reversing = self.last_dir.is_some_and(|d| d != dir);
        self.drive(Some(dir), out);
        let travel = self.p.travel.as_secs_f64();
        if self.strategy == SearchStrategy::Local {
            // Búsqueda local: alcance acotado en cada sentido desde el punto de partida.
            let extra = self.lat() + if reversing { self.bl() } else { 0.0 };
            let reach = self.p.local_reach.as_secs_f64();
            let limit_at = add(now, prev + reach + extra);
            let until = limit_at.min(add(now, prev + self.p.local_window.as_secs_f64() + extra));
            return Phase::Scan(Scan { dir, started: now, until, limit_at, pass, log: Vec::new(), raw: Vec::new() });
        }
        let (until, limit_at) = if pass > 0 {
            let l = add(now, travel + self.p.local_window.as_secs_f64() + self.bl());
            (l, l)
        } else {
            (now + self.p.local_window, add(now, travel.max(self.p.local_window.as_secs_f64())))
        };
        Phase::Scan(Scan { dir, started: now, until, limit_at, pass, log: Vec::new(), raw: Vec::new() })
    }

    fn on_approach(&mut self, mut ap: Approach, now: Instant, sm: Option<Pt>, out: &mut Vec<Action>) -> Phase {
        if let Some(p) = sm.filter(|p| p.t > ap.started) {
            ap.run_max = ap.run_max.max(p.v);
            if ap.start_vals.len() < 3 {
                ap.start_vals.push(p.v);
            } else if p.v > median(&ap.start_vals) + 4.0 * ap.x.noise.max(self.noise) {
                ap.pts.push(p);
                if let Some(s) = self.fit_peak(&ap) {
                    ap.stop_at = Some(add(s, -self.lat()).max(now));
                }
            }
            let mut crossed = false;
            while ap.k < ap.x.marks.len() {
                let (tau, level, w) = ap.x.marks[ap.k];
                if p.v < level {
                    if ap.k == 0 {
                        ap.below += 1;
                    }
                    ap.prev = Some(p);
                    break;
                }
                if ap.below < 2 {
                    break;
                }
                let t_x = match ap.prev {
                    Some(pr) if p.v > pr.v => add(pr.t, ((level - pr.v) / (p.v - pr.v)) as f64 * dt(p.t, pr.t)),
                    _ => p.t,
                };
                ap.ests.push((dt(add(t_x, tau), ap.started), w));
                ap.k += 1;
                crossed = true;
            }
            let fit_possible = ap.x.flank.last().is_some_and(|f| f.0 >= self.lat() + 0.3);
            if crossed && !fit_possible {
                ap.stop_at = Some(add(ap.started, wmean(&ap.ests) - self.lat()).max(now));
            }
            if p.v >= 0.9 * ap.x.m && ap.stop_at.is_none() {
                // Ya en la cresta sin estimación: parar ya.
                ap.stop_at = Some(now);
            }
            if ap.below < 2
                && ap.k == 0
                && dt(now, ap.started) > self.bl() + self.lat() + 0.4
                && ap.run_max >= ap.x.level
                && p.v < ap.run_max * 0.85
            {
                // Empezó ya por encima del nivel: pasó la cresta, afinar hacia atrás.
                self.drive(None, out);
                return Phase::Verify { since: now, vals: Vec::new(), then_dir: ap.x.dir.flip(), landing: None };
            }
        }
        if ap.stop_at.is_some_and(|s| now >= s) || now >= ap.max_until {
            self.drive(None, out);
            let then_dir = ap.x.dir;
            let _peak_obs = match self.fit_peak(&ap) {
                Some(s) => Some(s),
                None if !ap.ests.is_empty() => Some(add(ap.started, wmean(&ap.ests))),
                None => None,
            };
            let landing = Landing { x: ap.x, run_max: ap.run_max };
            return Phase::Verify { since: now, vals: Vec::new(), then_dir, landing: Some(landing) };
        }
        Phase::Approach(ap)
    }

    /// Inicio de la ventana final de 4 muestras sin cambio apreciable (imagen ya quieta).
    fn stable_window(&self, vals: &[Pt]) -> Option<Instant> {
        const N: usize = 5;
        if vals.len() < N {
            return None;
        }
        let w = &vals[vals.len() - N..];
        let mx = w.iter().map(|p| p.v).fold(f32::MIN, f32::max);
        let mn = w.iter().map(|p| p.v).fold(f32::MAX, f32::min);
        let mean = w.iter().map(|p| p.v).sum::<f32>() / N as f32;
        let tol = (0.03 * mean).max(2.5 * self.noise_rel() * mean);
        // Sin tendencia: una deriva lenta (cola de la curva) no es "quieto".
        let trend = (w[N - 1].v - w[0].v).abs();
        (mx - mn <= tol && trend <= 0.5 * tol).then_some(w[0].t)
    }

    /// Tras parar una aproximación a toda velocidad: el tiempo hasta ver la imagen quieta es el
    /// retardo real; y la meseta al invertir al principio del retroceso es la holgura.
    fn learn_from_stop(&mut self, l_seen: f64, landing: Option<&Landing>) {
        let l_seen = l_seen.clamp(0.05, 3.0);
        if !self.p.latency_known || l_seen > 1.3 * self.lat() {
            self.p.latency = Duration::from_secs_f64(l_seen);
            self.latency_seen = Some(self.p.latency);
        }
        if self.p.backlash_known {
            return;
        }
        let Some(x) = landing.map(|l| &l.x) else { return };
        let log = &x.rev_log;
        if log.len() < 8 {
            return;
        }
        // Al invertir, la nitidez baja, se queda quieta mientras se recoge la holgura y vuelve a
        // subir: el valle es simétrico salvo por la meseta. Con el vértice visto en t_rev + L,
        // B = t_subida(X) + t_bajada(X) - 2 (t_rev + L) para un nivel X del valle.
        let (jmax, _) = log.iter().enumerate().fold((0, f32::MIN), |a, (i, p)| if p.v > a.1 { (i, p.v) } else { a });
        let Some((jmin, pmin)) = log[..=jmax].iter().enumerate().min_by(|a, b| a.1.v.total_cmp(&b.1.v)) else { return };
        let v0 = log[0].v;
        if v0 - pmin.v < 6.0 * x.noise || jmin == 0 {
            return;
        }
        let level = pmin.v + 0.4 * (v0 - pmin.v);
        let cross = |a: &Pt, b: &Pt| add(a.t, (((level - a.v) / (b.v - a.v)) as f64).clamp(0.0, 1.0) * dt(b.t, a.t));
        let Some(kf) = (1..=jmin).find(|&k| log[k - 1].v >= level && log[k].v < level) else { return };
        let Some(kr) = (jmin + 1..log.len()).find(|&k| log[k - 1].v < level && log[k].v >= level) else { return };
        let t_fall = cross(&log[kf - 1], &log[kf]);
        let t_rise = cross(&log[kr - 1], &log[kr]);
        let b = dt(t_rise, x.t_rev) + dt(t_fall, x.t_rev) - 2.0 * l_seen;
        if !(-0.1..=1.5).contains(&b) {
            tracing::debug!(target: "camdalf_focus", "holgura medida implausible ({b:.2}s); se ignora");
            return;
        }
        let b = b.max(0.0);
        tracing::debug!(target: "camdalf_focus", "holgura estimada en la pasada: {b:.3}s (L={l_seen:.3}s)");
        self.p.backlash = Duration::from_secs_f64(b);
        self.backlash_measured = true;
    }

    /// Instante (de observación) en que se verá la cresta: desplazamiento temporal que mejor
    /// encaja las muestras de la aproximación con el flanco medido al retroceder. Usa todas las
    /// muestras, así que no tiene el sesgo de "primer cruce" del ruido en la cola de la curva.
    fn fit_peak(&self, ap: &Approach) -> Option<Instant> {
        let x = &ap.x;
        let span = x.flank.last().map_or(0.0, |f| f.0);
        if ap.pts.len() < 5 || span < self.lat() + 0.3 {
            return None;
        }
        let first = ap.pts[0].t;
        let last = ap.pts[ap.pts.len() - 1].t;
        if dt(last, first) < 0.25 {
            return None;
        }
        let cost = |s: f64| -> f64 {
            ap.pts
                .iter()
                .map(|p| {
                    let tau = (s - dt(p.t, first)).clamp(0.0, span);
                    let f = x.value_at(tau).unwrap_or(x.m_pre);
                    let e = (p.v - f) as f64;
                    e * e
                })
                .sum()
        };
        // La cresta aún no se ha visto: s está entre la última muestra y lo que dé el flanco.
        let lo = dt(last, first) - 0.05;
        let hi = dt(last, first) + span;
        let mut best = (lo, f64::MAX);
        let mut s = lo;
        while s <= hi {
            let c = cost(s);
            if c < best.1 {
                best = (s, c);
            }
            s += 0.01;
        }
        let (s0, c0) = best;
        let (cm, cp) = (cost(s0 - 0.01), cost(s0 + 0.01));
        let den = cm - 2.0 * c0 + cp;
        let s_ref = if den > 0.0 { s0 + 0.01 * (0.5 * (cm - cp) / den).clamp(-1.0, 1.0) } else { s0 };
        Some(add(first, s_ref))
    }

    /// El aterrizaje quedó lejos (casi siempre por un retardo supuesto distinto del real, que
    /// ya se ha medido al parar): repetir retroceso y aproximación una vez con los valores nuevos.
    fn repass(&mut self, now: Instant, fv: f32, l: Landing, out: &mut Vec<Action>) -> Phase {
        self.repasses += 1;
        let r = (fv / l.x.m.max(1e-9)).clamp(0.0, 1.0);
        let over = l.run_max > fv * 1.1 && l.run_max >= l.x.level;
        let tau = if over { l.x.offset_for(r).clamp(0.0, 3.0) } else { 0.0 };
        let mut x = l.x;
        x.t_rev = now;
        x.rev_log.clear();
        x.back = tau + self.lat() + 0.8 + 0.6 + self.bl();
        tracing::debug!(target: "camdalf_focus", "repaso: r={r:.2} pasado={over} L={:.3}s B={:.3}s", self.lat(), self.bl());
        self.drive(Some(x.dir.flip()), out);
        let until = add(now, x.back);
        Phase::Backoff { until, retries: 0, x, log: Vec::new() }
    }

    fn on_scan(&mut self, mut sc: Scan, now: Instant, sm: Option<Pt>, out: &mut Vec<Action>) -> Phase {
        if let Some(p) = sm.filter(|p| p.t >= sc.started) {
            sc.log.push(p);
            let st = ScanStats::of(&sc.log, &sc.raw, self.noise, self.noise_rel(), self.p.min_rise);
            if st.crest_passed() {
                return self.crest_found(now, sc, out);
            }
            let frac = if self.strategy == SearchStrategy::Local { 0.78 } else { 0.65 };
            if sc.pass == 0 && st.fell_from_start(self.noise, frac) {
                let prev = dt(now, sc.started);
                return self.start_scan_from(now, sc.dir.flip(), 1, prev, out);
            }
        }
        if now < sc.until {
            return Phase::Scan(sc);
        }
        let st = ScanStats::of(&sc.log, &sc.raw, self.noise, self.noise_rel(), self.p.min_rise);
        if st.peak_sig && st.idx_max + 3 < sc.log.len() {
            return self.crest_found(now, sc, out);
        }
        if st.peak_sig {
            if sc.until < sc.limit_at {
                sc.until = (sc.until + self.p.extend_chunk).min(sc.limit_at);
                return Phase::Scan(sc);
            }
            if self.strategy == SearchStrategy::Local {
                // Sigue subiendo al agotar el alcance local: seguir como barrido completo.
                self.strategy = SearchStrategy::FullSweep;
                sc.limit_at = add(now, self.p.travel.as_secs_f64());
                sc.until = (now + self.p.extend_chunk).min(sc.limit_at);
                tracing::debug!(target: "camdalf_focus", "búsqueda local sin cresta (sigue subiendo): barrido completo");
                return Phase::Scan(sc);
            }
            // Sigue subiendo al llegar al tope: la cresta está en el extremo.
            self.drive(None, out);
            self.scan_max = st.m;
            self.note = "foco en el tope del recorrido";
            return Phase::Verify { since: now, vals: Vec::new(), then_dir: sc.dir.flip(), landing: None };
        }
        if self.strategy == SearchStrategy::Local {
            if sc.pass == 0 {
                let prev = dt(now, sc.started);
                return self.start_scan_from(now, sc.dir.flip(), 1, prev, out);
            }
            // Nada cerca en ninguno de los dos sentidos: barrido completo desde aquí.
            tracing::debug!(target: "camdalf_focus", "búsqueda local sin cresta: barrido completo");
            self.strategy = SearchStrategy::FullSweep;
            return self.start_scan(now, sc.dir, 0, out);
        }
        if sc.pass < 2 {
            // Tramo plano: o es un tope o la cresta está más allá; probar el otro sentido.
            return self.start_scan(now, sc.dir.flip(), sc.pass + 1, out);
        }
        self.fail(
            "Curva de nitidez plana: poco contraste en la zona, escena muy oscura o desenfoque extremo",
            out,
        )
    }

    fn crest_found(&mut self, now: Instant, sc: Scan, out: &mut Vec<Action>) -> Phase {
        let log = &sc.log;
        let st = ScanStats::of(log, &sc.raw, self.noise, self.noise_rel(), self.p.min_rise);
        let level = st.m_pre + self.p.crossing_level * (st.m - st.m_pre);
        let i = st.idx_max;
        let mut t_peak = log[i].t;
        if i > 0 && i + 1 < log.len() {
            let (a, b, c) = (st.sm[i - 1] as f64, st.sm[i] as f64, st.sm[i + 1] as f64);
            let den = a - 2.0 * b + c;
            if den < 0.0 {
                let off = (0.5 * (a - c) / den).clamp(-1.0, 1.0);
                let h = 0.5 * dt(log[i + 1].t, log[i - 1].t);
                t_peak = add(t_peak, off * h);
            }
        }
        let interp = |a: (Instant, f32), b: (Instant, f32)| -> Instant {
            if (b.1 - a.1).abs() < 1e-12 {
                return b.0;
            }
            let f = ((level - a.1) / (b.1 - a.1)).clamp(0.0, 1.0) as f64;
            add(a.0, f * dt(b.0, a.0))
        };
        let pt = |k: usize| (log[k].t, st.sm[k]);
        let rising = (1..=i).rev().find(|&k| st.sm[k - 1] < level && st.sm[k] >= level);
        let delta = if let Some(k) = rising {
            dt(t_peak, interp(pt(k - 1), pt(k)))
        } else if let Some(k) = (i + 1..log.len()).find(|&k| st.sm[k - 1] >= level && st.sm[k] < level) {
            dt(interp(pt(k - 1), pt(k)), t_peak)
        } else {
            0.3
        }
        .clamp(0.04, 3.0);
        let flank: Vec<(f64, f32)> = (0..=i).rev().map(|k| (dt(t_peak, log[k].t).max(0.0), log[k].v)).collect();
        let mut x = Crest {
            dir: sc.dir,
            level,
            marks: vec![(delta, level, 1.0)],
            back: 0.0,
            m: st.m,
            m_pre: st.m_pre,
            noise: st.noise_smooth,
            t_rev: now,
            rev_log: Vec::new(),
            flank,
        };
        // Vuelta directa solo con retardo conocido: sin él, la posición de la cresta no se puede
        // deducir del tiempo, y el retroceso + aproximación por flanco mide el retardo por el camino.
        if self.p.direct_return && self.p.latency_known {
            self.scan_max = st.m;
            self.drive(None, out);
            // Paso de la escalera: ~la semianchura de la cresta vista en movimiento.
            let step = delta.clamp(0.08, 0.3);
            let d = dt(now, t_peak) + self.lat();
            return self.start_ladder(now, sc.dir, d, step, out);
        }
        let past = dt(add(now, self.lat()), t_peak).max(0.0);
        // Retroceder lo bastante para ver el flanco al menos L+0.8 s antes de la cresta.
        x.back = past + self.lat() + 0.8 + 0.6 + self.bl();
        self.scan_max = st.m;
        tracing::debug!(target: "camdalf_focus", "cresta: fv={:.4} retroceso={:.2}s", st.m, x.back);
        let back = x.back;
        self.drive(None, out);
        self.drive(Some(sc.dir.flip()), out);
        Phase::Backoff { until: add(now, back), retries: 0, x, log: Vec::new() }
    }

    /// Elige las marcas del flanco. Prefiere el flanco visto al retroceder: cruza la cresta
    /// por el mismo lado por el que se aproximará y siempre es lo bastante largo.
    fn set_marks(&mut self, x: &mut Crest, log: &[Pt]) {
        x.rev_log = log.to_vec();
        let n = log.len();
        if n >= 8 {
            let sm: Vec<f32> = (0..n)
                .map(|i| if i == 0 || i + 1 >= n { log[i].v } else { (log[i - 1].v + log[i].v + log[i + 1].v) / 3.0 })
                .collect();
            let (j, mb) = sm.iter().copied().enumerate().fold((0, f32::MIN), |a, (i, v)| if v > a.1 { (i, v) } else { a });
            let tail_min = sm[j..].iter().copied().fold(f32::MAX, f32::min);
            // Solo si de verdad volvió a cruzar la cresta (pico interior y de altura comparable).
            if j >= 2 && j + 3 < n && mb >= 0.7 * x.m && mb - tail_min > (0.3 * mb).max(6.0 * x.noise) {
                // Cresta localizada con la serie suavizada; flanco con la mediana de 3, que es
                // lo que verá la aproximación.
                let j = (j.saturating_sub(1)..(j + 2).min(n)).max_by(|&a, &b| log[a].v.total_cmp(&log[b].v)).unwrap_or(j);
                x.flank = (j..n).map(|k| (dt(log[k].t, log[j].t), log[k].v)).collect();
                x.m = log[j].v;
                x.m_pre = log[j..].iter().map(|p| p.v).fold(f32::MAX, f32::min);
            }
        }
        let lo = x.m_pre + (0.08 * (x.m - x.m_pre)).max(4.0 * x.noise);
        let mut marks: Vec<(f64, f32, f64)> = Vec::new();
        for extra in [0.6, 0.3, 0.0] {
            let tau = self.lat() + 0.2 + extra;
            if let Some(v) = x.value_at(tau) {
                if v >= lo && v <= 0.9 * x.m && marks.last().is_none_or(|m| v > m.1) {
                    // Peso = pendiente²: en la cola plana el cruce se cronometra mal.
                    let slope = match (x.value_at((tau - 0.06).max(0.0)), x.value_at(tau + 0.06)) {
                        (Some(a), Some(b)) => ((a - b) as f64 / 0.12).max(0.0),
                        _ => 0.0,
                    };
                    marks.push((tau, v, slope * slope + 1e-9));
                }
            }
        }
        if !marks.is_empty() {
            x.marks = marks;
            x.level = x.marks[0].1;
        }
        tracing::debug!(target: "camdalf_focus", "marcas del flanco: {:?}", x.marks);
    }

    /// Ajuste fino: horquillar la cresta con pasos medidos en quieto y terminar en el vértice
    /// de la parábola por los tres mejores puntos. El paso inicial sale de la forma del flanco.
    /// `dir`: sentido del primer paso. Se llega siempre en el sentido del último movimiento.
    fn start_fine(&mut self, now: Instant, dir: Dir, cur: f32, flank: Option<&Crest>, out: &mut Vec<Action>) -> Phase {
        let est = match flank {
            Some(x) if x.m > 0.0 => x.offset_for((cur / x.m).clamp(0.0, 1.0)),
            _ => 0.15,
        };
        let step = (0.8 * est).clamp(0.06, 0.4);
        let plus = self.last_dir.unwrap_or(dir);
        let step = if plus == dir { step } else { -step };
        let mut f = Fine {
            plus,
            pos: 0.0,
            step,
            pts: vec![(0.0, cur)],
            goal: FineGoal::Explore,
            refined: false,
            ladder: VecDeque::new(),
            stage: FineStage::Measure { since: now, vals: Vec::new() },
        };
        f.step = step.abs();
        f.stage = self.fine_move(now, &mut f, step, out);
        Phase::Fine(f)
    }

    /// Vuelta directa a la cresta: el motor está `d` (tiempo de motor) pasado de ella en el
    /// sentido `dir`. Se mide una escalera de tres puntos alrededor, llegando siempre en `dir`.
    fn start_ladder(&mut self, now: Instant, dir: Dir, d: f64, step: f64, out: &mut Vec<Action>) -> Phase {
        let d = d.max(0.0);
        tracing::debug!(target: "camdalf_focus", "vuelta directa: {d:.2}s, paso {step:.2}s");
        if self.p.backlash_known || self.backlash_measured {
            // Holgura conocida: la escalera se mide en el sentido de vuelta (sin ida y vuelta
            // extra). Sus puntos son coherentes entre sí aunque la holgura tenga error.
            let back = dir.flip();
            let first = (d - step).max(0.0);
            let mut f = Fine {
                plus: back,
                pos: 0.0,
                step,
                pts: Vec::new(),
                goal: FineGoal::Explore,
                refined: true,
                ladder: VecDeque::from([step, 2.0 * step]),
                stage: FineStage::Measure { since: now, vals: Vec::new() },
            };
            self.drive(Some(back), out);
            f.stage = FineStage::Pulse { until: add(now, self.bl() + first + 0.04), next: None };
            return Phase::Fine(f);
        }
        let mut f = Fine {
            plus: dir,
            pos: 0.0,
            step,
            pts: Vec::new(),
            goal: FineGoal::Explore,
            refined: true,
            ladder: VecDeque::from([-d, -d + step]),
            stage: FineStage::Measure { since: now, vals: Vec::new() },
        };
        f.stage = self.fine_move(now, &mut f, -d - step, out);
        Phase::Fine(f)
    }

    /// Mueve la posición virtual a `target` llegando SIEMPRE en el sentido `plus`: si hay que
    /// retroceder, se pasa de largo y se vuelve. Las dos inversiones pierden la misma holgura,
    /// así que el error de la holgura estimada se cancela y las medidas son comparables.
    fn fine_move(&mut self, now: Instant, f: &mut Fine, target: f64, out: &mut Vec<Action>) -> FineStage {
        let delta = target - f.pos;
        let min = self.p.fine_pulse.as_secs_f64();
        f.pos = target;
        if delta >= 0.0 {
            // El motor tarda en arrancar: por debajo de fine_pulse apenas se mueve.
            let dur = (delta + 0.04).max(min);
            self.drive(Some(f.plus), out);
            return FineStage::Pulse { until: add(now, dur), next: None };
        }
        let b = self.bl();
        // Margen para que la vuelta recoja la holgura aunque esté mal estimada.
        let margin = if self.p.backlash_known || self.backlash_measured { 0.1 + 0.2 * b } else { 0.3 + 0.5 * b };
        self.drive(Some(f.plus.flip()), out);
        let first = -delta + margin + b + 0.04;
        FineStage::Pulse { until: add(now, first), next: Some((f.plus, margin + b + 0.04)) }
    }

    fn on_fine(&mut self, mut f: Fine, now: Instant, sm: Option<Pt>, out: &mut Vec<Action>) -> Phase {
        let stage = std::mem::replace(&mut f.stage, FineStage::Measure { since: now, vals: Vec::new() });
        let (since, mut vals) = match stage {
            FineStage::Pulse { until, next } => {
                f.stage = if now < until {
                    FineStage::Pulse { until, next }
                } else if let Some((dir, dur)) = next {
                    self.drive(Some(dir), out);
                    FineStage::Pulse { until: add(now, dur), next: None }
                } else {
                    self.drive(None, out);
                    FineStage::Measure { since: now, vals: Vec::new() }
                };
                return Phase::Fine(f);
            }
            FineStage::Measure { since, vals } => (since, vals),
        };
        if let Some(p) = sm.filter(|p| p.t >= add(since, self.lat() + 0.1)) {
            vals.push(p.v);
        }
        if vals.len() < 5 {
            f.stage = FineStage::Measure { since, vals };
            return Phase::Fine(f);
        }
        let new = median(&vals);
        f.pts.push((f.pos, new));
        if let Some(t) = f.ladder.pop_front() {
            f.stage = self.fine_move(now, &mut f, t, out);
            return Phase::Fine(f);
        }
        let eps = (2.0 * self.noise_rel()).max(0.02);
        let (bpos, bval) = f.pts.iter().copied().fold((0.0, f32::MIN), |a, p| if p.1 > a.1 { p } else { a });
        match f.goal {
            FineGoal::Back => return self.lock(now, new, out),
            FineGoal::Final => {
                if new >= bval * (1.0 - eps) || (f.pos - bpos).abs() < 0.03 {
                    if !f.refined && f.step >= 0.1 && (f.pts.len() as u32) + 3 < self.p.max_fine_steps {
                        // Segunda vuelta con paso mitad alrededor del nuevo mejor punto.
                        f.refined = true;
                        f.step *= 0.5;
                        f.goal = FineGoal::Explore;
                        let (bp, _) = f.pts.iter().copied().fold((0.0, f32::MIN), |a, p| if p.1 > a.1 { p } else { a });
                        let near = |x: f64| f.pts.iter().any(|p| (p.0 - x).abs() < 0.4 * f.step);
                        let t = if !near(bp + f.step) { bp + f.step } else if !near(bp - f.step) { bp - f.step } else { bp };
                        if (t - bp).abs() > 1e-9 {
                            f.stage = self.fine_move(now, &mut f, t, out);
                            return Phase::Fine(f);
                        }
                    }
                    return self.lock(now, new, out);
                }
                f.goal = FineGoal::Back;
                f.stage = self.fine_move(now, &mut f, bpos, out);
                return Phase::Fine(f);
            }
            FineGoal::Explore => {}
        }
        if f.pts.len() as u32 >= self.p.max_fine_steps {
            if (f.pos - bpos).abs() < 0.03 {
                return self.lock(now, new, out);
            }
            f.goal = FineGoal::Back;
            f.stage = self.fine_move(now, &mut f, bpos, out);
            return Phase::Fine(f);
        }
        let near = |x: f64| f.pts.iter().any(|p| (p.0 - x).abs() < 0.4 * f.step);
        let improved_here = (f.pos - bpos).abs() < 1e-9 && f.pts.len() > 1 && new > f.pts[f.pts.len() - 2].1 * (1.0 + eps);
        let target = if improved_here {
            // Sigue mejorando: otro paso en el mismo sentido.
            let prev = f.pts[f.pts.len() - 2].0;
            Some(bpos + (bpos - prev).signum() * f.step)
        } else if !near(bpos + f.step) {
            Some(bpos + f.step)
        } else if !near(bpos - f.step) {
            Some(bpos - f.step)
        } else {
            None
        };
        if let Some(t) = target {
            f.stage = self.fine_move(now, &mut f, t, out);
            return Phase::Fine(f);
        }
        // Horquillado: parábola por el mejor y sus vecinos más cercanos a cada lado.
        let left = f.pts.iter().filter(|p| p.0 < bpos - 1e-9).max_by(|a, b| a.0.total_cmp(&b.0)).copied();
        let right = f.pts.iter().filter(|p| p.0 > bpos + 1e-9).min_by(|a, b| a.0.total_cmp(&b.0)).copied();
        let mut xs = bpos;
        if let (Some((x0, y0)), Some((x2, y2))) = (left, right) {
            let (x1, y1) = (bpos, bval);
            let (y0, y1, y2) = (y0 as f64, y1 as f64, y2 as f64);
            let den = (x0 - x1) * (x0 - x2) * (x1 - x2);
            let a = (x2 * (y1 - y0) + x1 * (y0 - y2) + x0 * (y2 - y1)) / den;
            let b = (x2 * x2 * (y0 - y1) + x1 * x1 * (y2 - y0) + x0 * x0 * (y1 - y2)) / den;
            if a < 0.0 {
                xs = (-b / (2.0 * a)).clamp(x0, x2);
            }
        }
        if (xs - f.pos).abs() < 0.03 {
            return self.lock(now, new, out);
        }
        f.goal = FineGoal::Final;
        f.stage = self.fine_move(now, &mut f, xs, out);
        Phase::Fine(f)
    }

    fn lock(&mut self, now: Instant, fv: f32, out: &mut Vec<Action>) -> Phase {
        self.drive(None, out);
        self.best_fv = self.best_fv.max(fv);
        if self.p.calibrate && self.calibration.is_none() {
            let dir = self.last_dir.unwrap_or(Dir::Far);
            return Phase::Calib(Calib {
                round: 0,
                dir,
                kicked: false,
                stage: CalStage::Still { since: now, vals: Vec::new() },
                lats: Vec::new(),
                kick: 0.0,
                prev: None,
                es: Vec::new(),
                kick_pos: None,
                travels: Vec::new(),
            });
        }
        let secs = dt(now, self.t_af);
        let mut message = format!("Enfocado en {secs:.1} s");
        if !self.note.is_empty() {
            message.push_str(" (");
            message.push_str(self.note);
            message.push(')');
        }
        if let Some(c) = self.calibration {
            message = format!(
                "Calibrado: retardo {} ms, holgura {} ms. {message}",
                c.latency_ms, c.backlash_ms
            );
        }
        out.push(Action::Drive(FocusDrive::Stop));
        self.drive_now = FocusDrive::Stop;
        self.end = Some(RunEnd::Locked { fv, message });
        Phase::Done
    }

    // ---------- rejilla con posición absoluta ----------

    /// Paso inicial y mínimo de la búsqueda por posición (unidades 0..1).
    fn seek_steps(&self) -> (f32, f32) {
        let travel = self.p.travel.as_secs_f64().max(1.0);
        let h = (0.6 / travel).clamp(0.005, 0.1) as f32;
        (h, self.p.min_abs_step.max(1e-4))
    }

    fn start_seek(&mut self, now: Instant, x0: f32, out: &mut Vec<Action>) -> Phase {
        let full = self.strategy == SearchStrategy::FullSweep;
        self.strategy = if full { SearchStrategy::FullPosition } else { SearchStrategy::LocalPosition };
        let mut s = Seek {
            mode: SeekMode::Expand,
            x0,
            pts: Vec::new(),
            queue: VecDeque::new(),
            // Desconocido: el primer punto siempre se preposiciona.
            cur: 2.0,
            pending: None,
            stage: None,
            evals: 0,
            final_try: 0,
            best_final: 0.0,
            spreads: Vec::new(),
        };
        if full {
            self.seek_coarse(&mut s, 0.0, 1.0);
        } else {
            let (h, _) = self.seek_steps();
            s.queue.extend([(x0 - h).max(0.0), x0, (x0 + h).min(1.0)]);
            s.queue.make_contiguous().sort_by(|a, b| a.total_cmp(b));
        }
        self.seek_next(s, now, out)
    }

    /// Rejilla gruesa: un punto cada ~2 s de recorrido.
    /// Rejilla gruesa sobre [lo, hi] con un punto cada ~2 s de recorrido.
    fn seek_coarse(&self, s: &mut Seek, lo: f32, hi: f32) {
        let travel = self.p.travel.as_secs_f64();
        let span = (hi - lo).max(0.0) as f64;
        let n = ((travel * span / 2.0).round() as usize + 1).clamp(4, 16);
        s.mode = SeekMode::Coarse;
        s.pts.clear();
        // Empezar por el extremo más cercano a donde está el motor.
        let here = if s.cur <= 1.0 { s.cur } else { s.x0 };
        let mut q: Vec<f32> = (0..n).map(|i| lo + (hi - lo) * i as f32 / (n - 1) as f32).collect();
        if (here - hi).abs() < (here - lo).abs() {
            q.reverse();
        }
        s.queue = q.into();
    }

    /// Ordena ir a `x` llegando desde abajo (preposiciona si hace falta bajar).
    fn seek_goto(&mut self, s: &mut Seek, now: Instant, x: f32, out: &mut Vec<Action>) {
        let x = x.clamp(0.0, 1.0);
        let (h, _) = self.seek_steps();
        // En la rejilla gruesa da igual por dónde se llegue: sin preposicionar.
        if s.mode != SeekMode::Coarse && (x < s.cur - 1e-4 || s.cur > 1.0) {
            let pre = (x - self.pre_margin(0.5 * h)).max(0.0);
            if pre < x - 1e-4 {
                s.pending = Some(x);
                s.cur = pre;
                out.push(Action::SetAbsolute(pre));
                self.last_dir = Some(Dir::Far);
                s.stage = Some(SeekStage::Moving { target: pre, measure: false, issued: now });
                return;
            }
        }
        s.cur = x;
        out.push(Action::SetAbsolute(x));
        self.last_dir = Some(Dir::Far);
        s.stage = Some(SeekStage::Moving { target: x, measure: true, issued: now });
    }

    fn seek_next(&mut self, mut s: Seek, now: Instant, out: &mut Vec<Action>) -> Phase {
        if let Some(x) = s.queue.pop_front() {
            self.seek_goto(&mut s, now, x, out);
            return Phase::Seek(s);
        }
        self.seek_decide(s, now, out)
    }

    /// Sin cresta cerca: rejilla gruesa. Si la nitidez subía hacia un lado hasta agotar el
    /// alcance, solo por ese lado (la cresta no puede estar en lo ya recorrido).
    fn seek_fallback(&mut self, mut s: Seek, now: Instant, out: &mut Vec<Action>) -> Phase {
        tracing::debug!(target: "camdalf_focus", "búsqueda local por posición sin cresta: rejilla");
        self.strategy = SearchStrategy::FullPosition;
        let mut pts = s.pts.clone();
        pts.sort_by(|a, b| a.0.total_cmp(&b.0));
        let ib = pts.iter().enumerate().max_by(|a, b| a.1 .1.total_cmp(&b.1 .1)).map_or(0, |x| x.0);
        let lo_v = pts.iter().map(|p| p.1).fold(f32::MAX, f32::min);
        let rising = pts.len() >= 3 && pts[ib].1 - lo_v >= (0.1 * pts[ib].1).max(5.0 * self.noise);
        let (lo, hi) = match pts.first().zip(pts.last()) {
            Some((_, l)) if rising && ib + 1 == pts.len() => (l.0, 1.0),
            Some((f, _)) if rising && ib == 0 => (0.0, f.0),
            _ => (0.0, 1.0),
        };
        self.seek_coarse(&mut s, lo, hi);
        self.seek_next(s, now, out)
    }

    fn seek_decide(&mut self, mut s: Seek, now: Instant, out: &mut Vec<Action>) -> Phase {
        let (h, min_step) = self.seek_steps();
        s.pts.sort_by(|a, b| a.0.total_cmp(&b.0));
        s.pts.dedup_by(|a, b| (a.0 - b.0).abs() < 1e-6);
        let n = s.pts.len();
        if n == 0 {
            return self.fail("No se pudo medir ninguna posición del foco", out);
        }
        let (ib, &(bx, bv)) = s
            .pts
            .iter()
            .enumerate()
            .max_by(|a, b| a.1 .1.total_cmp(&b.1 .1))
            .unwrap_or((0, &(0.0, 0.0)));
        let lo = s.pts.iter().map(|p| p.1).fold(f32::MAX, f32::min);
        // Ruido de un punto (mediana de 3): el del reposo inicial o el visto en la búsqueda.
        let sigma = self.noise.max(median(&s.spreads) / 3f32.sqrt());
        let flat = bv - lo < (0.15 * bv).max(6.0 * sigma);
        match s.mode {
            SeekMode::Final => {}
            SeekMode::Coarse => {
                if flat {
                    return self.fail("Curva de nitidez plana: poco contraste en la zona o escena muy oscura", out);
                }
                // Los puntos gruesos se midieron llegando por cualquier lado (la holgura los
                // desplaza): se vuelve a medir alrededor del mejor, desde abajo, como en la local.
                s.mode = SeekMode::Expand;
                s.x0 = bx;
                s.pts.clear();
                let mut q = vec![(bx - h).max(0.0), bx, (bx + h).min(1.0)];
                q.dedup_by(|a, b| (*a - *b).abs() < 1e-6);
                s.queue = q.into();
                return self.seek_next(s, now, out);
            }
            SeekMode::Expand => {
                let reach = (self.p.local_reach.as_secs_f64() / self.p.travel.as_secs_f64().max(1.0)) as f32;
                let at_end = (ib == n - 1 && bx >= 1.0) || (ib == 0 && bx <= 0.0);
                if flat && n >= 3 {
                    // Sin pendiente alrededor: no hay nada que seguir localmente.
                    return self.seek_fallback(s, now, out);
                }
                // Horquilla solo con una cresta clara (un máximo interior por ruido en una zona
                // plana engañaría al refinado).
                let clear = bv - lo >= (0.3 * bv).max(8.0 * sigma);
                if ib > 0 && ib + 1 < n && clear {
                    s.mode = SeekMode::Refine;
                } else if ib > 0 && ib + 1 < n {
                    return self.seek_fallback(s, now, out);
                } else if at_end && n >= 3 && {
                    // Cresta en un tope solo con subida clara y sostenida hacia él.
                    let mono = if ib == n - 1 { s.pts[n - 3].1 < s.pts[n - 2].1 } else { s.pts[2].1 < s.pts[1].1 };
                    mono && bv - lo > (0.3 * bv).max(8.0 * self.noise)
                } {
                    // Cresta en un tope del recorrido.
                    s.mode = SeekMode::Final;
                    s.best_final = bv;
                    self.seek_goto(&mut s, now, bx, out);
                    return Phase::Seek(s);
                } else {
                    // Ampliar hacia el lado que sube, con paso creciente; si está en un tope o
                    // fuera del alcance local, por el otro lado; si tampoco, rejilla completa.
                    let (first, last) = (s.pts[0].0, s.pts[n - 1].0);
                    // Paso casi constante: con pasos crecientes se salta una cresta estrecha.
                    let up_step = if n >= 2 { ((last - s.pts[n - 2].0) * 1.2).clamp(h, 1.5 * h) } else { h };
                    let down_step = if n >= 2 { ((s.pts[1].0 - first) * 1.2).clamp(h, 1.5 * h) } else { h };
                    let up = (last + if flat { 2.0 * h } else { up_step }).min(1.0);
                    let down = (first - if flat { 2.0 * h } else { down_step }).max(0.0);
                    let ok_up = up > last + 1e-4 && up - s.x0 <= reach;
                    let ok_down = down < first - 1e-4 && s.x0 - down <= reach;
                    // Solo hacia donde sube; si se agota el alcance subiendo, barrido completo.
                    let next = match (ib == n - 1, ok_up, ok_down) {
                        (true, true, _) => up,
                        (false, _, true) => down,
                        _ => return self.seek_fallback(s, now, out),
                    };
                    s.evals += 1;
                    self.seek_goto(&mut s, now, next, out);
                    return Phase::Seek(s);
                }
            }
            SeekMode::Refine => {}
        }
        // Refinado: parábola por el mejor y sus vecinos; si no avanza, sección áurea.
        if ib == 0 || ib + 1 >= n || s.evals >= 16 {
            s.mode = SeekMode::Final;
            s.best_final = bv;
            self.seek_goto(&mut s, now, bx, out);
            return Phase::Seek(s);
        }
        let (a, c) = (s.pts[ib - 1], s.pts[ib + 1]);
        let (x0, y0, x1, y1, x2, y2) = (a.0 as f64, a.1 as f64, bx as f64, bv as f64, c.0 as f64, c.1 as f64);
        let den = (x0 - x1) * (x0 - x2) * (x1 - x2);
        let qa = (x2 * (y1 - y0) + x1 * (y0 - y2) + x0 * (y2 - y1)) / den;
        let qb = (x2 * x2 * (y0 - y1) + x1 * x1 * (y2 - y0) + x0 * x0 * (y1 - y2)) / den;
        let mut v = if qa < 0.0 { (-qb / (2.0 * qa)) as f32 } else { bx };
        if c.0 - a.0 <= 4.0 * min_step {
            // Horquilla ya estrecha: ir al vértice (o al mejor) y comprobar.
            let target = if v > a.0 && v < c.0 { v } else { bx };
            s.mode = SeekMode::Final;
            s.best_final = bv;
            self.seek_goto(&mut s, now, target, out);
            return Phase::Seek(s);
        }
        let near = |x: f32| s.pts.iter().any(|p| (p.0 - x).abs() < 0.5 * min_step);
        // La parábola sobre una cresta estrecha y una horquilla ancha engaña: sección áurea
        // en el lado mayor si el vértice cae fuera, repite un punto o la horquilla es ancha.
        let wide = (c.0 - bx).max(bx - a.0) > 6.0 * h;
        if !(v > a.0 && v < c.0) || near(v) || wide {
            v = if c.0 - bx > bx - a.0 { bx + 0.382 * (c.0 - bx) } else { bx - 0.382 * (bx - a.0) };
        }
        if near(v) || (v - bx).abs() < 0.5 * min_step {
            s.mode = SeekMode::Final;
            s.best_final = bv;
            self.seek_goto(&mut s, now, bx, out);
            return Phase::Seek(s);
        }
        s.evals += 1;
        self.seek_goto(&mut s, now, v, out);
        Phase::Seek(s)
    }

    /// Distancia de preposicionado: más que la holgura, para llegar siempre subiendo.
    fn pre_margin(&self, h: f32) -> f32 {
        let travel = self.p.travel.as_secs_f64().max(0.1);
        h + (self.bl() / travel) as f32 * 1.5
    }

    fn on_seek(&mut self, mut s: Seek, now: Instant, sm: Option<Pt>, pos: Option<f32>, out: &mut Vec<Action>) -> Phase {
        match s.stage.take() {
            Some(SeekStage::Moving { target, measure, issued }) => {
                let arrived = pos.is_some_and(|p| (p - target).abs() <= self.p.pos_tolerance)
                    && now >= issued + Duration::from_millis(100);
                if arrived || now >= issued + self.p.move_timeout {
                    if !measure {
                        if let Some(x) = s.pending.take() {
                            s.cur = x;
                            out.push(Action::SetAbsolute(x));
                            s.stage = Some(SeekStage::Moving { target: x, measure: true, issued: now });
                            return Phase::Seek(s);
                        }
                        return self.seek_next(s, now, out);
                    }
                    s.stage = Some(SeekStage::Settle { target, since: now, vals: Vec::new() });
                } else {
                    s.stage = Some(SeekStage::Moving { target, measure, issued });
                }
                Phase::Seek(s)
            }
            Some(SeekStage::Settle { target, since, mut vals }) => {
                if let Some(p) = sm.filter(|p| p.t >= add(since, self.lat() + 0.1)) {
                    vals.push(p.v);
                }
                if vals.len() < 3 {
                    s.stage = Some(SeekStage::Settle { target, since, vals });
                    return Phase::Seek(s);
                }
                let fv = median(&vals);
                if s.mode == SeekMode::Final {
                    if fv >= 0.9 * s.best_final || s.final_try >= 1 {
                        return self.lock(now, fv, out);
                    }
                    // Peor de lo medido: volver al mejor punto medido (desde abajo) y aceptar.
                    s.final_try += 1;
                    let best = s.pts.iter().copied().max_by(|a, b| a.1.total_cmp(&b.1)).map_or(target, |p| p.0);
                    s.cur = 2.0;
                    self.seek_goto(&mut s, now, best, out);
                    return Phase::Seek(s);
                }
                s.pts.push((target, fv));
                s.spreads.push(1.4826 * mad(&vals, fv));
                self.seek_next(s, now, out)
            }
            None => self.seek_next(s, now, out),
        }
    }

    // ---------- calibración ----------

    fn on_calib(&mut self, mut c: Calib, now: Instant, raw: Option<Sample>, pos: Option<f32>, out: &mut Vec<Action>) -> Phase {
        // Con muestras brutas: la mediana retrasaría la detección un fotograma.
        let lat_guess = self.lat().max(1.0);
        let stage = std::mem::replace(&mut c.stage, CalStage::Still { since: now, vals: Vec::new() });
        match stage {
            CalStage::Still { since, mut vals } => {
                if let Some(s) = raw.filter(|s| s.t >= add(since, lat_guess)) {
                    vals.push(s.fv);
                }
                if vals.len() < 8 {
                    c.stage = CalStage::Still { since, vals };
                    return Phase::Calib(c);
                }
                let med = median(&vals);
                let thr = (4.0 * 1.4826 * mad(&vals, med)).max(0.06 * med);
                let dir = if c.kicked { c.dir.flip() } else { c.dir };
                self.drive(Some(dir), out);
                // Con lectura de posición: recorrido completo = tiempo de patada / fracción
                // recorrida, leída ya con el motor parado (al ordenar la patada aún no se movía).
                if c.kicked {
                    if let (Some(a), Some(b)) = (c.kick_pos, pos) {
                        let frac = (b - a).abs() as f64;
                        if frac > 0.01 {
                            c.travels.push(c.kick / frac);
                        }
                    }
                }
                c.kick_pos = if c.kicked { None } else { pos };
                c.stage = if c.kicked {
                    CalStage::Rev { t: now, med, thr, vals: Vec::new() }
                } else {
                    CalStage::Kick { t: now, med, thr, d: Detect::default() }
                };
                Phase::Calib(c)
            }
            CalStage::Kick { t, med, thr, mut d } => {
                d.feed(raw, t, med, thr);
                let detected = d.det.is_some_and(|x| now >= t + Duration::from_millis(700) && dt(now, x) >= 0.3);
                // En la 2ª vuelta se sale de la cola de la curva: puede no verse cambio, y no hace falta.
                let enough = c.round > 0 && now >= t + Duration::from_millis(1000);
                if detected || enough {
                    if let Some(x) = d.det {
                        c.lats.push(dt(x, t));
                    }
                    c.kick = dt(now, t);
                    self.drive(None, out);
                    c.kicked = true;
                    c.stage = CalStage::Still { since: now, vals: Vec::new() };
                    return Phase::Calib(c);
                }
                if now >= t + Duration::from_secs(3) {
                    return self.fail("La calibración no detecta respuesta del foco (¿poco contraste?)", out);
                }
                c.stage = CalStage::Kick { t, med, thr, d };
                Phase::Calib(c)
            }
            CalStage::Rev { t, med, thr, mut vals } => {
                // Vuelta atrás: se espera a ver pasar la cresta y se fecha su máximo.
                if let Some(s) = raw.filter(|s| s.t > t) {
                    vals.push((s.t, s.fv));
                }
                if let Some(t_pk) = crest_time(&vals, med, thr) {
                    self.drive(None, out);
                    let mut e = dt(t_pk, t) - c.kick;
                    if let Some((t_s, t_pk_prev)) = c.prev {
                        e -= dt(t_s, t_pk_prev);
                    }
                    c.es.push(e);
                    c.prev = Some((now, t_pk));
                    c.round += 1;
                    c.dir = c.dir.flip();
                    c.kicked = false;
                    if c.round >= 2 {
                        return self.finish_calib(c, now, out);
                    }
                    c.stage = CalStage::Still { since: now, vals: Vec::new() };
                    return Phase::Calib(c);
                }
                if now >= t + Duration::from_secs(7) {
                    return self.fail("La calibración no ve volver la nitidez al invertir el sentido (holgura > 5 s?)", out);
                }
                c.stage = CalStage::Rev { t, med, thr, vals };
                Phase::Calib(c)
            }
        }
    }

    fn finish_calib(&mut self, c: Calib, now: Instant, out: &mut Vec<Action>) -> Phase {
        let avg = |v: &[f64]| if v.is_empty() { 0.0 } else { v.iter().sum::<f64>() / v.len() as f64 };
        // Dos ecuaciones: E0 = L + B, E1 = 2L + B (no depende del umbral de detección).
        let (mut l, mut b) = match c.es.as_slice() {
            [e0, e1] => (e1 - e0, 2.0 * e0 - e1),
            _ => (f64::NAN, f64::NAN),
        };
        if !(0.02..3.0).contains(&l) || !(-0.1..3.0).contains(&b) {
            tracing::warn!(target: "camdalf_focus", "calibración por crestas incoherente (L={l:.3} B={b:.3}); uso el umbral");
            l = avg(&c.lats);
            b = c.es.first().map_or(0.0, |e0| e0 - l);
        }
        let b = b.max(0.0);
        let cal = Calibration {
            latency_ms: (l * 1000.0).round().max(1.0) as u32,
            backlash_ms: (b * 1000.0).round().max(1.0) as u32,
            travel_ms: {
                let mut t = c.travels.clone();
                t.sort_by(|a, b| a.total_cmp(b));
                t.get(t.len() / 2).filter(|x| (2.0..600.0).contains(*x)).map_or(0, |x| (x * 1000.0).round() as u32)
            },
        };
        if cal.travel_ms > 0 {
            self.p.travel = Duration::from_millis(cal.travel_ms as u64);
            self.p.travel_known = true;
        }
        tracing::info!(target: "camdalf_focus", "calibración: {cal:?} (umbral L={:?}, E={:?})", c.lats, c.es);
        self.calibration = Some(cal);
        self.p.latency = Duration::from_millis(cal.latency_ms as u64);
        self.p.backlash = Duration::from_millis(cal.backlash_ms as u64);
        self.p.latency_known = true;
        self.p.backlash_known = true;
        self.p.first_dir = self.last_dir.unwrap_or(Dir::Near);
        // Volver a enfocar con los valores nuevos.
        self.drive(None, out);
        self.t_af = now;
        self.repasses = 0;
        self.scan_max = 0.0;
        self.note = "";
        self.med = Med3::default();
        self.p.idle_for = Duration::ZERO;
        Phase::Baseline { vals: Vec::new(), lumas: Vec::new() }
    }
}

/// Instante del máximo de una cresta ya pasada: media de 3 centrada, cresta clara (> 3 umbrales
/// sobre el reposo) y caída posterior por debajo de la mitad; parábola por mínimos cuadrados
/// sobre las muestras de la parte alta.
fn crest_time(vals: &[(Instant, f32)], base: f32, thr: f32) -> Option<Instant> {
    let n = vals.len();
    if n < 5 {
        return None;
    }
    let sm: Vec<f32> = (1..n - 1).map(|i| (vals[i - 1].1 + vals[i].1 + vals[i + 1].1) / 3.0).collect();
    let (im, m) = sm.iter().copied().enumerate().fold((0, f32::MIN), |a, (i, v)| if v > a.1 { (i, v) } else { a });
    let rise = m - base;
    if rise <= 3.0 * thr || *sm.last()? > base + 0.5 * rise || im + 1 >= sm.len() {
        return None;
    }
    let hi = base + 0.6 * rise;
    let (mut a, mut b) = (im, im);
    while a > 0 && sm[a - 1] >= hi {
        a -= 1;
    }
    while b + 1 < sm.len() && sm[b + 1] >= hi {
        b += 1;
    }
    // Índices de `sm` -> de `vals` (+1), con una muestra más a cada lado.
    let (lo, up) = (a, (b + 2).min(n - 1));
    let t0 = vals[im + 1].0;
    let pts: Vec<(f64, f64)> = vals[lo..=up].iter().map(|p| (dt(p.0, t0), p.1 as f64)).collect();
    let vertex = quad_vertex(&pts).filter(|x| x.abs() <= 0.5);
    Some(add(t0, vertex.unwrap_or(0.0)))
}

/// Vértice de la parábola ajustada por mínimos cuadrados (si es cóncava).
fn quad_vertex(pts: &[(f64, f64)]) -> Option<f64> {
    if pts.len() < 3 {
        return None;
    }
    let mut s = [0.0f64; 5];
    let mut sy = [0.0f64; 3];
    for &(x, y) in pts {
        let mut xp = 1.0;
        for (k, sk) in s.iter_mut().enumerate() {
            *sk += xp;
            if k < 3 {
                sy[k] += xp * y;
            }
            xp *= x;
        }
    }
    // Normales para y = c0 + c1 x + c2 x² (Cramer).
    let m = [[s[0], s[1], s[2]], [s[1], s[2], s[3]], [s[2], s[3], s[4]]];
    let det3 = |m: [[f64; 3]; 3]| {
        m[0][0] * (m[1][1] * m[2][2] - m[1][2] * m[2][1]) - m[0][1] * (m[1][0] * m[2][2] - m[1][2] * m[2][0])
            + m[0][2] * (m[1][0] * m[2][1] - m[1][1] * m[2][0])
    };
    let d = det3(m);
    if d.abs() < 1e-12 {
        return None;
    }
    let col = |k: usize| {
        let mut mm = m;
        for r in 0..3 {
            mm[r][k] = sy[r];
        }
        det3(mm) / d
    };
    let (c1, c2) = (col(1), col(2));
    (c2 < 0.0).then(|| -c1 / (2.0 * c2))
}

fn wmean(v: &[(f64, f64)]) -> f64 {
    let sw: f64 = v.iter().map(|x| x.1).sum();
    if sw <= 0.0 {
        return v.iter().map(|x| x.0).sum::<f64>() / v.len().max(1) as f64;
    }
    v.iter().map(|x| x.0 * x.1).sum::<f64>() / sw
}

struct ScanStats {
    /// Serie suavizada (media de 3 sobre la mediana de 3).
    sm: Vec<f32>,
    /// Ruido estimado de la serie suavizada.
    noise_smooth: f32,
    m: f32,
    idx_max: usize,
    m_pre: f32,
    start: f32,
    cur: f32,
    prev: f32,
    len: usize,
    peak_sig: bool,
}

impl ScanStats {
    /// `noise` absoluto y `noise_rel` relativo, ambos del reposo inicial.
    fn of(log: &[Pt], raw: &[f32], noise: f32, noise_rel: f32, min_rise: f32) -> ScanStats {
        let n = log.len();
        // Media de 3 sobre la mediana de 3: los extremos no deben salir de un pico de ruido.
        let sm: Vec<f32> = (0..n)
            .map(|i| {
                if i == 0 || i + 1 >= n {
                    log[i].v
                } else {
                    (log[i - 1].v + log[i].v + log[i + 1].v) / 3.0
                }
            })
            .collect();
        let mut idx_max = 0;
        let mut m = f32::MIN;
        for (i, &v) in sm.iter().enumerate() {
            if v > m {
                m = v;
                idx_max = i;
            }
        }
        let m_pre = sm[..n.min(idx_max + 1)].iter().copied().fold(f32::MAX, f32::min);
        let start = if n >= 3 { median(&[log[0].v, log[1].v, log[2].v]) } else { log.first().map_or(0.0, |p| p.v) };
        let cur = log.last().map_or(0.0, |p| p.v);
        let prev = if n >= 2 { log[n - 2].v } else { cur };
        // Ruido bruto por diferencias sucesivas (robusto a la pendiente): mediana|d| = 0.954 sigma.
        let tail = &raw[raw.len().saturating_sub(40)..];
        let diffs: Vec<f32> = tail.windows(2).map(|w| (w[1] - w[0]).abs()).collect();
        let raw_sigma = if diffs.len() >= 5 { median(&diffs) / 0.954 } else { 0.0 };
        // La serie suavizada tiene ~la mitad de ruido que la bruta.
        let noise_smooth = noise.max(0.5 * raw_sigma);
        // Umbral alto a propósito: en un barrido largo el ruido produce extremos de varios sigma.
        let typical = median(&sm);
        let peak_sig = n > 0
            && m - m_pre > (min_rise * m).max(10.0 * noise_smooth).max(6.0 * noise_rel * m)
            && m >= 1.3 * typical;
        ScanStats { sm, noise_smooth, m, idx_max, m_pre, start, cur, prev, len: n, peak_sig }
    }

    fn crest_passed(&self) -> bool {
        let half = self.m_pre + 0.5 * (self.m - self.m_pre);
        self.peak_sig && self.idx_max + 2 < self.len && self.cur < half && self.prev < half
    }

    /// `frac`: fracción del valor inicial por debajo de la cual se da por bajada.
    fn fell_from_start(&self, noise: f32, frac: f32) -> bool {
        let lim = frac * self.start;
        let n = self.sm.len();
        // Tres puntos suavizados seguidos por debajo: no basta un bache de ruido.
        let low3 = n >= 3 && self.sm[n - 3..].iter().all(|v| *v < lim);
        self.len >= 4
            && low3
            && !self.peak_sig
            && self.cur < lim
            && self.prev < lim
            && self.start - self.cur > 5.0 * noise
    }
}
