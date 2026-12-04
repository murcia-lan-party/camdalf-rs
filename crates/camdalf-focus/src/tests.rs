use crate::algo::{Action, Dir, Sample};
use crate::controller::{Command, Controller, EngineConfig, MotionSnapshot, NudgeSize, TickInput};
use crate::sim::{SimConfig, SimLens};
use crate::status::FocusState;
use camdalf_core::{FocusCaps, FocusDrive, FocusMode, FocusSettings};
use std::time::{Duration, Instant};

mod engine_tests;
mod metric_tests;

/// Une el `Controller` con la lente simulada, con un reloj de 1 ms.
pub(crate) struct Harness {
    pub ctrl: Controller,
    pub sim: SimLens,
    pub t0: Instant,
    pub t: f64,
    pub motion: MotionSnapshot,
    pub actions: Vec<(f64, Action)>,
    pub readback: bool,
}

impl Harness {
    pub fn new(sim: SimConfig, caps: FocusCaps, settings: FocusSettings, cfg: EngineConfig) -> Harness {
        Harness {
            ctrl: Controller::new(caps, settings, cfg),
            sim: SimLens::new(sim),
            t0: Instant::now(),
            t: 0.0,
            motion: MotionSnapshot::default(),
            actions: Vec::new(),
            readback: caps.absolute,
        }
    }

    pub fn at(&self, s: f64) -> Instant {
        self.t0 + Duration::from_secs_f64(s.max(0.0))
    }

    pub fn cmd(&mut self, c: Command) {
        let mut out = Vec::new();
        let now = self.at(self.t);
        self.ctrl.command(now, c, &mut out);
        self.apply(out);
    }

    fn apply(&mut self, out: Vec<Action>) {
        for a in out {
            self.sim.command(self.t, a);
            self.actions.push((self.t, a));
        }
    }

    pub fn step(&mut self) {
        self.t += 0.001;
        let frames = self.sim.advance_to(self.t);
        let now = self.at(self.t);
        let position = if self.readback { Some(self.sim.readback()) } else { None };
        let mut out = Vec::new();
        if frames.is_empty() {
            self.ctrl.tick(now, TickInput { sample: None, motion: self.motion, position }, &mut out);
        }
        for f in frames {
            let sample = Sample { t: self.at(f.t), fv: f.fv, luma: f.luma };
            self.ctrl.tick(now, TickInput { sample: Some(sample), motion: self.motion, position }, &mut out);
        }
        self.apply(out);
    }

    /// Avanza hasta `t_end` o hasta que `pred` sea cierto.
    pub fn run_until(&mut self, t_end: f64, mut pred: impl FnMut(&Harness) -> bool) -> bool {
        while self.t < t_end {
            self.step();
            if pred(self) {
                return true;
            }
        }
        false
    }

    pub fn run_for(&mut self, secs: f64) {
        let end = self.t + secs;
        self.run_until(end, |_| false);
    }

    pub fn last_drive(&self) -> Option<FocusDrive> {
        self.actions.iter().rev().find_map(|(_, a)| match a {
            Action::Drive(d) => Some(*d),
            _ => None,
        })
    }
}

pub(crate) fn caps_timed() -> FocusCaps {
    FocusCaps { continuous: true, absolute: false, camera_af: false, native_one_push: false }
}

fn settled(h: &Harness) -> bool {
    matches!(h.ctrl.state(), FocusState::Locked | FocusState::Failed | FocusState::Unavailable)
}

#[derive(Debug, Clone)]
struct Case {
    latency: f64,
    backlash: f64,
    noise: f64,
    start: f64,
    readback: bool,
    calibrated: bool,
    seed: u64,
}

#[derive(Debug, Clone)]
struct Outcome {
    case: Case,
    state: FocusState,
    msg: String,
    err: f64,
    ratio: f64,
    secs: f64,
    stopped: bool,
    /// Error al terminar la primera comprobación (tras la aproximación, antes del ajuste fino).
    land: Option<f64>,
}

fn run_case(c: &Case) -> Outcome {
    let sim = SimConfig {
        cmd_latency: c.latency * 0.4,
        video_latency: c.latency * 0.6 - 0.015,
        backlash: c.backlash,
        noise: c.noise,
        start: c.start,
        seed: c.seed,
        ..SimConfig::default()
    };
    let true_l = sim.cmd_latency + sim.video_latency + sim.jitter;
    let mut settings = FocusSettings::default();
    if c.calibrated {
        // Calibración imperfecta: +15 % de retardo, -20 % de holgura.
        settings.latency_ms = (true_l * 1150.0) as u32;
        settings.backlash_ms = ((c.backlash * 800.0) as u32).max(1);
    }
    let caps = FocusCaps { continuous: true, absolute: c.readback, camera_af: false, native_one_push: false };
    let mut h = Harness::new(sim, caps, settings, EngineConfig::default());
    h.run_for(0.5);
    h.cmd(Command::SetMode(FocusMode::OnePush));
    let t_start = h.t;
    let mut land = None;
    let mut in_verify = false;
    h.run_until(150.0, |h| {
        let v = h.ctrl.message() == "Comprobando nitidez";
        if in_verify && !v && land.is_none() {
            land = Some(h.sim.error());
        }
        in_verify = v;
        settled(h)
    });
    let secs = h.t - t_start;
    // Dejar que se asienten los últimos comandos en vuelo.
    h.run_for(1.5);
    let peak = h.sim.sharpness_at(h.sim.focus());
    Outcome {
        case: c.clone(),
        state: h.ctrl.state(),
        msg: h.ctrl.message().to_string(),
        err: h.sim.error(),
        ratio: h.sim.sharpness_at(h.sim.lens()) / peak,
        secs,
        stopped: !h.sim.is_driving() && h.last_drive() == Some(FocusDrive::Stop),
        land,
    }
}

