use crate::algo::Dir;
use crate::controller::EngineConfig;
use crate::engine::{FocusEngine, StopGuard};
use crate::status::FocusState;
use camdalf_core::{FocusActuator, FocusCaps, FocusDrive, FocusMode, FocusSettings, FrameSlot, MotionProbe, VideoFrame};
use parking_lot::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Default)]
struct MockAct {
    calls: Mutex<Vec<(Instant, FocusDrive)>>,
    af: Mutex<Vec<bool>>,
}

impl FocusActuator for MockAct {
    fn caps(&self) -> FocusCaps {
        FocusCaps { continuous: true, absolute: false, camera_af: true, native_one_push: false }
    }
    fn drive(&self, d: FocusDrive) {
        self.calls.lock().push((Instant::now(), d));
    }
    fn position(&self) -> Option<f32> {
        None
    }
    fn set_absolute(&self, _pos: f32) {}
    fn set_camera_af(&self, on: bool) {
        self.af.lock().push(on);
    }
    fn trigger_native_one_push(&self) -> bool {
        false
    }
}

impl MockAct {
    fn last(&self) -> Option<FocusDrive> {
        self.calls.lock().last().map(|c| c.1)
    }
    fn wait_for(&self, d: FocusDrive, since: Instant, timeout: Duration) -> Option<Duration> {
        let end = Instant::now() + timeout;
        while Instant::now() < end {
            if let Some(c) = self.calls.lock().iter().find(|c| c.0 >= since && c.1 == d) {
                return Some(c.0 - since);
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        None
    }
}

#[derive(Default)]
struct MockProbe {
    moving: AtomicBool,
}

impl MotionProbe for MockProbe {
    fn is_moving(&self) -> bool {
        self.moving.load(Ordering::Relaxed)
    }
    fn is_zooming(&self) -> bool {
        false
    }
    fn last_motion_end(&self) -> Option<Instant> {
        None
    }
}

fn textured_frame(seq: u64) -> VideoFrame {
    let (w, h) = (640usize, 360usize);
    let y = (0..w * h).map(|i| if ((i % w) / 4 + (i / w) / 4) % 2 == 0 { 60 } else { 190 }).collect();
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
        t_recv: Instant::now(),
        t_decoded: Instant::now(),
    }
}

fn spawn(act: &Arc<MockAct>, probe: &Arc<MockProbe>, slot: &Arc<FrameSlot>) -> FocusEngine {
    let a: Arc<dyn FocusActuator> = act.clone();
    let p: Arc<dyn MotionProbe> = probe.clone();
    match FocusEngine::spawn(slot.clone(), a, p, FocusSettings::default(), EngineConfig::default()) {
        Ok(e) => e,
        Err(e) => panic!("no arrancó el motor: {e}"),
    }
}

#[test]
fn manual_hold_reaches_actuator_fast_and_drop_stops() {
    let act = Arc::new(MockAct::default());
    let probe = Arc::new(MockProbe::default());
    let slot = FrameSlot::new();
    let eng = spawn(&act, &probe, &slot);
    let mut worst = Duration::ZERO;
    for _ in 0..20 {
        let t = Instant::now();
        eng.hold(Dir::Near, 0.6);
        let d = act.wait_for(FocusDrive::Near(0.6), t, Duration::from_millis(500)).expect("la orden no llegó");
        worst = worst.max(d);
        let t = Instant::now();
        eng.release();
        act.wait_for(FocusDrive::Stop, t, Duration::from_millis(500)).expect("Stop no llegó");
    }
    println!("retardo UI -> actuador (peor de 20): {worst:?}");
    // Aislado mide ~0.1 ms; el margen cubre la carga de los otros tests en paralelo.
    assert!(worst < Duration::from_millis(50));
    eng.hold(Dir::Far, 1.0);
    act.wait_for(FocusDrive::Far(1.0), Instant::now() - Duration::from_millis(1), Duration::from_millis(500));
    drop(eng);
    assert_eq!(act.last(), Some(FocusDrive::Stop), "al soltar el motor de enfoque hay que parar el foco");
}

#[test]
fn stop_guard_sends_stop_on_panic() {
    let act = Arc::new(MockAct::default());
    let a: Arc<dyn FocusActuator> = act.clone();
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _g = StopGuard(a);
        act.drive(FocusDrive::Far(1.0));
        panic!("simulado");
    }));
    assert!(r.is_err());
    assert_eq!(act.last(), Some(FocusDrive::Stop));
}

#[test]
fn metric_thread_feeds_status_and_peaking() {
    let act = Arc::new(MockAct::default());
    let probe = Arc::new(MockProbe::default());
    let slot = FrameSlot::new();
    let eng = spawn(&act, &probe, &slot);
    eng.set_peaking(true, crate::metric::PeakingConfig::default());
    for seq in 0..10 {
        slot.publish(Arc::new(textured_frame(seq)));
        std::thread::sleep(Duration::from_millis(15));
    }
    std::thread::sleep(Duration::from_millis(50));
    let st = eng.status();
    println!("estado: {st:?}");
    assert!(st.sharpness > 0.0 && st.fv > 0.0, "{st:?}");
    assert!(st.luma > 100.0);
    assert!(eng.peaking().is_some());
}

#[test]
fn camera_auto_and_ptz_abort_through_engine() {
    let act = Arc::new(MockAct::default());
    let probe = Arc::new(MockProbe::default());
    let slot = FrameSlot::new();
    let eng = spawn(&act, &probe, &slot);
    eng.set_mode(FocusMode::CameraAuto);
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(eng.status().state, FocusState::CameraAf);
    assert_eq!(act.af.lock().last(), Some(&true));
    // Un toque con AF de cámara mientras el PTZ se mueve: espera; luego se mueve -> no hay pasada.
    probe.moving.store(true, Ordering::Relaxed);
    eng.set_mode(FocusMode::OnePush);
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(eng.status().state, FocusState::WaitingSettle);
    eng.abort();
    std::thread::sleep(Duration::from_millis(30));
    assert_eq!(act.last(), Some(FocusDrive::Stop));
}
