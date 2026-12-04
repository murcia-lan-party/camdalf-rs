//! Mando de juego (gilrs) en su propio hilo. Publica el último estado (el
//! último gana) y unos pocos eventos discretos; la UI lo lee cada fotograma.

use crate::input::{response_curve, stick};
use camdalf_core::Velocity;
use camdalf_focus::Dir;
use gilrs::{Axis, Button, EventType, Gilrs};
use parking_lot::Mutex;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

const DEADZONE: f32 = 0.12;
const MAX_EVENTS: usize = 8;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct PadState {
    pub name: Option<String>,
    pub lx: f32,
    pub ly: f32,
    pub ry: f32,
    pub lt: f32,
    pub rt: f32,
    pub lb: bool,
    pub rb: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PadEvent {
    AfNow,
    StopAll,
    Home,
    /// Índice 0..3 del preset en la lista.
    Preset(usize),
}

impl PadState {
    /// Palanca izquierda = pan/tilt; gatillos (o palanca derecha) = zoom.
    pub fn velocity(&self) -> Velocity {
        let (pan, tilt) = stick(self.lx, self.ly, DEADZONE);
        let trig = self.rt - self.lt;
        let zoom = if trig.abs() > DEADZONE {
            response_curve(trig)
        } else if self.ry.abs() > DEADZONE {
            response_curve((self.ry.abs() - DEADZONE) / (1.0 - DEADZONE) * self.ry.signum())
        } else {
            0.0
        };
        Velocity::new(pan, tilt, zoom)
    }

    /// Gatillos superiores: LB = cerca, RB = lejos.
    pub fn focus(&self) -> Option<Dir> {
        match (self.lb, self.rb) {
            (true, false) => Some(Dir::Near),
            (false, true) => Some(Dir::Far),
            _ => None,
        }
    }

    pub fn active(&self) -> bool {
        !self.velocity().is_zero() || self.focus().is_some()
    }
}

#[derive(Default)]
struct Shared {
    state: Mutex<PadState>,
    events: Mutex<VecDeque<PadEvent>>,
    error: Mutex<Option<String>>,
    stop: AtomicBool,
}

pub struct Gamepad {
    shared: Arc<Shared>,
}

impl Gamepad {
    pub fn start(repaint: Arc<dyn Fn() + Send + Sync>) -> Gamepad {
        let shared = Arc::new(Shared::default());
        let sh = shared.clone();
        let r = std::thread::Builder::new().name("camdalf-gamepad".into()).spawn(move || run(sh, repaint));
        if let Err(e) = r {
            *shared.error.lock() = Some(format!("no se pudo crear el hilo del mando: {e}"));
        }
        Gamepad { shared }
    }

    pub fn state(&self) -> PadState {
        self.shared.state.lock().clone()
    }

    pub fn take_events(&self) -> Vec<PadEvent> {
        self.shared.events.lock().drain(..).collect()
    }

    pub fn error(&self) -> Option<String> {
        self.shared.error.lock().clone()
    }
}

impl Drop for Gamepad {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::SeqCst);
    }
}

fn run(sh: Arc<Shared>, repaint: Arc<dyn Fn() + Send + Sync>) {
    let mut g = match Gilrs::new() {
        Ok(g) => g,
        Err(e) => {
            tracing::warn!("mando: no disponible ({e})");
            *sh.error.lock() = Some(format!("mando no disponible: {e}"));
            return;
        }
    };
    if let Some((_, gp)) = g.gamepads().next() {
        sh.state.lock().name = Some(gp.name().to_string());
        repaint();
    }
    while !sh.stop.load(Ordering::Relaxed) {
        let Some(ev) = g.next_event_blocking(Some(Duration::from_millis(100))) else { continue };
        let name = g.gamepad(ev.id).name().to_string();
        let push = |e: PadEvent| {
            let mut q = sh.events.lock();
            if q.len() >= MAX_EVENTS {
                q.pop_front();
            }
            q.push_back(e);
        };
        {
            let mut s = sh.state.lock();
            match ev.event {
                EventType::AxisChanged(axis, v, _) => match axis {
                    Axis::LeftStickX => s.lx = v,
                    Axis::LeftStickY => s.ly = v,
                    Axis::RightStickY => s.ry = v,
                    _ => {}
                },
                EventType::ButtonChanged(b, v, _) => match b {
                    Button::LeftTrigger2 => s.lt = v,
                    Button::RightTrigger2 => s.rt = v,
                    _ => {}
                },
                EventType::ButtonPressed(b, _) => match b {
                    Button::LeftTrigger => s.lb = true,
                    Button::RightTrigger => s.rb = true,
                    Button::South => push(PadEvent::AfNow),
                    Button::East => push(PadEvent::StopAll),
                    Button::Start => push(PadEvent::Home),
                    Button::DPadUp => push(PadEvent::Preset(0)),
                    Button::DPadRight => push(PadEvent::Preset(1)),
                    Button::DPadDown => push(PadEvent::Preset(2)),
                    Button::DPadLeft => push(PadEvent::Preset(3)),
                    _ => {}
                },
                EventType::ButtonReleased(b, _) => match b {
                    Button::LeftTrigger => s.lb = false,
                    Button::RightTrigger => s.rb = false,
                    _ => {}
                },
                EventType::Connected => s.name = Some(name),
                // Un mando que desaparece no puede dejar la cámara moviéndose.
                EventType::Disconnected => *s = PadState::default(),
                _ => continue,
            }
        }
        repaint();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stick_and_triggers() {
        let s = PadState { lx: 0.05, ly: -0.05, ..Default::default() };
        assert!(s.velocity().is_zero());
        let s = PadState { lx: 1.0, rt: 1.0, ..Default::default() };
        let v = s.velocity();
        assert_eq!((v.pan, v.zoom), (1.0, 1.0));
        let s = PadState { ry: -1.0, ..Default::default() };
        assert_eq!(s.velocity().zoom, -1.0);
        let s = PadState { lb: true, ..Default::default() };
        assert_eq!(s.focus(), Some(Dir::Near));
        assert!(s.active());
    }
}