fn matrix(readback: bool, calibrated: bool) -> Vec<Case> {
    let focus = SimConfig::default().focus;
    let travel = SimConfig::default().travel;
    let mut v = Vec::new();
    let mut seed = 11;
    for &latency in &[0.1, 0.3, 0.5, 0.8] {
        for &backlash in &[0.0, 0.3, 0.7] {
            for &noise in &[0.01, 0.05] {
                for &start in &[0.0, focus - 3.0, focus - 0.4, focus + 0.4, focus + 3.0, travel] {
                    seed += 1;
                    v.push(Case { latency, backlash, noise, start, readback, calibrated, seed });
                }
            }
        }
    }
    v
}

const TOL: f64 = 0.05;

fn pct(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return f64::NAN;
    }
    sorted[((sorted.len() - 1) as f64 * p).round() as usize]
}

fn report(name: &str, res: &[Outcome]) -> (usize, Vec<Outcome>) {
    let mut errs: Vec<f64> = res.iter().filter(|o| o.state == FocusState::Locked).map(|o| o.err.abs()).collect();
    errs.sort_by(|a, b| a.total_cmp(b));
    let mut times: Vec<f64> = res.iter().map(|o| o.secs).collect();
    times.sort_by(|a, b| a.total_cmp(b));
    let bad: Vec<Outcome> = res
        .iter()
        .filter(|o| o.state != FocusState::Locked || o.err.abs() > TOL || !o.stopped)
        .cloned()
        .collect();
    let ok = res.len() - bad.len();
    let mut lands: Vec<f64> = res.iter().filter_map(|o| o.land.map(f64::abs)).collect();
    lands.sort_by(|a, b| a.total_cmp(b));
    println!(
        "[{name}] aterrizaje (1ª comprobación) |err| p50={:.3} p90={:.3} max={:.3} (n={})",
        pct(&lands, 0.5),
        pct(&lands, 0.9),
        lands.last().copied().unwrap_or(f64::NAN),
        lands.len()
    );
    println!(
        "[{name}] casos={} ok(|err|<={TOL}s y motor parado)={ok} locked={} |err| p50={:.3} p90={:.3} p99={:.3} max={:.3} s; duración p50={:.1} p90={:.1} max={:.1} s",
        res.len(),
        errs.len(),
        pct(&errs, 0.5),
        pct(&errs, 0.9),
        pct(&errs, 0.99),
        errs.last().copied().unwrap_or(f64::NAN),
        pct(&times, 0.5),
        pct(&times, 0.9),
        times.last().copied().unwrap_or(f64::NAN),
    );
    for o in &bad {
        println!(
            "   FALLO L={:.1} B={:.1} ruido={:.2} inicio={:.1} -> {:?} err={:+.3} aterrizaje={:+.3} ratio={:.2} t={:.1}s parado={} '{}'",
            o.case.latency, o.case.backlash, o.case.noise, o.case.start, o.state, o.err, o.land.unwrap_or(f64::NAN), o.ratio, o.secs, o.stopped, o.msg
        );
    }
    (ok, bad)
}

fn run_matrix(name: &str, readback: bool, calibrated: bool) -> (usize, usize, Vec<Outcome>) {
    let cases = matrix(readback, calibrated);
    let res: Vec<Outcome> = std::thread::scope(|s| {
        let chunks: Vec<_> = cases
            .chunks(cases.len().div_ceil(8))
            .map(|ch| s.spawn(move || ch.iter().map(run_case).collect::<Vec<_>>()))
            .collect();
        chunks.into_iter().flat_map(|j| j.join().unwrap_or_default()).collect()
    });
    let (ok, bad) = report(name, &res);
    (ok, res.len(), bad)
}

/// Los umbrales reflejan lo medido (ver informe): no todos los casos llegan a 0.05 s.
#[test]
fn convergence_timed_calibrated() {
    let (ok, n, bad) = run_matrix("sin lectura, calibrado", false, true);
    assert!(bad.iter().all(|o| o.stopped), "el motor quedó en marcha");
    assert!(bad.iter().all(|o| o.state == FocusState::Locked && o.err.abs() <= 0.15), "fallo grueso");
    assert!(ok * 100 >= n * 90, "convergencia {ok}/{n}");
}

#[test]
fn convergence_timed_uncalibrated() {
    let (ok, n, bad) = run_matrix("sin lectura, SIN calibrar", false, false);
    assert!(bad.iter().all(|o| o.stopped), "el motor quedó en marcha");
    assert!(ok * 100 >= n * 85, "convergencia {ok}/{n}");
}

#[test]
fn convergence_readback() {
    let (ok, n, bad) = run_matrix("con lectura de posición", true, true);
    assert!(bad.iter().all(|o| o.stopped), "el motor quedó en marcha");
    assert!(ok * 100 >= n * 95, "convergencia {ok}/{n}");
}

