//! Entrada del operador -> velocidad PTZ. Todo es lógica pura: la interfaz
//! la evalúa en cada fotograma y envía el resultado en ese mismo fotograma.

use camdalf_core::Velocity;
use camdalf_focus::Dir;
use egui::{Key, Vec2};
use std::collections::HashSet;
use std::time::{Duration, Instant};

/// Factor de la tecla Mayús (movimiento fino).
pub const FINE_FACTOR: f32 = 0.3;

/// Curva cuadrática con signo: mucha precisión cerca del centro.
pub fn response_curve(x: f32) -> f32 {
    let x = x.clamp(-1.0, 1.0);
    x * x.abs()
}

/// Zona muerta radial con reescalado (el borde de la zona muerta es 0, el borde exterior 1).
pub fn radial_deadzone(x: f32, y: f32, dz: f32) -> (f32, f32) {
    let m = (x * x + y * y).sqrt();
    if m <= dz || m == 0.0 {
        return (0.0, 0.0);
    }
    let scaled = ((m - dz) / (1.0 - dz)).min(1.0);
    (x / m * scaled, y / m * scaled)
}

/// Palanca analógica (y hacia arriba positiva) -> pan/tilt.
pub fn stick(x: f32, y: f32, dz: f32) -> (f32, f32) {
    let (x, y) = radial_deadzone(x, y, dz);
    (response_curve(x), response_curve(y))
}

/// Joystick virtual del ratón: desplazamiento desde el punto donde se pulsó.
/// `delta` en puntos de pantalla (y hacia abajo), `radius` = desplazamiento
/// para velocidad máxima, `dead` = zona muerta en puntos.
pub fn drag_velocity(delta: Vec2, radius: f32, dead: f32) -> (f32, f32) {
    let m = delta.length();
    if m <= dead || radius <= dead {
        return (0.0, 0.0);
    }
    let s = ((m - dead) / (radius - dead)).min(1.0) / m;
    (response_curve(delta.x * s), response_curve(-delta.y * s))
}

/// Zoom con la rueda: cada evento mantiene el zoom un instante; se para solo
/// poco después del último evento.
#[derive(Debug, Default, Clone)]
pub struct WheelZoom {
    dir: f32,
    until: Option<Instant>,
}

impl WheelZoom {
    pub const HOLD: Duration = Duration::from_millis(180);

    /// `dy` > 0 = rueda hacia arriba = acercar.
    pub fn on_scroll(&mut self, dy: f32, now: Instant) {
        if dy == 0.0 {
            return;
        }
        self.dir = dy.signum();
        self.until = Some(now + Self::HOLD);
    }

    pub fn zoom(&mut self, now: Instant) -> f32 {
        match self.until {
            Some(t) if now < t => self.dir,
            _ => {
                self.until = None;
                0.0
            }
        }
    }

    pub fn active(&self) -> bool {
        self.until.is_some()
    }

    pub fn cancel(&mut self) {
        self.until = None;
    }
}

/// Lo que piden las teclas mantenidas en este fotograma.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct KeyMotion {
    pub pan: f32,
    pub tilt: f32,
    pub zoom: f32,
    pub focus: Option<Dir>,
}

pub const KEYS_LEFT: [Key; 2] = [Key::ArrowLeft, Key::A];
pub const KEYS_RIGHT: [Key; 2] = [Key::ArrowRight, Key::D];
pub const KEYS_UP: [Key; 2] = [Key::ArrowUp, Key::W];
pub const KEYS_DOWN: [Key; 2] = [Key::ArrowDown, Key::S];
pub const KEYS_ZOOM_IN: [Key; 3] = [Key::E, Key::Plus, Key::Equals];
pub const KEYS_ZOOM_OUT: [Key; 2] = [Key::Q, Key::Minus];
pub const KEY_FOCUS_NEAR: Key = Key::R;
pub const KEY_FOCUS_FAR: Key = Key::F;

