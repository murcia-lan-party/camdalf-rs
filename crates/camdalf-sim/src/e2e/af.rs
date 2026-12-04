//! Autoenfoque sobre vídeo decodificado de verdad: FocusEngine + PtzHandle
//! contra la lente simulada; se compara la posición final con la nítida.

use super::harness::{mock_config, Harness};
use super::ms;
use anyhow::{Context, Result};
use camdalf_core::{FocusActuator, FocusMode, FocusSettings, MotionProbe, PtzBackendKind, Roi, Velocity};
use camdalf_focus::{Dir, EngineConfig, FocusEngine, FocusState};
use camdalf_ptz::mock::MockFocus;
use camdalf_ptz::PtzHandle;
use serde::Serialize;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::runtime::Runtime;

/// Error final por debajo del cual el desenfoque es < ~1 px (métrica blanda).
pub const GOOD_ERROR: f64 = 0.015;

#[derive(Debug, Clone, Serialize)]
pub struct AfCase {
    pub mode: String,
    pub readback: bool,
    pub camera_af: bool,
    pub backlash_ms: u64,
    /// Desfase inicial con signo (negativo = cerca).
    pub start_offset: f64,
    pub start_pos: f64,
    pub sharp: f64,
    pub final_pos: f64,
    pub error: f64,
    /// Sigma de desenfoque equivalente en px (a la resolución de la prueba).
    pub blur_px: f64,
    pub duration_ms: f64,
    pub state: String,
    pub message: String,
    pub sharpness: f32,
    pub motor_stopped: bool,
    pub good: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct AfterMoveCase {
    pub readback: bool,
    pub error_before_zoom: f64,
    pub error_after_zoom: f64,
    /// Fin del zoom → el motor de enfoque arranca la pasada.
    pub started_after_ms: Option<f64>,
    /// Fin del zoom → bloqueado.
    pub locked_after_ms: Option<f64>,
    pub final_error: f64,
    pub state: String,
    pub message: String,
    pub motor_stopped: bool,
    pub good: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct PreemptCase {
    pub readback: bool,
    /// La pasada estaba en marcha cuando el operador tomó el mando.
    pub was_running: bool,
    /// Tras pulsar "cerca", el motor va hacia cerca.
    pub manual_took_over: bool,
    /// Fracción del tiempo con el botón pulsado (tras 300 ms) en que el motor iba hacia cerca.
    pub hold_near_fraction: f64,
    /// Orden al motor en la cámara justo antes de soltar (-1..1; < 0 = cerca).
    pub drive_at_release: f64,
    /// Soltar → motor parado en la cámara (ms).
    pub release_to_stop_ms: Option<f64>,
    /// Sigue parado y la pasada no se reanuda 2,5 s después.
    pub stays_stopped: bool,
    pub state_after: String,
}

pub struct AfEnv {
    pub ptz: PtzHandle,
}

pub fn focus_cfg(h: &Harness, readback: bool, backlash_ms: u64, camera_af: bool) -> MockFocus {
    MockFocus {
        travel_s: h.opts.travel_ms as f64 / 1000.0,
        backlash_s: backlash_ms as f64 / 1000.0,
        readback,
        absolute: readback,
        continuous: true,
        af_modes: if camera_af { vec!["AUTO".into(), "MANUAL".into()] } else { vec![] },
    }
}

pub fn connect(rt: &Runtime, h: &Harness, readback: bool, backlash_ms: u64, camera_af: bool) -> Result<AfEnv> {
    h.set_mock(rt, mock_config(5, focus_cfg(h, readback, backlash_ms, camera_af)))?;
    let ptz = h.connect_ptz(rt, PtzBackendKind::Auto)?;
    // La posición se lee por el carril auxiliar: dar tiempo a la primera lectura.
    std::thread::sleep(Duration::from_millis(300));
    Ok(AfEnv { ptz })
}

fn engine(h: &Harness, env: &AfEnv, mode: FocusMode) -> Result<FocusEngine> {
    let act: Arc<dyn FocusActuator> = Arc::new(env.ptz.clone());
    let probe: Arc<dyn MotionProbe> = Arc::new(env.ptz.clone());
    // Como en el campo antes de calibrar: retardo y holgura sin medir; el recorrido sí se conoce.
    let settings = FocusSettings { mode, ..FocusSettings::default() };
    let cfg = EngineConfig { travel_ms: h.opts.travel_ms as u32, ..EngineConfig::default() };
    FocusEngine::spawn(h.slot.clone(), act, probe, settings, cfg).context("FocusEngine::spawn")
}

/// Coloca la lente como si hubiera llegado alejándose del punto nítido.
fn place_lens(h: &Harness, offset: f64) -> (f64, f64) {
    h.cam
        .with_sim(|s| {
            s.zoom = 0.0;
            s.vel = (0.0, 0.0, 0.0);
            s.target = None;
            let sharp = s.sharp_pos();
            s.focus_pos = (sharp + offset).clamp(0.0, 1.0);
            s.focus_drive = 0.0;
            s.focus_target = None;
            s.af_auto = false;
            s.backlash_left = 0.0;
            s.last_dir = if offset < 0.0 { -1 } else { 1 };
            (s.focus_pos, sharp)
        })
        .unwrap_or((f64::NAN, f64::NAN))
}

fn lens_now(h: &Harness) -> (f64, f64, bool) {
    h.cam
        .with_sim(|s| (s.focus_pos, s.sharp_pos(), s.focus_drive == 0.0 && s.focus_target.is_none() && !s.af_auto))
        .unwrap_or((f64::NAN, f64::NAN, false))
}

fn busy(s: FocusState) -> bool {
    s.is_busy() || s == FocusState::WaitingSettle
}

/// Espera a que la pasada termine (vista en marcha y luego no). Devuelve (estado final, instante).
fn wait_done(eng: &FocusEngine, t0: Instant, timeout: Duration) -> (FocusState, Instant, Option<Instant>) {
    let mut started = None;
    loop {
        let st = eng.status().state;
        let now = Instant::now();
        if st.is_busy() {
            started.get_or_insert(now);
        }
        let terminal = matches!(st, FocusState::Failed | FocusState::Unavailable);
        if (started.is_some() && !busy(st)) || terminal || now > t0 + timeout {
            return (st, now, started);
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

pub fn run_case(h: &Harness, env: &AfEnv, mode: FocusMode, offset: f64, readback: bool, backlash_ms: u64, camera_af: bool) -> Result<AfCase> {
    let (start_pos, _) = place_lens(h, offset);
    // Que el vídeo y el medidor reflejen la posición de partida.
    std::thread::sleep(Duration::from_millis(800));
    let eng = engine(h, env, FocusMode::Manual)?;
    std::thread::sleep(Duration::from_millis(300));
    let t0 = Instant::now();
    if mode == FocusMode::SoftwareRoi {
        eng.set_roi(Some(Roi::CENTER));
    }
    eng.set_mode(mode);
    let (st, t_end, _) = wait_done(&eng, t0, Duration::from_secs(120));
    std::thread::sleep(Duration::from_millis(500));
    let status = eng.status();
    let (p1, sharp, stopped1) = lens_now(h);
    std::thread::sleep(Duration::from_millis(1000));
    let (p2, _, stopped2) = lens_now(h);
    let motor_stopped = stopped1 && stopped2 && (p1 - p2).abs() < 1e-6;
    drop(eng);
    let error = (p2 - sharp).abs();
    let blur_px = (crate::SceneParams::default().blur_gain_px * error).min(crate::SceneParams::default().max_blur_px) * h.opts.width as f64 / 1280.0;
    Ok(AfCase {
        mode: format!("{mode:?}"),
        readback,
        camera_af,
        backlash_ms,
        start_offset: offset,
        start_pos,
        sharp,
        final_pos: p2,
        error,
        blur_px,
        duration_ms: ms(t_end - t0),
        state: st.label().into(),
        message: status.message,
        sharpness: status.sharpness,
        motor_stopped,
        good: error < GOOD_ERROR && st == FocusState::Locked,
    })
}

pub fn run_after_move(rt: &Runtime, h: &Harness, readback: bool) -> Result<AfterMoveCase> {
    let env = connect(rt, h, readback, 300, false)?;
    place_lens(h, 0.0);
    std::thread::sleep(Duration::from_millis(600));
    let eng = engine(h, &env, FocusMode::AfterMove)?;
    std::thread::sleep(Duration::from_millis(1000));
    let (p0, s0, _) = lens_now(h);
    // Zoom tele durante 1,5 s: el punto nítido se desplaza (lente varifocal).
    let v = Velocity::new(0.0, 0.0, 1.0);
    let until = Instant::now() + Duration::from_millis(1500);
    while Instant::now() < until {
        env.ptz.set_velocity(v);
        std::thread::sleep(Duration::from_millis(16));
    }
    env.ptz.stop();
    let t_stop = Instant::now();
    std::thread::sleep(Duration::from_millis(300));
    let (p1, s1, _) = lens_now(h);
    let (st, t_end, started) = wait_done(&eng, t_stop, Duration::from_secs(90));
    std::thread::sleep(Duration::from_millis(500));
    let status = eng.status();
    let (p2, s2, stopped) = lens_now(h);
    drop(eng);
    let final_error = (p2 - s2).abs();
    Ok(AfterMoveCase {
        readback,
        error_before_zoom: (p0 - s0).abs(),
        error_after_zoom: (p1 - s1).abs(),
        started_after_ms: started.map(|t| ms(t - t_stop)),
        locked_after_ms: (st == FocusState::Locked).then(|| ms(t_end - t_stop)),
        final_error,
        state: st.label().into(),
        message: status.message,
        motor_stopped: stopped,
        good: final_error < GOOD_ERROR && st == FocusState::Locked,
    })
}

pub fn run_preempt(rt: &Runtime, h: &Harness, readback: bool) -> Result<PreemptCase> {
    let env = connect(rt, h, readback, 300, false)?;
    place_lens(h, 0.35);
    std::thread::sleep(Duration::from_millis(800));
    let eng = engine(h, &env, FocusMode::Manual)?;
    std::thread::sleep(Duration::from_millis(300));
    eng.set_roi(Some(Roi::CENTER));
    eng.set_mode(FocusMode::SoftwareRoi);
    let t0 = Instant::now();
    while !eng.status().state.is_busy() && t0.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(10));
    }
    std::thread::sleep(Duration::from_millis(1000));
    let was_running = eng.status().state.is_busy();
    let (pa, _, _) = lens_now(h);
    eng.hold(Dir::Near, 0.5);
    let th = Instant::now();
    let mut took_over = false;
    let (mut near, mut total) = (0u32, 0u32);
    while th.elapsed() < Duration::from_millis(1500) {
        eng.hold(Dir::Near, 0.5);
        let d = h.cam.with_sim(|s| s.focus_drive).unwrap_or(0.0);
        if th.elapsed() > Duration::from_millis(300) {
            total += 1;
            near += u32::from(d < 0.0);
        }
        if d < 0.0 && th.elapsed() > Duration::from_millis(700) {
            took_over = true;
        }
        std::thread::sleep(Duration::from_millis(16));
    }
    let (pb, _, _) = lens_now(h);
    took_over = took_over || (readback && pb < pa - 0.005);
    let drive_at_release = h.cam.with_sim(|s| s.focus_drive).unwrap_or(f64::NAN);
    eng.release();
    let tr = Instant::now();
    let mut release_to_stop = None;
    while tr.elapsed() < Duration::from_secs(3) {
        if lens_now(h).2 {
            release_to_stop = Some(ms(tr.elapsed()));
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    let (p1, _, _) = lens_now(h);
    std::thread::sleep(Duration::from_millis(2500));
    let (p2, _, stopped) = lens_now(h);
    let st = eng.status().state;
    drop(eng);
    Ok(PreemptCase {
        readback,
        was_running,
        manual_took_over: took_over,
        hold_near_fraction: near as f64 / total.max(1) as f64,
        drive_at_release,
        release_to_stop_ms: release_to_stop,
        stays_stopped: stopped && (p1 - p2).abs() < 1e-6 && !st.is_busy(),
        state_after: st.label().into(),
    })
}

pub fn print_cases(cases: &[AfCase]) {
    println!("\n== Autoenfoque sobre vídeo real (error = |final − nítida| en unidades 0..1; bueno < {GOOD_ERROR})");
    println!(
        "  {:12} {:>4} {:>5} {:>6} {:>7} {:>6} {:>6} {:>7} {:>6} {:>8} {:>11} {:>5}  mensaje",
        "modo", "rb", "camAF", "holg", "inicio", "nítida", "final", "error", "px", "dur ms", "estado", "motor"
    );
    for c in cases {
        println!(
            "  {:12} {:>4} {:>5} {:>6} {:>+7.3} {:>6.3} {:>6.3} {:>7.4} {:>6.1} {:>8.0} {:>11} {:>5}  {}",
            c.mode,
            if c.readback { "sí" } else { "no" },
            if c.camera_af { "sí" } else { "no" },
            c.backlash_ms,
            c.start_offset,
            c.sharp,
            c.final_pos,
            c.error,
            c.blur_px,
            c.duration_ms,
            c.state,
            if c.motor_stopped { "ok" } else { "MARCHA" },
            c.message
        );
    }
    let good = cases.iter().filter(|c| c.good).count();
    println!("  buenos: {good}/{}", cases.len());
}