/// Traza de un caso: CASE="L,B,ruido,inicio,lectura(0/1),calibrado(0/1)".
#[test]
#[ignore]
fn trace_case() {
    let spec = std::env::var("CASE").unwrap_or_else(|_| "0.8,0.0,0.01,4.3,0,1".into());
    let v: Vec<f64> = spec.split(',').filter_map(|x| x.parse().ok()).collect();
    let c = Case {
        latency: v[0], backlash: v[1], noise: v[2], start: v[3],
        readback: v[4] > 0.5, calibrated: v[5] > 0.5, seed: v.get(6).map_or(99, |s| *s as u64),
    };
    let sim = SimConfig {
        cmd_latency: c.latency * 0.4,
        video_latency: c.latency * 0.6 - 0.015,
        backlash: c.backlash,
        noise: c.noise,
        start: c.start,
        seed: c.seed,
        ..SimConfig::default()
    };
    let true_l = sim.cmd_latency + sim.video_latency + sim.jitter;
    let mut settings = FocusSettings::default();
    if c.calibrated {
        settings.latency_ms = (true_l * 1150.0) as u32;
        settings.backlash_ms = ((c.backlash * 800.0) as u32).max(1);
    }
    let caps = FocusCaps { continuous: true, absolute: c.readback, camera_af: false, native_one_push: false };
    let mut h = Harness::new(sim, caps, settings, EngineConfig::default());
    h.run_for(0.5);
    h.cmd(Command::SetMode(FocusMode::OnePush));
    let mut last_msg = String::new();
    let mut n_act = h.actions.len();
    let mut last_print = 0.0;
    while h.t < 150.0 && !settled(&h) {
        h.step();
        if h.ctrl.message() != last_msg {
            last_msg = h.ctrl.message().to_string();
            println!("{:7.3} lens={:7.3} [{:?}] {}", h.t, h.sim.lens(), h.ctrl.state(), last_msg);
        }
        while n_act < h.actions.len() {
            let (t, a) = h.actions[n_act];
            println!("{:7.3} lens={:7.3}   -> {:?}", t, h.sim.lens(), a);
            n_act += 1;
        }
        if h.t - last_print > 0.25 {
            last_print = h.t;
            println!("{:7.3} lens={:7.3} fv={:.3}", h.t, h.sim.lens(), h.ctrl.status().fv);
        }
    }
    h.run_for(1.5);
    println!("FIN {:?} '{}' err={:+.3}", h.ctrl.state(), h.ctrl.message(), h.sim.error());
}

// ---------------- duración: arranque cerca o lejos de la cresta ----------------

#[derive(Debug, Clone)]
struct DurCase {
    latency: f64,
    backlash: f64,
    noise: f64,
    /// Desplazamiento inicial respecto a la cresta (s de motor), o posición absoluta si `far`.
    start: f64,
    far: bool,
    readback: bool,
    calibrated: bool,
    seed: u64,
}

#[derive(Debug, Clone)]
struct DurOut {
    c: DurCase,
    state: FocusState,
    err: f64,
    secs: f64,
    stopped: bool,
    strategy: String,
    phases: Vec<(String, f64)>,
}

fn run_dur(c: &DurCase) -> DurOut {
    run_dur_tr(c, false)
}

fn run_dur_tr(c: &DurCase, trace: bool) -> DurOut {
    let focus = SimConfig::default().focus;
    let sim = SimConfig {
        cmd_latency: c.latency * 0.4,
        video_latency: c.latency * 0.6 - 0.015,
        backlash: c.backlash,
        noise: c.noise,
        start: if c.far { c.start } else { focus + c.start },
        seed: c.seed,
        ..SimConfig::default()
    };
    let true_l = sim.cmd_latency + sim.video_latency + sim.jitter;
    let mut settings = FocusSettings::default();
    if c.calibrated {
        settings.latency_ms = (true_l * 1150.0) as u32;
        settings.backlash_ms = ((c.backlash * 800.0) as u32).max(1);
        settings.travel_ms = (sim.travel * 1000.0) as u32;
    }
    let caps = FocusCaps { continuous: true, absolute: c.readback, camera_af: false, native_one_push: false };
    let mut h = Harness::new(sim, caps, settings, EngineConfig::default());
    h.run_for(0.5);
    h.cmd(Command::SetMode(FocusMode::OnePush));
    let t_start = h.t;
    let mut phases: Vec<(String, f64)> = Vec::new();
    let mut cur = (String::new(), t_start);
    let mut strategy = String::new();
    let mut n_act = h.actions.len();
    h.run_until(150.0, |h| {
        let m = h.ctrl.message();
        if trace {
            while n_act < h.actions.len() {
                let (t, a) = h.actions[n_act];
                println!("{:7.3} lente={:+.3} -> {:?}", t - t_start, h.sim.lens() - h.sim.focus(), a);
                n_act += 1;
            }
        }
        if m != cur.0 {
            if trace {
                println!("{:7.3} lente={:+.3} [{:?}] {m}", h.t - t_start, h.sim.lens() - h.sim.focus(), h.ctrl.state());
            }
            if !cur.0.is_empty() {
                phases.push((cur.0.clone(), h.t - cur.1));
            }
            cur = (m.to_string(), h.t);
        }
        if let Some(s) = h.ctrl.status().strategy {
            strategy = format!("{s:?}");
        }
        settled(h)
    });
    let secs = h.t - t_start;
    h.run_for(1.5);
    DurOut {
        c: c.clone(),
        state: h.ctrl.state(),
        err: h.sim.error(),
        secs,
        stopped: !h.sim.is_driving() && h.last_drive() == Some(FocusDrive::Stop),
        strategy,
        phases,
    }
}

fn dur_cases(readback: bool, calibrated: bool, far: bool) -> Vec<DurCase> {
    let mut v = Vec::new();
    let mut seed = 500 + u64::from(readback) * 1000 + u64::from(calibrated) * 100 + u64::from(far) * 50;
    let starts: &[f64] = if far { &[0.0, 1.2, 12.5, 15.0, 20.0] } else { &[-2.0, -1.2, -0.6, -0.3, 0.3, 0.6, 1.2, 2.0] };
    for &noise in &[0.01, 0.03] {
        for &start in starts {
            for _ in 0..3 {
                seed += 1;
                v.push(DurCase { latency: 0.3, backlash: 0.5, noise, start, far, readback, calibrated, seed });
            }
        }
    }
    v
}

