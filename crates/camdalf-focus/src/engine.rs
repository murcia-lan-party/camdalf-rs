//! Hilos del motor de enfoque: uno mide la nitidez de cada fotograma nuevo y
//! otro ejecuta el `Controller` y habla con el actuador.

use crate::algo::{Action, Dir, Sample};
use crate::controller::{Command, Controller, EngineConfig, MotionSnapshot, NudgeSize, TickInput};
use crate::metric::{peaking_mask, MetricConfig, PeakingConfig, PeakingMask, SharpnessMeter};
use crate::status::{Calibration, FocusState, FocusStatus};
use camdalf_core::{FocusActuator, FocusDrive, FocusMode, FocusSettings, FrameSlot, MotionProbe, Roi};
use parking_lot::{Condvar, Mutex};
use std::collections::VecDeque;
use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Sondeo del PTZ: cota del retardo para abortar una pasada si el operador mueve la cámara.
const POLL: Duration = Duration::from_millis(10);
/// Las muestras son medidas, no intenciones; se acotan por si el hilo de control se atasca.
const MAX_SAMPLES: usize = 64;
const MAX_COMMANDS: usize = 32;

#[derive(Default)]
struct Inbox {
    cmds: VecDeque<Command>,
    samples: VecDeque<Sample>,
}

#[derive(Default, Clone, Copy)]
struct MeterInfo {
    meter: f32,
    peak: f32,
}

struct Shared {
    inbox: Mutex<Inbox>,
    cv: Condvar,
    shutdown: AtomicBool,
    status: Mutex<FocusStatus>,
    meter: Mutex<MeterInfo>,
    roi: Mutex<Roi>,
    reset_peak: AtomicBool,
    peaking_on: AtomicBool,
    peaking_cfg: Mutex<PeakingConfig>,
    peaking: Mutex<Option<Arc<PeakingMask>>>,
    calibration: Mutex<Option<Calibration>>,
}

/// Envía Stop al soltarse, también al deshacer la pila por un pánico.
pub(crate) struct StopGuard(pub(crate) Arc<dyn FocusActuator>);

impl Drop for StopGuard {
    fn drop(&mut self) {
        self.0.drive(FocusDrive::Stop);
    }
}

/// Motor de enfoque. Todos los métodos son no bloqueantes y se pueden llamar desde el hilo de la UI.
pub struct FocusEngine {
    shared: Arc<Shared>,
    threads: Vec<JoinHandle<()>>,
}

impl FocusEngine {
    pub fn spawn(
        frames: Arc<FrameSlot>,
        actuator: Arc<dyn FocusActuator>,
        motion: Arc<dyn MotionProbe>,
        settings: FocusSettings,
        cfg: EngineConfig,
    ) -> anyhow::Result<FocusEngine> {
        let caps = actuator.caps();
        let initial_mode = settings.mode;
        let ctrl = Controller::new(caps, settings, cfg);
        let shared = Arc::new(Shared {
            inbox: Mutex::new(Inbox::default()),
            cv: Condvar::new(),
            shutdown: AtomicBool::new(false),
            status: Mutex::new(ctrl.status()),
            meter: Mutex::new(MeterInfo::default()),
            roi: Mutex::new(ctrl.metric_roi()),
            reset_peak: AtomicBool::new(false),
            peaking_on: AtomicBool::new(false),
            peaking_cfg: Mutex::new(PeakingConfig::default()),
            peaking: Mutex::new(None),
            calibration: Mutex::new(None),
        });
        let s1 = shared.clone();
        let metric = std::thread::Builder::new()
            .name("camdalf-focus-metric".into())
            .spawn(move || {
                if std::panic::catch_unwind(AssertUnwindSafe(|| metric_loop(&s1, &frames))).is_err() {
                    tracing::error!(target: "camdalf_focus", "pánico en el hilo de nitidez");
                }
            })?;
        let s2 = shared.clone();
        let control = std::thread::Builder::new()
            .name("camdalf-focus-ctl".into())
            .spawn(move || {
                let guard = StopGuard(actuator.clone());
                let r = std::panic::catch_unwind(AssertUnwindSafe(|| control_loop(&s2, ctrl, &*actuator, &*motion)));
                if r.is_err() {
                    tracing::error!(target: "camdalf_focus", "pánico en el hilo de control de enfoque");
                    let mut st = s2.status.lock();
                    st.state = FocusState::Failed;
                    st.message = "Error interno del motor de enfoque; foco parado".into();
                }
                drop(guard);
            });
        let control = match control {
            Ok(h) => h,
            Err(e) => {
                shared.shutdown.store(true, Ordering::SeqCst);
                let _ = metric.join();
                return Err(e.into());
            }
        };
        let eng = FocusEngine { shared, threads: vec![metric, control] };
        if initial_mode != FocusMode::Manual {
            eng.set_mode(initial_mode);
        }
        Ok(eng)
    }