/// Ayuda de teclado (tecla, acción) para la ventana de ayuda.
pub const KEY_HELP: &[(&str, &str)] = &[
    ("Flechas  /  A D W S", "Mover (mantener pulsado)"),
    ("Mayús + mover", "Movimiento fino (30 % de la velocidad)"),
    ("E o +  /  Q o -", "Zoom acercar / alejar (mantener)"),
    ("R  /  F", "Foco cerca / lejos (mantener)"),
    ("T", "Enfocar ahora (AF de un toque)"),
    ("Espacio o Esc", "PARAR todo"),
    ("1 … 9", "Ir al preset 1 … 9 de la lista"),
    ("H", "Posición inicial (Home)"),
    ("P", "Focus peaking sí/no"),
    ("M", "Lupa ×2 / ×4 / no"),
    ("F11 o doble clic en el vídeo", "Vista limpia (sin paneles)"),
    ("F1", "Esta ayuda"),
    ("Arrastrar sobre el vídeo", "Joystick: la velocidad crece con la distancia al punto pulsado"),
    ("Rueda sobre el vídeo", "Zoom mientras gira"),
    ("Clic en el vídeo (modo AF por zona)", "Elegir la zona a enfocar"),
];

fn any(keys: &HashSet<Key>, set: &[Key]) -> bool {
    set.iter().any(|k| keys.contains(k))
}

/// Teclas mantenidas -> movimiento. Direcciones opuestas se anulan.
pub fn keyboard_motion(keys: &HashSet<Key>) -> KeyMotion {
    let axis = |neg: &[Key], pos: &[Key]| -> f32 {
        (any(keys, pos) as i32 - any(keys, neg) as i32) as f32
    };
    let focus = match (keys.contains(&KEY_FOCUS_NEAR), keys.contains(&KEY_FOCUS_FAR)) {
        (true, false) => Some(Dir::Near),
        (false, true) => Some(Dir::Far),
        _ => None,
    };
    KeyMotion {
        pan: axis(&KEYS_LEFT, &KEYS_RIGHT),
        tilt: axis(&KEYS_DOWN, &KEYS_UP),
        zoom: axis(&KEYS_ZOOM_OUT, &KEYS_ZOOM_IN),
        focus,
    }
}

/// Todas las fuentes de movimiento de un fotograma.
#[derive(Debug, Clone, Copy, Default)]
pub struct MotionSources {
    /// Cruceta en pantalla (-1/0/1 por eje).
    pub pad: (f32, f32),
    /// Botones de zoom en pantalla.
    pub zoom_buttons: f32,
    pub keys: KeyMotion,
    /// Joystick del ratón (ya con curva).
    pub drag: (f32, f32),
    pub wheel: f32,
    /// Mando (ya con curva).
    pub gamepad: Velocity,
}