fn dur_report(name: &str, res: &[DurOut]) -> (usize, f64, f64) {
    let mut t: Vec<f64> = res.iter().map(|o| o.secs).collect();
    t.sort_by(|a, b| a.total_cmp(b));
    let mut e: Vec<f64> = res.iter().map(|o| o.err.abs()).collect();
    e.sort_by(|a, b| a.total_cmp(b));
    let ok = res.iter().filter(|o| o.state == FocusState::Locked && o.err.abs() <= TOL && o.stopped).count();
    let mut strat: std::collections::BTreeMap<String, usize> = Default::default();
    for o in res {
        *strat.entry(o.strategy.clone()).or_default() += 1;
    }
    let mut ph: std::collections::BTreeMap<String, f64> = Default::default();
    for o in res {
        for (m, d) in &o.phases {
            *ph.entry(m.clone()).or_default() += d / res.len() as f64;
        }
    }
    println!(
        "[{name}] n={} ok={ok} |err| p50={:.3} p90={:.3} max={:.3}; duración p50={:.1} p90={:.1} max={:.1} s; estrategias {strat:?}",
        res.len(), pct(&e, 0.5), pct(&e, 0.9), e.last().copied().unwrap_or(f64::NAN), pct(&t, 0.5), pct(&t, 0.9), t.last().copied().unwrap_or(f64::NAN)
    );
    let mut phv: Vec<_> = ph.into_iter().collect();
    phv.sort_by(|a, b| b.1.total_cmp(&a.1));
    println!("   fases (media s): {}", phv.iter().map(|(m, d)| format!("{m}={d:.1}")).collect::<Vec<_>>().join(" | "));
    for o in res.iter().filter(|o| o.state != FocusState::Locked || o.err.abs() > TOL || !o.stopped) {
        println!(
            "   FALLO ruido={:.2} inicio={:+.1}{} -> {:?} err={:+.3} t={:.1}s parado={} estrategia={}",
            o.c.noise, o.c.start, if o.c.far { " (abs)" } else { "" }, o.state, o.err, o.secs, o.stopped, o.strategy
        );
    }
    (ok, pct(&t, 0.5), pct(&t, 0.9))
}

fn run_dur_set(name: &str, readback: bool, calibrated: bool, far: bool) -> (usize, usize, f64, f64) {
    let cases = dur_cases(readback, calibrated, far);
    let res: Vec<DurOut> = std::thread::scope(|s| {
        let chunks: Vec<_> = cases
            .chunks(cases.len().div_ceil(8))
            .map(|ch| s.spawn(move || ch.iter().map(run_dur).collect::<Vec<_>>()))
            .collect();
        chunks.into_iter().flat_map(|j| j.join().unwrap_or_default()).collect()
    });
    let (ok, p50, p90) = dur_report(name, &res);
    (ok, res.len(), p50, p90)
}

/// DCASE="L,B,ruido,inicio,lejos,lectura,calibrado,semilla"
#[test]
#[ignore]
fn trace_dur() {
    let v: Vec<f64> = std::env::var("DCASE").unwrap_or_default().split(',').filter_map(|x| x.parse().ok()).collect();
    if v.len() < 8 {
        return;
    }
    let c = DurCase {
        latency: v[0], backlash: v[1], noise: v[2], start: v[3], far: v[4] > 0.5,
        readback: v[5] > 0.5, calibrated: v[6] > 0.5, seed: v[7] as u64,
    };
    let o = run_dur_tr(&c, true);
    println!("FIN {:?} err={:+.3} t={:.1}", o.state, o.err, o.secs);
}

/// Duraciones con L=300 ms y B=500 ms. Umbrales = lo medido con algo de margen (ver informe).
#[test]
fn durations_l300_b500() {
    for (name, rb, cal, far, min_ok, max_p50, max_p90) in [
        ("cerca, temporizado, calibrado", false, true, false, 0.95, 9.5, 11.5),
        ("cerca, temporizado, sin calibrar", false, false, false, 0.88, 22.0, 33.0),
        ("lejos, temporizado, calibrado", false, true, true, 0.93, 16.0, 39.0),
        ("lejos, temporizado, sin calibrar", false, false, true, 0.90, 31.0, 52.0),
        ("cerca, lectura de posición", true, true, false, 1.0, 10.0, 12.5),
        ("lejos, lectura de posición", true, true, true, 1.0, 27.0, 29.0),
    ] {
        let (ok, n, p50, p90) = run_dur_set(name, rb, cal, far);
        assert!(ok as f64 >= min_ok * n as f64, "{name}: {ok}/{n}");
        assert!(p50 <= max_p50 && p90 <= max_p90, "{name}: p50={p50:.1} p90={p90:.1}");
    }
}

#[test]
fn local_search_is_default_and_full_sweep_on_demand() {
    let focus = SimConfig::default().focus;
    let settings = FocusSettings { latency_ms: 350, backlash_ms: 400, ..FocusSettings::default() };
    let sim = SimConfig { cmd_latency: 0.12, video_latency: 0.165, backlash: 0.5, start: focus + 0.8, ..SimConfig::default() };
    let mut h = harness(sim.clone(), caps_timed(), settings.clone());
    h.cmd(Command::SetMode(FocusMode::OnePush));
    assert!(h.run_until(60.0, settled));
    assert_eq!(h.ctrl.state(), FocusState::Locked);
    assert_eq!(h.ctrl.status().strategy, Some(crate::status::SearchStrategy::Local));

    let mut h = harness(sim.clone(), caps_timed(), settings.clone());
    h.cmd(Command::FullSweep);
    assert!(h.run_until(120.0, settled));
    assert_eq!(h.ctrl.state(), FocusState::Locked, "{}", h.ctrl.message());
    assert_eq!(h.ctrl.status().strategy, Some(crate::status::SearchStrategy::FullSweep));
    assert!(h.sim.error().abs() < 0.08, "err {}", h.sim.error());

    let caps = FocusCaps { continuous: true, absolute: true, camera_af: false, native_one_push: false };
    let mut h = harness(sim, caps, settings);
    h.cmd(Command::FullSweep);
    assert!(h.run_until(120.0, settled));
    assert_eq!(h.ctrl.state(), FocusState::Locked);
    assert_eq!(h.ctrl.status().strategy, Some(crate::status::SearchStrategy::FullPosition));
    assert!(h.sim.error().abs() < 0.05);
}