    fn send(&self, c: Command) {
        let mut ib = self.shared.inbox.lock();
        // Pulsación mantenida: la última gana.
        if matches!(c, Command::Hold { .. } | Command::Release) {
            ib.cmds.retain(|x| !matches!(x, Command::Hold { .. } | Command::Release));
        }
        if ib.cmds.len() >= MAX_COMMANDS {
            ib.cmds.pop_front();
        }
        ib.cmds.push_back(c);
        drop(ib);
        self.shared.cv.notify_all();
    }

    pub fn set_mode(&self, m: FocusMode) {
        self.send(Command::SetMode(m));
    }
    /// Mover cerca/lejos mientras se mantiene pulsado (velocidad 0..1).
    pub fn hold(&self, dir: Dir, speed: f32) {
        self.send(Command::Hold { dir, speed });
    }
    pub fn release(&self) {
        self.send(Command::Release);
    }
    /// Paso corto temporizado; compensa la holgura calibrada al cambiar de sentido.
    pub fn nudge(&self, dir: Dir, size: NudgeSize) {
        self.send(Command::Nudge { dir, size });
    }
    /// Solo si `caps.absolute`. 0 = cerca, 1 = lejos.
    pub fn set_absolute(&self, pos: f32) {
        self.send(Command::SetAbsolute(pos));
    }
    /// Zona del operador; en modo SoftwareRoi lanza una pasada.
    pub fn set_roi(&self, roi: Option<Roi>) {
        self.send(Command::SetRoi(roi));
    }
    pub fn trigger_now(&self) {
        self.send(Command::TriggerNow);
    }
    pub fn abort(&self) {
        self.send(Command::Abort);
    }
    /// Enfoca, mide retardo y holgura, y vuelve a enfocar. Resultado en `take_calibration`.
    pub fn calibrate(&self) {
        self.send(Command::Calibrate);
    }
    /// Barrido de extremo a extremo bajo demanda (cuando la búsqueda local no basta).
    pub fn full_sweep(&self) {
        self.send(Command::FullSweep);
    }
    pub fn update_settings(&self, s: FocusSettings) {
        self.send(Command::UpdateSettings(s));
    }
    pub fn take_calibration(&self) -> Option<Calibration> {
        self.shared.calibration.lock().take()
    }
    pub fn reset_peak(&self) {
        self.shared.reset_peak.store(true, Ordering::Relaxed);
    }
    pub fn set_peaking(&self, on: bool, cfg: PeakingConfig) {
        *self.shared.peaking_cfg.lock() = cfg;
        self.shared.peaking_on.store(on, Ordering::Relaxed);
        if !on {
            *self.shared.peaking.lock() = None;
        }
    }
    /// Última máscara de peaking (si está activado).
    pub fn peaking(&self) -> Option<Arc<PeakingMask>> {
        self.shared.peaking.lock().clone()
    }
    pub fn status(&self) -> FocusStatus {
        let mut s = self.shared.status.lock().clone();
        let m = *self.shared.meter.lock();
        s.sharpness = m.meter;
        s.sharpness_peak = m.peak;
        s
    }
}