/// Mezcla las fuentes. `speed` es el máximo (0.05..1); `fine` = Mayús.
pub fn mix(src: &MotionSources, speed: f32, fine: bool) -> Velocity {
    let speed = speed.clamp(0.05, 1.0);
    let f = if fine { FINE_FACTOR } else { 1.0 };
    let pan = src.pad.0 + src.keys.pan + src.drag.0 + src.gamepad.pan;
    let tilt = src.pad.1 + src.keys.tilt + src.drag.1 + src.gamepad.tilt;
    let zoom = src.zoom_buttons + src.keys.zoom + src.wheel + src.gamepad.zoom;
    Velocity::new(pan * speed * f, tilt * speed * f, zoom * speed * f)
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PtzAction {
    None,
    /// Enviar la velocidad (cada fotograma mientras dure: alimenta el vigilante).
    Send(Velocity),
    Stop,
}

/// Convierte la velocidad de cada fotograma en órdenes: envío continuo
/// mientras haya movimiento, una sola parada al soltar.
#[derive(Debug, Default, Clone)]
pub struct HoldTracker {
    active: bool,
}

impl HoldTracker {
    pub fn update(&mut self, v: Velocity) -> PtzAction {
        if v.is_zero() {
            if std::mem::take(&mut self.active) {
                PtzAction::Stop
            } else {
                PtzAction::None
            }
        } else {
            self.active = true;
            PtzAction::Send(v)
        }
    }

    /// Parada forzada (foco perdido, ventana modal, salida): olvida el estado.
    pub fn reset(&mut self) -> bool {
        std::mem::take(&mut self.active)
    }

    pub fn active(&self) -> bool {
        self.active
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum FocusAction {
    None,
    Hold(Dir, f32),
    Release,
}

/// Lo mismo para el foco mantenido; se reenvía cada `REFRESH` por si el
/// motor o la cámara tienen vigilante propio.
#[derive(Debug, Default, Clone)]
pub struct FocusHold {
    cur: Option<(Dir, f32)>,
    last_sent: Option<Instant>,
}

impl FocusHold {
    pub const REFRESH: Duration = Duration::from_millis(500);

    pub fn update(&mut self, want: Option<(Dir, f32)>, now: Instant) -> FocusAction {
        match (self.cur, want) {
            (None, None) => FocusAction::None,
            (Some(_), None) => {
                self.cur = None;
                FocusAction::Release
            }
            (Some(c), Some(w)) if c == w && self.last_sent.is_some_and(|t| now.duration_since(t) < Self::REFRESH) => {
                FocusAction::None
            }
            (_, Some(w)) => {
                self.cur = Some(w);
                self.last_sent = Some(now);
                FocusAction::Hold(w.0, w.1)
            }
        }
    }

    pub fn reset(&mut self) -> bool {
        self.cur.take().is_some()
    }

    pub fn active(&self) -> bool {
        self.cur.is_some()
    }
}

/// Teclas de números 1..9 pulsadas en este fotograma -> índice 0..8.
pub fn preset_key_index(k: Key) -> Option<usize> {
    const NUM: [Key; 9] =
        [Key::Num1, Key::Num2, Key::Num3, Key::Num4, Key::Num5, Key::Num6, Key::Num7, Key::Num8, Key::Num9];
    NUM.iter().position(|n| *n == k)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(k: &[Key]) -> HashSet<Key> {
        k.iter().copied().collect()
    }

    #[test]
    fn curve_is_odd_and_squared() {
        assert_eq!(response_curve(0.5), 0.25);
        assert_eq!(response_curve(-0.5), -0.25);
        assert_eq!(response_curve(2.0), 1.0);
        assert_eq!(response_curve(0.0), 0.0);
    }

    #[test]
    fn deadzone_rescales() {
        assert_eq!(radial_deadzone(0.1, 0.0, 0.12), (0.0, 0.0));
        let (x, y) = radial_deadzone(1.0, 0.0, 0.12);
        assert!((x - 1.0).abs() < 1e-6 && y == 0.0);
        let (x, _) = radial_deadzone(0.56, 0.0, 0.12);
        assert!((x - 0.5).abs() < 1e-4);
        let (sx, sy) = stick(0.0, -1.0, 0.12);
        assert_eq!((sx, sy), (0.0, -1.0));
    }

    #[test]
    fn drag_joystick() {
        assert_eq!(drag_velocity(Vec2::new(5.0, 0.0), 100.0, 10.0), (0.0, 0.0));
        // Arrastrar hacia arriba (y negativa en pantalla) = subir.
        let (p, t) = drag_velocity(Vec2::new(0.0, -200.0), 100.0, 10.0);
        assert_eq!((p, t), (0.0, 1.0));
        let (p, _) = drag_velocity(Vec2::new(55.0, 0.0), 100.0, 10.0);
        assert!((p - 0.25).abs() < 1e-4, "{p}");
    }

    #[test]
    fn wheel_zoom_stops_after_hold() {
        let t0 = Instant::now();
        let mut w = WheelZoom::default();
        assert_eq!(w.zoom(t0), 0.0);
        w.on_scroll(-3.0, t0);
        assert_eq!(w.zoom(t0 + Duration::from_millis(100)), -1.0);
        w.on_scroll(2.0, t0 + Duration::from_millis(150));
        assert_eq!(w.zoom(t0 + Duration::from_millis(300)), 1.0);
        assert_eq!(w.zoom(t0 + Duration::from_millis(400)), 0.0);
        assert!(!w.active());
    }

    #[test]
    fn keyboard_mapping() {
        let m = keyboard_motion(&keys(&[Key::ArrowLeft, Key::W, Key::E]));
        assert_eq!((m.pan, m.tilt, m.zoom), (-1.0, 1.0, 1.0));
        let m = keyboard_motion(&keys(&[Key::A, Key::D]));
        assert_eq!(m.pan, 0.0);
        assert_eq!(keyboard_motion(&keys(&[Key::R])).focus, Some(Dir::Near));
        assert_eq!(keyboard_motion(&keys(&[Key::R, Key::F])).focus, None);
        assert_eq!(keyboard_motion(&keys(&[Key::Minus])).zoom, -1.0);
    }

    #[test]
    fn mixing_applies_speed_fine_and_clamp() {
        let src = MotionSources { pad: (1.0, 0.0), keys: KeyMotion { pan: 1.0, ..Default::default() }, ..Default::default() };
        assert_eq!(mix(&src, 0.25, false).pan, 0.5);
        assert_eq!(mix(&src, 0.8, false).pan, 1.0);
        let v = mix(&MotionSources { pad: (1.0, -1.0), ..Default::default() }, 0.8, true);
        assert!((v.pan - 0.24).abs() < 1e-6 && (v.tilt + 0.24).abs() < 1e-6);
        let v = mix(&MotionSources { wheel: 1.0, ..Default::default() }, 0.01, false);
        assert!((v.zoom - 0.05).abs() < 1e-6);
    }

    #[test]
    fn hold_tracker_sends_every_frame_and_stops_once() {
        let mut h = HoldTracker::default();
        assert_eq!(h.update(Velocity::ZERO), PtzAction::None);
        let v = Velocity::new(0.5, 0.0, 0.0);
        assert_eq!(h.update(v), PtzAction::Send(v));
        assert_eq!(h.update(v), PtzAction::Send(v));
        assert_eq!(h.update(Velocity::ZERO), PtzAction::Stop);
        assert_eq!(h.update(Velocity::ZERO), PtzAction::None);
        h.update(v);
        assert!(h.reset());
        assert_eq!(h.update(Velocity::ZERO), PtzAction::None);
    }

    #[test]
    fn focus_hold_refreshes_and_releases() {
        let t0 = Instant::now();
        let mut f = FocusHold::default();
        assert_eq!(f.update(None, t0), FocusAction::None);
        assert_eq!(f.update(Some((Dir::Near, 0.5)), t0), FocusAction::Hold(Dir::Near, 0.5));
        assert_eq!(f.update(Some((Dir::Near, 0.5)), t0 + Duration::from_millis(100)), FocusAction::None);
        assert_eq!(f.update(Some((Dir::Near, 0.5)), t0 + Duration::from_millis(600)), FocusAction::Hold(Dir::Near, 0.5));
        assert_eq!(f.update(Some((Dir::Far, 0.5)), t0 + Duration::from_millis(610)), FocusAction::Hold(Dir::Far, 0.5));
        assert_eq!(f.update(None, t0 + Duration::from_millis(620)), FocusAction::Release);
        assert_eq!(f.update(None, t0 + Duration::from_millis(630)), FocusAction::None);
    }

    #[test]
    fn preset_keys() {
        assert_eq!(preset_key_index(Key::Num1), Some(0));
        assert_eq!(preset_key_index(Key::Num9), Some(8));
        assert_eq!(preset_key_index(Key::Num0), None);
    }
}