#[test]
fn far_start_falls_back_to_full_sweep() {
    let settings = FocusSettings { latency_ms: 350, backlash_ms: 400, ..FocusSettings::default() };
    let sim = SimConfig { cmd_latency: 0.12, video_latency: 0.165, backlash: 0.5, start: 19.0, ..SimConfig::default() };
    let mut h = harness(sim, caps_timed(), settings);
    h.cmd(Command::SetMode(FocusMode::OnePush));
    assert!(h.run_until(120.0, settled));
    assert_eq!(h.ctrl.state(), FocusState::Locked);
    assert_eq!(h.ctrl.status().strategy, Some(crate::status::SearchStrategy::FullSweep));
    assert!(h.sim.error().abs() < 0.08);
}

#[test]
fn calibration_measures_travel_with_readback() {
    let caps = FocusCaps { continuous: true, absolute: true, camera_af: false, native_one_push: false };
    let sim = SimConfig { start: 6.5, ..SimConfig::default() };
    let travel = sim.travel;
    let mut h = harness(sim, caps, FocusSettings::default());
    h.cmd(Command::Calibrate);
    assert!(h.run_until(200.0, settled));
    let c = h.ctrl.take_calibration().expect("sin calibración");
    println!("recorrido medido {} ms (real {:.0} ms)", c.travel_ms, travel * 1000.0);
    assert!((c.travel_ms as f64 / 1000.0 - travel).abs() < 0.12 * travel, "{c:?}");
    assert_eq!(h.ctrl.settings().travel_ms, c.travel_ms);
}

// ---------------- comportamiento del controlador ----------------

fn drives_since(h: &Harness, from: usize) -> Vec<FocusDrive> {
    h.actions[from..]
        .iter()
        .filter_map(|(_, a)| match a {
            Action::Drive(d) => Some(*d),
            _ => None,
        })
        .collect()
}

fn harness(sim: SimConfig, caps: FocusCaps, settings: FocusSettings) -> Harness {
    let mut h = Harness::new(sim, caps, settings, EngineConfig::default());
    h.run_for(0.3);
    h
}

fn start_sweep(h: &mut Harness) {
    h.cmd(Command::SetMode(FocusMode::OnePush));
    let ok = h.run_until(h.t + 10.0, |h| h.ctrl.state() == FocusState::SweepingCoarse && h.sim.is_driving());
    assert!(ok, "no empezó el barrido");
    h.run_for(0.5);
}

#[test]
fn abort_stops_motor_immediately() {
    let mut h = harness(SimConfig { start: 3.0, ..SimConfig::default() }, caps_timed(), FocusSettings::default());
    start_sweep(&mut h);
    let n = h.actions.len();
    h.cmd(Command::Abort);
    assert_eq!(drives_since(&h, n).last(), Some(&FocusDrive::Stop), "Abort debe enviar Stop en la misma llamada");
    assert_eq!(h.ctrl.state(), FocusState::Idle);
    h.run_for(1.0);
    let p = h.sim.lens();
    h.run_for(3.0);
    assert!(!h.sim.is_driving());
    assert_eq!(p, h.sim.lens(), "la lente siguió moviéndose tras abortar");
    assert!(drives_since(&h, n + 1).iter().all(|d| *d == FocusDrive::Stop));
}

#[test]
fn ptz_motion_aborts_run() {
    let mut h = harness(SimConfig { start: 3.0, ..SimConfig::default() }, caps_timed(), FocusSettings::default());
    start_sweep(&mut h);
    let n = h.actions.len();
    h.motion.moving = true;
    h.step();
    assert_eq!(drives_since(&h, n).last(), Some(&FocusDrive::Stop));
    assert_eq!(h.ctrl.state(), FocusState::Failed);
    assert!(h.ctrl.message().contains("movido"), "{}", h.ctrl.message());
    h.run_for(1.0);
    assert!(!h.sim.is_driving());
}

#[test]
fn flat_scene_fails_cleanly() {
    let sim = SimConfig { peak: 0.0, floor: 0.05, start: 8.0, ..SimConfig::default() };
    let mut h = harness(sim, caps_timed(), FocusSettings::default());
    h.cmd(Command::SetMode(FocusMode::OnePush));
    let t0 = h.t;
    assert!(h.run_until(200.0, settled));
    println!("escena plana: {:?} '{}' en {:.1} s", h.ctrl.state(), h.ctrl.message(), h.t - t0);
    assert_eq!(h.ctrl.state(), FocusState::Failed);
    assert!(h.ctrl.message().contains("plana"), "{}", h.ctrl.message());
    h.run_for(1.0);
    assert!(!h.sim.is_driving());
    assert_eq!(h.last_drive(), Some(FocusDrive::Stop));
}

#[test]
fn dark_scene_fails_fast() {
    let sim = SimConfig { luma: 5.0, ..SimConfig::default() };
    let mut h = harness(sim, caps_timed(), FocusSettings::default());
    h.cmd(Command::SetMode(FocusMode::OnePush));
    let t0 = h.t;
    assert!(h.run_until(h.t + 5.0, settled));
    assert_eq!(h.ctrl.state(), FocusState::Failed);
    assert!(h.ctrl.message().contains("oscura"), "{}", h.ctrl.message());
    assert!(h.t - t0 < 3.0);
    assert!(!h.sim.is_driving());
}