impl Drop for FocusEngine {
    fn drop(&mut self) {
        self.shared.shutdown.store(true, Ordering::SeqCst);
        self.shared.cv.notify_all();
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

fn metric_loop(sh: &Shared, frames: &FrameSlot) {
    let mut meter = SharpnessMeter::new(MetricConfig::default());
    let mut last_seq = None;
    let mut roi_used = *sh.roi.lock();
    let mut warned = false;
    while !sh.shutdown.load(Ordering::Relaxed) {
        let Some(f) = frames.wait_newer(last_seq, Duration::from_millis(100)) else { continue };
        last_seq = Some(f.seq);
        let roi = *sh.roi.lock();
        if roi != roi_used {
            meter.reset();
            roi_used = roi;
        }
        if sh.reset_peak.swap(false, Ordering::Relaxed) {
            meter.reset_peak();
        }
        let Some(m) = meter.measure_frame(&f, roi) else {
            if !warned {
                tracing::warn!(target: "camdalf_focus", "fotograma {}x{} no medible (zona o búfer)", f.width, f.height);
                warned = true;
            }
            continue;
        };
        *sh.meter.lock() = MeterInfo { meter: m.meter, peak: m.meter_peak };
        {
            let mut ib = sh.inbox.lock();
            if ib.samples.len() >= MAX_SAMPLES {
                ib.samples.pop_front();
            }
            ib.samples.push_back(Sample { t: f.t_recv, fv: m.fv, luma: m.luma });
        }
        sh.cv.notify_all();
        if sh.peaking_on.load(Ordering::Relaxed) {
            let cfg = *sh.peaking_cfg.lock();
            if let Some(mask) = peaking_mask(&f, cfg) {
                *sh.peaking.lock() = Some(Arc::new(mask));
            }
        }
    }
}

fn control_loop(sh: &Shared, mut ctrl: Controller, act: &dyn FocusActuator, probe: &dyn MotionProbe) {
    let mut caps = act.caps();
    let mut out: Vec<Action> = Vec::new();
    let mut last_status = ctrl.status();
    loop {
        let (cmds, samples) = {
            let mut ib = sh.inbox.lock();
            if ib.cmds.is_empty() && ib.samples.is_empty() && !sh.shutdown.load(Ordering::SeqCst) {
                let now = Instant::now();
                let wait = ctrl
                    .next_deadline()
                    .map_or(POLL, |d| d.saturating_duration_since(now))
                    .min(POLL);
                sh.cv.wait_for(&mut ib, wait);
            }
            (std::mem::take(&mut ib.cmds), std::mem::take(&mut ib.samples))
        };
        if sh.shutdown.load(Ordering::SeqCst) {
            break;
        }
        let now = Instant::now();
        // Las capacidades solo se conocen cuando la cámara termina de conectar
        // (y pueden cambiar al reconectar por otro canal).
        let fresh = act.caps();
        if fresh != caps {
            caps = fresh;
            ctrl.set_caps(now, fresh, &mut out);
        }
        let motion = MotionSnapshot {
            moving: probe.is_moving(),
            zooming: probe.is_zooming(),
            last_end: probe.last_motion_end(),
        };
        if !cmds.is_empty() {
            ctrl.observe_motion(motion);
        }
        for c in cmds {
            ctrl.command(now, c, &mut out);
        }
        let position = if caps.absolute { act.position() } else { None };
        if samples.is_empty() {
            ctrl.tick(now, TickInput { sample: None, motion, position }, &mut out);
        } else {
            for s in samples {
                ctrl.tick(now, TickInput { sample: Some(s), motion, position }, &mut out);
            }
        }
        for a in out.drain(..) {
            match a {
                Action::Drive(d) => act.drive(d),
                Action::SetAbsolute(p) => act.set_absolute(p),
                Action::CameraAf(on) => act.set_camera_af(on),
                Action::NativeOnePush => {
                    if !act.trigger_native_one_push() {
                        tracing::warn!(target: "camdalf_focus", "la cámara rechazó el AF de un toque nativo");
                    }
                }
            }
        }
        if let Some(c) = ctrl.take_calibration() {
            *sh.calibration.lock() = Some(c);
        }
        let roi = ctrl.metric_roi();
        {
            let mut r = sh.roi.lock();
            if *r != roi {
                *r = roi;
            }
        }
        let st = ctrl.status();
        if st != last_status {
            if st.state != last_status.state {
                tracing::debug!(target: "camdalf_focus", "estado {:?}: {}", st.state, st.message);
            }
            *sh.status.lock() = st.clone();
            last_status = st;
        }
    }
}
