//! Lógica de modos sin hilos: recibe órdenes y muestras con un reloj inyectado
//! y produce órdenes al actuador. El hilo de `FocusEngine` solo la alimenta.

use crate::algo::{AfParams, AfRun, Action, Dir, RunEnd, Sample};
use crate::status::{mode_availability, Calibration, FocusState, FocusStatus, SearchStrategy};
use camdalf_core::{FocusCaps, FocusDrive, FocusMode, FocusSettings, Roi};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NudgeSize {
    Fine,
    Medium,
    Coarse,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Command {
    SetMode(FocusMode),
    Hold { dir: Dir, speed: f32 },
    Release,
    Nudge { dir: Dir, size: NudgeSize },
    SetAbsolute(f32),
    /// Zona del operador (None = volver al centro).
    SetRoi(Option<Roi>),
    TriggerNow,
    Abort,
    Calibrate,
    /// Barrido de extremo a extremo bajo demanda (sobre la zona del modo actual).
    FullSweep,
    UpdateSettings(FocusSettings),
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct MotionSnapshot {
    pub moving: bool,
    pub zooming: bool,
    pub last_end: Option<Instant>,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct TickInput {
    pub sample: Option<Sample>,
    pub motion: MotionSnapshot,
    pub position: Option<f32>,
}

#[derive(Debug, Clone)]
pub struct EngineConfig {
    /// Retardo supuesto mientras no haya calibración.
    pub default_latency_ms: u32,
    /// Holgura supuesta en el AF mientras no haya calibración (en manual no se compensa sin calibrar).
    pub default_backlash_ms: u32,
    /// Recorrido supuesto si `FocusSettings::travel_ms` es 0 (las placas XM rondan 20 s).
    pub travel_ms: u32,
    /// Espera tras un zoom en AfterMove si `FocusSettings::zoom_settle_ms` es 0.
    pub zoom_settle_ms: u32,
    /// Espera tras parar el PTZ en un "un toque" disparado durante un movimiento.
    pub one_push_settle_ms: u32,
    pub af_speed: f32,
    /// Pasos manuales fino/medio/grueso.
    pub nudge_ms: [u32; 3],
    pub camera_af_timeout_ms: u32,
    /// AfterMove: no reenfocar tras un paneo si el último enfoque es reciente y la nitidez cae menos de esto.
    pub refocus_skip_s: u32,
    pub refocus_skip_drop: f32,
    /// Resto de parámetros del algoritmo (latencia/holgura/velocidad se sobrescriben).
    pub af: AfParams,
}

impl Default for EngineConfig {
    fn default() -> Self {
        EngineConfig {
            default_latency_ms: 600,
            default_backlash_ms: 500,
            travel_ms: 20_000,
            zoom_settle_ms: 8_000,
            one_push_settle_ms: 500,
            af_speed: 1.0,
            nudge_ms: [100, 250, 600],
            camera_af_timeout_ms: 6_000,
            refocus_skip_s: 30,
            refocus_skip_drop: 0.15,
            af: AfParams::default(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Purpose {
    OnePush,
    Roi,
    AfterMove,
    Calibrate,
    Sweep,
}

#[derive(Debug)]
enum Auto {
    None,
    CameraAf,
    CameraWait { native: bool, since: Instant, until: Instant, vals: Vec<f32> },
    Settle { deadline: Option<Instant>, purpose: Purpose, zoomed: bool },
    Run { run: Box<AfRun>, purpose: Purpose, started: Instant },
}

#[derive(Debug, Default)]
struct Manual {
    held: Option<(Dir, f32)>,
    pulse: Option<(Dir, Instant)>,
    deferred: Option<(Dir, NudgeSize)>,
}

pub struct Controller {
    cfg: EngineConfig,
    settings: FocusSettings,
    caps: FocusCaps,
    mode: FocusMode,
    roi: Option<Roi>,
    auto: Auto,
    manual: Manual,
    cur_drive: FocusDrive,
    last_dir: Option<Dir>,
    motion: MotionSnapshot,
    handled_end: Option<Instant>,
    zoom_seen: bool,
    last_pos: Option<f32>,
    fv_hist: [f32; 3],
    fv_n: usize,
    luma: f32,
    locked: Option<(Instant, f32)>,
    state: FocusState,
    message: String,
    progress: f32,
    best_fv: f32,
    last_run: Option<Duration>,
    pending_calibration: Option<Calibration>,
    pending_motion: Option<MotionSnapshot>,
    strategy: Option<SearchStrategy>,
    /// Última vez que el motor de foco se movió o se paró tras moverse (None = nunca).
    last_motion_cmd: Option<Instant>,
    now: Option<Instant>,
}

impl Controller {
    pub fn new(caps: FocusCaps, settings: FocusSettings, cfg: EngineConfig) -> Controller {
        Controller {
            cfg,
            settings,
            caps,
            mode: FocusMode::Manual,
            roi: None,
            auto: Auto::None,
            manual: Manual::default(),
            cur_drive: FocusDrive::Stop,
            last_dir: None,
            motion: MotionSnapshot::default(),
            handled_end: None,
            zoom_seen: false,
            last_pos: None,
            fv_hist: [0.0; 3],
            fv_n: 0,
            luma: 0.0,
            locked: None,
            state: FocusState::Idle,
            message: "Manual".into(),
            progress: 0.0,
            best_fv: 0.0,
            last_run: None,
            pending_calibration: None,
            pending_motion: None,
            strategy: None,
            last_motion_cmd: None,
            now: None,
        }
    }

    pub fn mode(&self) -> FocusMode {
        self.mode
    }

    pub fn state(&self) -> FocusState {
        self.state
    }

    pub fn message(&self) -> &str {
        &self.message
    }

    pub fn settings(&self) -> &FocusSettings {
        &self.settings
    }

    /// Calibración terminada pendiente de guardar (se consume).
    pub fn take_calibration(&mut self) -> Option<Calibration> {
        self.pending_calibration.take()
    }

    /// Zona sobre la que debe medir el hilo de métrica.
    pub fn metric_roi(&self) -> Roi {
        let center = Roi::CENTER;
        match &self.auto {
            Auto::Run { purpose: Purpose::OnePush, .. } | Auto::Settle { purpose: Purpose::OnePush, .. } => center,
            _ if self.mode == FocusMode::OnePush => center,
            _ => self.roi.unwrap_or(center),
        }
    }

    fn latency(&self) -> u32 {
        if self.settings.latency_ms > 0 { self.settings.latency_ms } else { self.cfg.default_latency_ms }
    }

    fn backlash_af(&self) -> u32 {
        if self.settings.backlash_ms > 0 { self.settings.backlash_ms } else { self.cfg.default_backlash_ms }
    }

    pub fn status(&self) -> FocusStatus {
        FocusStatus {
            mode: self.mode,
            state: self.state,
            message: self.message.clone(),
            progress: self.progress,
            fv: self.fv_now(),
            best_fv: self.best_fv,
            luma: self.luma,
            last_run: self.last_run,
            latency_ms: self.latency(),
            backlash_ms: self.backlash_af(),
            calibrated: self.settings.latency_ms > 0 && self.settings.backlash_ms > 0,
            roi: self.metric_roi(),
            caps: self.caps,
            strategy: self.strategy,
            ..FocusStatus::default()
        }
    }

    fn fv_now(&self) -> f32 {
        if self.fv_n >= 3 {
            crate::algo::median(&self.fv_hist)
        } else if self.fv_n > 0 {
            self.fv_hist[(self.fv_n - 1) % 3]
        } else {
            0.0
        }
    }

    fn set_state(&mut self, st: FocusState, msg: impl Into<String>) {
        self.state = st;
        self.message = msg.into();
    }

    fn emit(&mut self, a: Action, out: &mut Vec<Action>) {
        if matches!(a, Action::SetAbsolute(_)) {
            self.last_motion_cmd = self.now;
        }
        if let Action::Drive(d) = a {
            if d == self.cur_drive {
                return;
            }
            self.last_motion_cmd = self.now;
            self.cur_drive = d;
            if let Some(dir) = Dir::of(d) {
                self.last_dir = Some(dir);
            }
        }
        out.push(a);
    }

    /// Stop sin deduplicar: en cada salida de una pasada.
    fn force_stop(&mut self, out: &mut Vec<Action>) {
        if self.cur_drive != FocusDrive::Stop {
            self.last_motion_cmd = self.now;
        }
        self.cur_drive = FocusDrive::Stop;
        out.push(Action::Drive(FocusDrive::Stop));
    }

    /// Próximo instante en que hay que llamar a `tick` aunque no lleguen muestras.
    pub fn next_deadline(&self) -> Option<Instant> {
        let mut d: Option<Instant> = self.manual.pulse.map(|p| p.1);
        let mut take = |x: Option<Instant>| {
            if let Some(x) = x {
                d = Some(d.map_or(x, |y: Instant| y.min(x)));
            }
        };
        match &self.auto {
            Auto::Run { run, .. } => take(run.deadline()),
            Auto::Settle { deadline, .. } => take(*deadline),
            Auto::CameraWait { until, .. } => take(Some(*until)),
            _ => {}
        }
        d
    }

    fn abort_auto(&mut self, out: &mut Vec<Action>) {
        match std::mem::replace(&mut self.auto, Auto::None) {
            Auto::Run { mut run, .. } => {
                let mut tmp = Vec::new();
                run.abort(&mut tmp);
                self.force_stop(out);
            }
            Auto::CameraWait { native: false, .. } => {
                out.push(Action::CameraAf(false));
                self.force_stop(out);
            }
            Auto::CameraWait { .. } => self.force_stop(out),
            _ => {}
        }
        self.progress = 0.0;
    }

    pub fn command(&mut self, now: Instant, cmd: Command, out: &mut Vec<Action>) {
        self.now = Some(now);
        match cmd {
            Command::SetMode(m) => self.enter_mode(now, m, out),
            Command::Hold { dir, speed } => {
                self.manual_takeover(out);
                self.manual.pulse = None;
                self.manual.held = Some((dir, speed.clamp(0.0, 1.0)));
                self.apply_manual(out);
            }
            Command::Release => {
                self.manual.held = None;
                if self.manual.pulse.is_none() {
                    self.emit(Action::Drive(FocusDrive::Stop), out);
                }
                if self.state == FocusState::Manual {
                    self.set_state(FocusState::Idle, "Manual");
                }
            }
            Command::Nudge { dir, size } => {
                self.manual_takeover(out);
                self.manual.held = None;
                if self.motion.zooming {
                    self.manual.deferred = Some((dir, size));
                    self.message = "Foco en espera: no se mueve durante el zoom".into();
                } else {
                    self.start_nudge(now, dir, size, out);
                }
            }
            Command::SetAbsolute(p) => {
                if self.caps.absolute {
                    self.manual_takeover(out);
                    self.manual = Manual::default();
                    self.last_motion_cmd = Some(now);
                    out.push(Action::SetAbsolute(p.clamp(0.0, 1.0)));
                } else {
                    self.message = "La cámara no admite posición absoluta de foco".into();
                }
            }
            Command::SetRoi(r) => {
                self.roi = r;
                if self.mode == FocusMode::SoftwareRoi && r.is_some() {
                    self.start_oneshot(now, Purpose::Roi, out);
                }
            }
            Command::TriggerNow => {
                let p = match self.mode {
                    FocusMode::SoftwareRoi => Purpose::Roi,
                    FocusMode::AfterMove => Purpose::AfterMove,
                    _ => Purpose::OnePush,
                };
                if p == Purpose::Roi && self.roi.is_none() {
                    self.set_state(FocusState::Idle, "Marca una zona en el vídeo para enfocar");
                } else {
                    self.start_oneshot(now, p, out);
                }
            }
            Command::Abort => {
                self.abort_auto(out);
                self.manual = Manual::default();
                self.force_stop(out);
                if self.mode == FocusMode::CameraAuto && self.caps.camera_af {
                    self.auto = Auto::CameraAf;
                    self.set_state(FocusState::CameraAf, "AF de la cámara activo");
                } else {
                    self.set_state(FocusState::Idle, "Cancelado");
                }
            }
            Command::Calibrate => {
                if !self.caps.continuous {
                    self.set_state(
                        FocusState::Unavailable,
                        "La calibración necesita movimiento continuo del foco",
                    );
                } else {
                    self.start_oneshot(now, Purpose::Calibrate, out);
                }
            }
            Command::FullSweep => {
                if !(self.caps.continuous || self.caps.absolute) {
                    self.set_state(FocusState::Unavailable, "La cámara no permite mover el foco");
                } else {
                    self.start_oneshot(now, Purpose::Sweep, out);
                }
            }
            Command::UpdateSettings(s) => {
                self.settings = s;
            }
        }
    }

    /// Capacidades nuevas (la cámara acaba de conectar o cambió de canal).
    pub fn set_caps(&mut self, now: Instant, caps: FocusCaps, out: &mut Vec<Action>) {
        if caps == self.caps {
            return;
        }
        let gained_af = caps.camera_af && !self.caps.camera_af;
        self.caps = caps;
        match mode_availability(caps, self.mode) {
            Err(why) => {
                self.abort_auto(out);
                self.force_stop(out);
                self.set_state(FocusState::Unavailable, why);
            }
            Ok(()) if self.mode == FocusMode::CameraAuto && gained_af => {
                self.enter_mode(now, FocusMode::CameraAuto, out);
            }
            // Sin lanzar una pasada de AF por el mero hecho de conectar.
            Ok(()) if self.state == FocusState::Unavailable => {
                self.set_state(FocusState::Idle, "Listo");
            }
            Ok(()) => {}
        }
    }

    fn enter_mode(&mut self, now: Instant, m: FocusMode, out: &mut Vec<Action>) {
        self.abort_auto(out);
        self.manual = Manual::default();
        self.force_stop(out);
        let prev = self.mode;
        self.mode = m;
        if prev == FocusMode::CameraAuto && m != FocusMode::CameraAuto && self.caps.camera_af {
            out.push(Action::CameraAf(false));
        }
        if let Err(why) = mode_availability(self.caps, m) {
            self.set_state(FocusState::Unavailable, why);
            return;
        }
        match m {
            FocusMode::CameraAuto => {
                out.push(Action::CameraAf(true));
                self.auto = Auto::CameraAf;
                self.set_state(FocusState::CameraAf, "AF de la cámara activo");
            }
            FocusMode::Manual => {
                if self.caps.camera_af && prev != FocusMode::Manual {
                    // Que el AF de la cámara no pelee con el operador.
                    out.push(Action::CameraAf(false));
                }
                self.set_state(FocusState::Idle, "Manual");
            }
            FocusMode::OnePush => self.start_oneshot(now, Purpose::OnePush, out),
            FocusMode::SoftwareRoi => {
                if self.roi.is_some() {
                    self.start_oneshot(now, Purpose::Roi, out);
                } else {
                    self.set_state(FocusState::Idle, "Marca una zona en el vídeo para enfocar");
                }
            }
            FocusMode::AfterMove => {
                self.handled_end = self.motion.last_end;
                self.zoom_seen = false;
                self.set_state(FocusState::Idle, "Reenfoque tras movimiento: armado");
            }
        }
    }

    fn manual_takeover(&mut self, out: &mut Vec<Action>) {
        let was_running = matches!(self.auto, Auto::Run { .. } | Auto::Settle { .. } | Auto::CameraWait { .. });
        self.abort_auto(out);
        if self.mode == FocusMode::CameraAuto {
            // Mover el foco a mano apaga el AF de la cámara (ONVIF Move lo hace igualmente).
            if self.caps.camera_af {
                out.push(Action::CameraAf(false));
            }
            self.mode = FocusMode::Manual;
        }
        self.auto = Auto::None;
        let msg = if was_running { "Manual (pasada automática cancelada)" } else { "Manual" };
        self.set_state(FocusState::Manual, msg);
    }

    fn start_nudge(&mut self, now: Instant, dir: Dir, size: NudgeSize, out: &mut Vec<Action>) {
        let base = self.cfg.nudge_ms[size as usize] as u64;
        // En manual solo se compensa la holgura calibrada: un valor supuesto daría saltos.
        let comp = if self.settings.backlash_ms > 0 && self.last_dir.is_some_and(|d| d != dir) {
            self.settings.backlash_ms as u64
        } else {
            0
        };
        let until = match self.manual.pulse {
            Some((d, until)) if d == dir => (until + Duration::from_millis(base)).min(now + Duration::from_millis(1500)),
            _ => now + Duration::from_millis(base + comp),
        };
        self.manual.pulse = Some((dir, until));
        let speed = self.settings.speed.clamp(0.05, 1.0);
        self.emit(Action::Drive(dir.drive(speed)), out);
    }

    fn apply_manual(&mut self, out: &mut Vec<Action>) {
        if self.motion.zooming {
            self.emit(Action::Drive(FocusDrive::Stop), out);
            return;
        }
        if let Some((dir, speed)) = self.manual.held {
            self.emit(Action::Drive(dir.drive(speed)), out);
        }
    }

    fn manual_active(&self) -> bool {
        self.manual.held.is_some() || self.manual.pulse.is_some() || self.manual.deferred.is_some()
    }

    fn start_oneshot(&mut self, now: Instant, purpose: Purpose, out: &mut Vec<Action>) {
        self.abort_auto(out);
        self.manual = Manual::default();
        self.force_stop(out);
        let m = self.pending_motion.unwrap_or(self.motion);
        if m.moving || m.zooming {
            self.auto = Auto::Settle { deadline: None, purpose, zoomed: m.zooming };
            self.set_state(FocusState::WaitingSettle, "Esperando a que termine el movimiento");
            return;
        }
        self.launch(now, purpose, out);
    }

    fn launch(&mut self, now: Instant, purpose: Purpose, out: &mut Vec<Action>) {
        let camera_path = matches!(purpose, Purpose::OnePush | Purpose::AfterMove);
        if camera_path && self.caps.native_one_push {
            out.push(Action::NativeOnePush);
            self.start_camera_wait(now, true);
            return;
        }
        if camera_path && self.caps.camera_af {
            out.push(Action::CameraAf(true));
            self.start_camera_wait(now, false);
            return;
        }
        let readback = self.caps.absolute && self.last_pos.is_some();
        if !self.caps.continuous && !readback {
            self.set_state(FocusState::Unavailable, "No se puede mover el foco en esta cámara");
            return;
        }
        let mut p = self.cfg.af.clone();
        p.latency = Duration::from_millis(self.latency() as u64);
        p.backlash = Duration::from_millis(self.backlash_af() as u64);
        p.latency_known = self.settings.latency_ms > 0;
        p.backlash_known = self.settings.backlash_ms > 0;
        p.speed = self.cfg.af_speed;
        let travel = if self.settings.travel_ms > 0 { self.settings.travel_ms } else { self.cfg.travel_ms };
        p.travel = Duration::from_millis(travel as u64);
        p.travel_known = self.settings.travel_ms > 0;
        p.full_sweep = purpose == Purpose::Sweep;
        p.use_readback = readback;
        p.first_dir = self.last_dir.unwrap_or(Dir::Near);
        p.calibrate = purpose == Purpose::Calibrate;
        // Sin registro de movimiento (arranque), se supone parado desde hace mucho.
        p.idle_for = self.last_motion_cmd.map_or(Duration::from_secs(3600), |t| now.saturating_duration_since(t));
        self.best_fv = 0.0;
        let run = Box::new(AfRun::new(p, now));
        self.strategy = Some(run.strategy());
        let (st, msg, prog) = run.report();
        self.set_state(st, msg);
        self.progress = prog;
        self.auto = Auto::Run { run, purpose, started: now };
    }

    fn start_camera_wait(&mut self, now: Instant, native: bool) {
        self.strategy = Some(SearchStrategy::Camera);
        let until = now + Duration::from_millis(self.cfg.camera_af_timeout_ms as u64);
        self.auto = Auto::CameraWait { native, since: now, until, vals: Vec::new() };
        let msg = if native { "AF de un toque de la cámara" } else { "AF de la cámara (un toque)" };
        self.set_state(FocusState::Refining, msg);
        self.progress = 0.3;
    }

    /// Actualiza el estado del PTZ antes de aplicar órdenes (para que un "un toque" pedido
    /// con la cámara en movimiento espere en vez de arrancar y abortar).
    pub fn observe_motion(&mut self, m: MotionSnapshot) {
        self.pending_motion = Some(m);
    }

    pub fn tick(&mut self, now: Instant, inp: TickInput, out: &mut Vec<Action>) {
        self.now = Some(now);
        self.pending_motion = None;
        let was_zooming = self.motion.zooming;
        self.motion = inp.motion;
        if inp.position.is_some() {
            self.last_pos = inp.position;
        }
        if let Some(s) = inp.sample {
            self.fv_hist[self.fv_n % 3] = s.fv;
            self.fv_n += 1;
            self.luma = s.luma;
        }

        // Manual: nunca mover el foco durante un zoom.
        if inp.motion.zooming && self.manual_active() && self.cur_drive != FocusDrive::Stop {
            self.emit(Action::Drive(FocusDrive::Stop), out);
        } else if was_zooming && !inp.motion.zooming {
            if let Some((dir, size)) = self.manual.deferred.take() {
                self.start_nudge(now, dir, size, out);
            } else {
                self.apply_manual(out);
            }
        }
        if let Some((_, until)) = self.manual.pulse {
            if now >= until {
                self.manual.pulse = None;
                self.emit(Action::Drive(FocusDrive::Stop), out);
                self.apply_manual(out);
                if self.manual.held.is_none() && self.state == FocusState::Manual {
                    self.set_state(FocusState::Idle, "Manual");
                }
            }
        }

        let auto = std::mem::replace(&mut self.auto, Auto::None);
        self.auto = match auto {
            Auto::Run { run, purpose, started } => self.tick_run(now, inp, run, purpose, started, out),
            Auto::Settle { deadline, purpose, zoomed } => self.tick_settle(now, deadline, purpose, zoomed, out),
            Auto::CameraWait { native, since, until, mut vals } => {
                if inp.motion.moving || inp.motion.zooming {
                    if !native {
                        out.push(Action::CameraAf(false));
                    }
                    self.after_interrupt(out)
                } else {
                    let from = since + Duration::from_millis(self.latency() as u64 + 800);
                    if let Some(s) = inp.sample.filter(|s| s.t >= from) {
                        vals.push(s.fv);
                        if vals.len() > 8 {
                            vals.remove(0);
                        }
                    }
                    // Un tramo plano y desenfocado de la curva también es "estable":
                    // hay que dar tiempo al AF de la cámara antes de fiarse.
                    let dwelt = now >= since + Duration::from_millis(self.latency() as u64 + 3000);
                    let stable = dwelt && vals.len() >= 8 && {
                        let mx = vals.iter().copied().fold(f32::MIN, f32::max);
                        let mn = vals.iter().copied().fold(f32::MAX, f32::min);
                        let md = crate::algo::median(&vals);
                        md > 0.0 && (mx - mn) / md < 0.08
                    };
                    if stable || now >= until {
                        if !native {
                            out.push(Action::CameraAf(false));
                        }
                        let fv = self.fv_now();
                        self.locked = Some((now, fv));
                        self.last_run = Some(now.saturating_duration_since(since));
                        let msg = if stable {
                            "Enfocado por la cámara y bloqueado"
                        } else {
                            "La cámara no se estabilizó a tiempo; foco bloqueado donde quedó"
                        };
                        self.set_state(FocusState::Locked, msg);
                        self.progress = 1.0;
                        Auto::None
                    } else {
                        Auto::CameraWait { native, since, until, vals }
                    }
                }
            }
            Auto::CameraAf => Auto::CameraAf,
            Auto::None => self.tick_arming(now, out),
        };
    }

    fn after_interrupt(&mut self, out: &mut Vec<Action>) -> Auto {
        self.force_stop(out);
        self.progress = 0.0;
        if self.mode == FocusMode::AfterMove {
            self.set_state(FocusState::WaitingSettle, "Movimiento detectado: reenfoque en espera");
            Auto::Settle { deadline: None, purpose: Purpose::AfterMove, zoomed: self.motion.zooming }
        } else {
            self.set_state(FocusState::Failed, "Enfoque interrumpido: la cámara se ha movido");
            Auto::None
        }
    }

    fn tick_run(
        &mut self,
        now: Instant,
        inp: TickInput,
        mut run: Box<AfRun>,
        purpose: Purpose,
        started: Instant,
        out: &mut Vec<Action>,
    ) -> Auto {
        if inp.motion.moving || inp.motion.zooming {
            let mut tmp = Vec::new();
            run.abort(&mut tmp);
            return self.after_interrupt(out);
        }
        let mut tmp = Vec::new();
        run.step(now, inp.sample, inp.position, &mut tmp);
        for a in tmp {
            self.emit(a, out);
        }
        self.best_fv = self.best_fv.max(run.best_fv());
        self.strategy = Some(run.strategy());
        let Some(end) = run.finished().cloned() else {
            let (st, msg, prog) = run.report();
            if st != self.state || msg != self.message {
                self.set_state(st, msg);
            }
            self.progress = prog;
            return Auto::Run { run, purpose, started };
        };
        self.force_stop(out);
        if let Some(d) = run.last_dir() {
            self.last_dir = Some(d);
        }
        self.last_run = Some(now.saturating_duration_since(started));
        self.progress = 1.0;
        if let Some(c) = run.calibration() {
            self.settings.latency_ms = c.latency_ms;
            self.settings.backlash_ms = c.backlash_ms;
            if c.travel_ms > 0 {
                self.settings.travel_ms = c.travel_ms;
            }
            self.pending_calibration = Some(c);
        }
        match end {
            RunEnd::Locked { fv, message } => {
                self.locked = Some((now, fv));
                self.set_state(FocusState::Locked, message);
            }
            RunEnd::Failed(msg) => {
                self.locked = None;
                self.set_state(FocusState::Failed, msg);
            }
            RunEnd::Aborted => self.set_state(FocusState::Idle, "Cancelado"),
        }
        Auto::None
    }

    fn tick_settle(
        &mut self,
        now: Instant,
        deadline: Option<Instant>,
        purpose: Purpose,
        zoomed: bool,
        out: &mut Vec<Action>,
    ) -> Auto {
        let m = self.motion;
        if m.moving || m.zooming {
            if deadline.is_some() || self.state != FocusState::WaitingSettle {
                self.set_state(FocusState::WaitingSettle, "Esperando a que termine el movimiento");
            }
            return Auto::Settle { deadline: None, purpose, zoomed: zoomed || m.zooming };
        }
        let deadline = match deadline {
            Some(d) => d,
            None => {
                let end = m.last_end.unwrap_or(now).min(now);
                let ms = match purpose {
                    Purpose::AfterMove if zoomed => {
                        let z = if self.settings.zoom_settle_ms > 0 { self.settings.zoom_settle_ms } else { self.cfg.zoom_settle_ms };
                        self.settings.settle_ms.max(z)
                    }
                    Purpose::AfterMove => self.settings.settle_ms,
                    _ => self.cfg.one_push_settle_ms,
                };
                let d = end + Duration::from_millis(ms as u64);
                let left = d.saturating_duration_since(now).as_secs_f32();
                let why = if zoomed { " (tras zoom)" } else { "" };
                self.set_state(FocusState::WaitingSettle, format!("Reenfoque en {left:.1} s{why}"));
                d
            }
        };
        if now < deadline || self.manual_active() {
            return Auto::Settle { deadline: Some(deadline), purpose, zoomed };
        }
        self.handled_end = m.last_end;
        self.zoom_seen = false;
        if purpose == Purpose::AfterMove && !zoomed {
            if let Some((t, fv)) = self.locked {
                let recent = now.saturating_duration_since(t) < Duration::from_secs(self.cfg.refocus_skip_s as u64);
                if recent && fv > 0.0 && self.fv_now() >= (1.0 - self.cfg.refocus_skip_drop) * fv {
                    self.set_state(FocusState::Locked, "Nitidez sin cambios: no hace falta reenfocar");
                    return Auto::None;
                }
            }
        }
        self.launch(now, purpose, out);
        std::mem::replace(&mut self.auto, Auto::None)
    }

    fn tick_arming(&mut self, now: Instant, out: &mut Vec<Action>) -> Auto {
        if self.mode != FocusMode::AfterMove {
            return Auto::None;
        }
        let m = self.motion;
        if m.zooming {
            self.zoom_seen = true;
        }
        let new_end = m.last_end.is_some() && m.last_end != self.handled_end;
        if m.moving || m.zooming || new_end {
            let zoomed = self.zoom_seen || m.zooming;
            self.set_state(FocusState::WaitingSettle, "Esperando a que termine el movimiento");
            return self.tick_settle(now, None, Purpose::AfterMove, zoomed, out);
        }
        Auto::None
    }
}