#[test]
fn no_video_fails_and_stops() {
    let mut h = harness(SimConfig { start: 3.0, ..SimConfig::default() }, caps_timed(), FocusSettings::default());
    start_sweep(&mut h);
    // Corte de vídeo: el controlador deja de recibir muestras.
    let mut out = Vec::new();
    let start = h.t;
    while h.t < start + 3.0 && h.ctrl.state() != FocusState::Failed {
        h.t += 0.001;
        let _ = h.sim.advance_to(h.t);
        let now = h.at(h.t);
        h.ctrl.tick(now, TickInput { sample: None, motion: h.motion, position: None }, &mut out);
    }
    assert_eq!(h.ctrl.state(), FocusState::Failed);
    assert!(h.ctrl.message().contains("vídeo"), "{}", h.ctrl.message());
    assert!(matches!(out.last(), Some(Action::Drive(FocusDrive::Stop))));
}

#[test]
fn after_move_arming_logic() {
    // La espera tras zoom sale de FocusSettings (la de EngineConfig es solo el respaldo si vale 0).
    let settings = FocusSettings { settle_ms: 2000, zoom_settle_ms: 6000, ..FocusSettings::default() };
    let cfg = EngineConfig { zoom_settle_ms: 1000, ..EngineConfig::default() };
    let mut h = Harness::new(SimConfig { start: 6.5, ..SimConfig::default() }, caps_timed(), settings, cfg);
    h.run_for(0.3);
    h.cmd(Command::SetMode(FocusMode::AfterMove));
    h.run_for(1.0);
    assert_eq!(h.ctrl.state(), FocusState::Idle, "no debe enfocar sin movimiento");
    assert!(!h.sim.is_driving());

    // Paneo de 1 s.
    h.motion.moving = true;
    h.run_for(1.0);
    assert_eq!(h.ctrl.state(), FocusState::WaitingSettle);
    h.motion.moving = false;
    h.motion.last_end = Some(h.at(h.t));
    let n = h.actions.len();
    h.run_for(1.5);
    // Se vuelve a mover antes de cumplirse la espera: se rearma.
    h.motion.moving = true;
    h.run_for(0.5);
    h.motion.moving = false;
    let end = h.t;
    h.motion.last_end = Some(h.at(end));
    h.run_until(end + 1.9, |_| false);
    assert_eq!(h.ctrl.state(), FocusState::WaitingSettle);
    assert!(drives_since(&h, n).iter().all(|d| *d == FocusDrive::Stop), "no debe mover el foco durante la espera");
    h.run_until(end + 2.1, |_| false);
    assert!(h.ctrl.state().is_busy(), "debería haber arrancado: {:?}", h.ctrl.state());
    assert!(h.run_until(end + 120.0, settled));
    assert_eq!(h.ctrl.state(), FocusState::Locked);
    println!("AfterMove tras paneo: err={:+.3}", h.sim.error());
    assert!(h.sim.error().abs() < 0.15);

    // Tras un zoom, la espera es la larga.
    h.motion.zooming = true;
    h.motion.moving = true;
    h.run_for(1.0);
    h.motion.zooming = false;
    h.motion.moving = false;
    let end = h.t;
    h.motion.last_end = Some(h.at(end));
    h.run_until(end + 5.8, |_| false);
    assert_eq!(h.ctrl.state(), FocusState::WaitingSettle, "tras zoom hay que esperar zoom_settle");
    h.run_until(end + 6.2, |_| false);
    assert!(h.ctrl.state().is_busy() || h.ctrl.state() == FocusState::Locked, "{:?}", h.ctrl.state());

    // trigger_now dispara aunque no haya movimiento.
    assert!(h.run_until(h.t + 120.0, settled));
    h.cmd(Command::TriggerNow);
    h.run_for(0.1);
    assert!(h.ctrl.state().is_busy(), "{:?}", h.ctrl.state());
}

#[test]
fn after_move_skips_refocus_when_sharpness_unchanged() {
    let settings = FocusSettings { settle_ms: 1000, ..FocusSettings::default() };
    let mut h = Harness::new(SimConfig { start: 6.5, ..SimConfig::default() }, caps_timed(), settings, EngineConfig::default());
    h.run_for(0.3);
    h.cmd(Command::SetMode(FocusMode::AfterMove));
    h.cmd(Command::TriggerNow);
    assert!(h.run_until(120.0, settled));
    assert_eq!(h.ctrl.state(), FocusState::Locked);
    // Paneo corto sin cambio de escena (la simulación no cambia la nitidez).
    h.motion.moving = true;
    h.run_for(0.5);
    h.motion.moving = false;
    h.motion.last_end = Some(h.at(h.t));
    let n = h.actions.len();
    h.run_for(2.0);
    assert_eq!(h.ctrl.state(), FocusState::Locked);
    assert!(h.ctrl.message().contains("sin cambios"), "{}", h.ctrl.message());
    assert!(drives_since(&h, n).iter().all(|d| *d == FocusDrive::Stop));
}

#[test]
fn ptz_motion_during_after_move_run_rearms() {
    let settings = FocusSettings { settle_ms: 1000, ..FocusSettings::default() };
    let mut h = Harness::new(SimConfig { start: 3.0, ..SimConfig::default() }, caps_timed(), settings, EngineConfig::default());
    h.run_for(0.3);
    h.cmd(Command::SetMode(FocusMode::AfterMove));
    h.cmd(Command::TriggerNow);
    h.run_for(3.0);
    assert!(h.ctrl.state().is_busy());
    let n = h.actions.len();
    h.motion.moving = true;
    h.step();
    assert_eq!(drives_since(&h, n).last(), Some(&FocusDrive::Stop));
    assert_eq!(h.ctrl.state(), FocusState::WaitingSettle);
    h.motion.moving = false;
    h.motion.last_end = Some(h.at(h.t));
    assert!(h.run_until(h.t + 1.2, |h| h.ctrl.state().is_busy()), "debe rearmarse y volver a enfocar");
}

#[test]
fn manual_input_preempts_sweep() {
    let mut h = harness(SimConfig { start: 3.0, ..SimConfig::default() }, caps_timed(), FocusSettings::default());
    start_sweep(&mut h);
    let n = h.actions.len();
    h.cmd(Command::Hold { dir: Dir::Far, speed: 0.5 });
    let d = drives_since(&h, n);
    assert_eq!(d, vec![FocusDrive::Stop, FocusDrive::Far(0.5)], "Stop de la pasada y luego la orden manual");
    assert_eq!(h.ctrl.state(), FocusState::Manual);
    h.run_for(2.0);
    assert_eq!(h.last_drive(), Some(FocusDrive::Far(0.5)), "la pasada no debe volver a mover el motor");
    h.cmd(Command::Release);
    assert_eq!(h.last_drive(), Some(FocusDrive::Stop));
    h.run_for(3.0);
    assert_eq!(h.last_drive(), Some(FocusDrive::Stop));
    assert_eq!(h.ctrl.mode(), FocusMode::OnePush);
}

fn pulse_lengths(h: &Harness, from: usize) -> Vec<(FocusDrive, f64)> {
    let mut v = Vec::new();
    let mut cur: Option<(FocusDrive, f64)> = None;
    for (t, a) in &h.actions[from..] {
        if let Action::Drive(d) = a {
            if let Some((cd, t0)) = cur.take() {
                v.push((cd, t - t0));
            }
            if *d != FocusDrive::Stop {
                cur = Some((*d, *t));
            }
        }
    }
    v
}

#[test]
fn nudges_compensate_calibrated_backlash() {
    let settings = FocusSettings { backlash_ms: 300, latency_ms: 400, speed: 0.5, ..FocusSettings::default() };
    let mut h = harness(SimConfig::default(), caps_timed(), settings);
    let n = h.actions.len();
    h.cmd(Command::Nudge { dir: Dir::Far, size: NudgeSize::Fine });
    h.run_for(0.5);
    h.cmd(Command::Nudge { dir: Dir::Far, size: NudgeSize::Fine });
    h.run_for(0.5);
    h.cmd(Command::Nudge { dir: Dir::Near, size: NudgeSize::Fine });
    h.run_for(0.8);
    let p = pulse_lengths(&h, n);
    println!("pulsos: {p:?}");
    assert_eq!(p.len(), 3);
    assert!((p[0].1 - 0.100).abs() < 0.003, "{p:?}");
    assert!((p[1].1 - 0.100).abs() < 0.003, "mismo sentido: sin compensación {p:?}");
    assert!((p[2].1 - 0.400).abs() < 0.003, "inversión: 100 ms + 300 ms de holgura {p:?}");
    assert_eq!(p[2].0, FocusDrive::Near(0.5));

    // Sin calibrar no se compensa (un valor supuesto daría saltos).
    let mut h = harness(SimConfig::default(), caps_timed(), FocusSettings::default());
    let n = h.actions.len();
    h.cmd(Command::Nudge { dir: Dir::Far, size: NudgeSize::Medium });
    h.run_for(0.5);
    h.cmd(Command::Nudge { dir: Dir::Near, size: NudgeSize::Medium });
    h.run_for(0.5);
    let p = pulse_lengths(&h, n);
    assert!((p[1].1 - 0.250).abs() < 0.003, "{p:?}");
}

#[test]
fn no_focus_motion_while_zooming() {
    let mut h = harness(SimConfig::default(), caps_timed(), FocusSettings::default());
    h.cmd(Command::Hold { dir: Dir::Near, speed: 0.7 });
    assert_eq!(h.last_drive(), Some(FocusDrive::Near(0.7)));
    h.motion.zooming = true;
    h.step();
    assert_eq!(h.last_drive(), Some(FocusDrive::Stop), "nunca mover el foco durante el zoom");
    h.run_for(0.5);
    assert_eq!(h.last_drive(), Some(FocusDrive::Stop));
    h.motion.zooming = false;
    h.step();
    assert_eq!(h.last_drive(), Some(FocusDrive::Near(0.7)), "se retoma al acabar el zoom");
    h.cmd(Command::Release);
    // Un paso pedido durante el zoom se aplaza hasta que acaba.
    h.motion.zooming = true;
    h.step();
    let n = h.actions.len();
    h.cmd(Command::Nudge { dir: Dir::Far, size: NudgeSize::Fine });
    h.run_for(0.3);
    assert!(drives_since(&h, n).iter().all(|d| *d == FocusDrive::Stop));
    h.motion.zooming = false;
    h.step();
    assert_eq!(h.last_drive(), Some(FocusDrive::Far(0.5)));
}

#[test]
fn calibration_measures_latency_and_backlash() {
    for (cmd_l, vid_l, b) in [(0.12, 0.25, 0.6), (0.3, 0.45, 0.3), (0.05, 0.1, 0.0)] {
        let sim = SimConfig { cmd_latency: cmd_l, video_latency: vid_l, backlash: b, start: 5.5, noise: 0.02, ..SimConfig::default() };
        let true_l = cmd_l + vid_l + sim.jitter + sim.dead_time;
        let mut h = harness(sim, caps_timed(), FocusSettings::default());
        h.cmd(Command::Calibrate);
        assert!(h.run_until(200.0, settled));
        let c = h.ctrl.take_calibration();
        println!(
            "calibración: real L≈{:.0} ms B={:.0} ms -> {:?}; estado {:?} '{}' err={:+.3}",
            true_l * 1000.0, b * 1000.0, c, h.ctrl.state(), h.ctrl.message(), h.sim.error()
        );
        assert_eq!(h.ctrl.state(), FocusState::Locked);
        let c = c.expect("sin resultado de calibración");
        assert!((c.latency_ms as f64 / 1000.0 - true_l).abs() < 0.12, "latencia {c:?}");
        assert!((c.backlash_ms as f64 / 1000.0 - b).abs() < 0.15, "holgura {c:?}");
        assert!(h.sim.error().abs() < 0.1);
        assert_eq!(h.ctrl.settings().latency_ms, c.latency_ms);
    }
}

#[test]
fn zoom_tracking_refocus_event_during_run() {
    for at in [4.0, 9.0, 14.0] {
        let sim = SimConfig { start: 4.3, refocus_event: Some((at, 0.8)), ..SimConfig::default() };
        let mut h = harness(sim, caps_timed(), FocusSettings::default());
        h.cmd(Command::SetMode(FocusMode::OnePush));
        assert!(h.run_until(200.0, settled));
        h.run_for(1.0);
        println!("reenfoque espontáneo en t={at}: {:?} '{}' err={:+.3}", h.ctrl.state(), h.ctrl.message(), h.sim.error());
        assert!(!h.sim.is_driving());
        assert_eq!(h.last_drive(), Some(FocusDrive::Stop));
    }
}

#[test]
fn camera_af_one_push() {
    let caps = FocusCaps { continuous: true, absolute: false, camera_af: true, native_one_push: false };
    let sim = SimConfig { camera_af: true, start: 6.0, ..SimConfig::default() };
    let mut h = harness(sim, caps, FocusSettings::default());
    h.cmd(Command::SetMode(FocusMode::OnePush));
    assert!(h.actions.iter().any(|(_, a)| *a == Action::CameraAf(true)));
    assert!(h.run_until(20.0, settled));
    assert_eq!(h.ctrl.state(), FocusState::Locked);
    assert_eq!(h.actions.iter().rev().find_map(|(_, a)| if let Action::CameraAf(on) = a { Some(*on) } else { None }), Some(false), "debe dejar el AF de la cámara en manual (bloqueo)");
    assert!(h.sim.error().abs() < 0.05);
}

#[test]
fn native_one_push_is_used_when_available() {
    let caps = FocusCaps { continuous: true, absolute: false, camera_af: true, native_one_push: true };
    let mut h = harness(SimConfig::default(), caps, FocusSettings::default());
    h.cmd(Command::SetMode(FocusMode::OnePush));
    assert!(h.actions.iter().any(|(_, a)| *a == Action::NativeOnePush));
    assert!(!h.actions.iter().any(|(_, a)| *a == Action::CameraAf(true)));
    assert!(h.run_until(20.0, settled));
    assert_eq!(h.ctrl.state(), FocusState::Locked);
}

#[test]
fn software_roi_runs_on_operator_roi() {
    let mut h = harness(SimConfig { start: 6.0, ..SimConfig::default() }, caps_timed(), FocusSettings::default());
    h.cmd(Command::SetMode(FocusMode::SoftwareRoi));
    assert_eq!(h.ctrl.state(), FocusState::Idle);
    assert!(h.ctrl.message().contains("zona"));
    let roi = camdalf_core::Roi::around(0.8, 0.2, 0.2);
    h.cmd(Command::SetRoi(Some(roi)));
    assert_eq!(h.ctrl.metric_roi(), roi);
    h.run_for(0.1);
    assert!(h.ctrl.state().is_busy());
    assert!(h.run_until(150.0, settled));
    assert_eq!(h.ctrl.state(), FocusState::Locked);
}

#[test]
fn camera_auto_availability_and_manual_takeover() {
    let mut h = harness(SimConfig::default(), caps_timed(), FocusSettings::default());
    h.cmd(Command::SetMode(FocusMode::CameraAuto));
    assert_eq!(h.ctrl.state(), FocusState::Unavailable);
    assert!(!h.actions.iter().any(|(_, a)| *a == Action::CameraAf(true)));

    let caps = FocusCaps { continuous: true, absolute: false, camera_af: true, native_one_push: false };
    let mut h = harness(SimConfig::default(), caps, FocusSettings::default());
    h.cmd(Command::SetMode(FocusMode::CameraAuto));
    assert_eq!(h.ctrl.state(), FocusState::CameraAf);
    assert_eq!(h.actions.last().map(|a| a.1), Some(Action::CameraAf(true)));
    h.cmd(Command::Hold { dir: Dir::Near, speed: 0.4 });
    assert_eq!(h.ctrl.mode(), FocusMode::Manual);
    assert!(h.actions.iter().any(|(_, a)| *a == Action::CameraAf(false)));
    assert_eq!(h.last_drive(), Some(FocusDrive::Near(0.4)));
}

#[test]
fn absolute_set_only_with_caps() {
    let mut h = harness(SimConfig::default(), caps_timed(), FocusSettings::default());
    h.cmd(Command::SetAbsolute(0.3));
    assert!(!h.actions.iter().any(|(_, a)| matches!(a, Action::SetAbsolute(_))));
    let caps = FocusCaps { continuous: true, absolute: true, camera_af: false, native_one_push: false };
    let mut h = harness(SimConfig::default(), caps, FocusSettings::default());
    h.cmd(Command::SetAbsolute(1.4));
    assert_eq!(h.actions.last().map(|a| a.1), Some(Action::SetAbsolute(1.0)));
}

#[test]
fn mode_availability_rules() {
    use crate::status::mode_availability;
    let none = FocusCaps::default();
    for m in FocusMode::ALL {
        assert!(mode_availability(none, m).is_err(), "{m:?}");
    }
    let timed = caps_timed();
    assert!(mode_availability(timed, FocusMode::CameraAuto).is_err());
    for m in [FocusMode::Manual, FocusMode::OnePush, FocusMode::SoftwareRoi, FocusMode::AfterMove] {
        assert!(mode_availability(timed, m).is_ok(), "{m:?}");
    }
}
