/// Velocidad deseada, normalizada a -1..1 en cada eje.
/// pan > 0 = derecha, tilt > 0 = arriba, zoom > 0 = tele.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Velocity {
    pub pan: f32,
    pub tilt: f32,
    pub zoom: f32,
}

impl Velocity {
    pub const ZERO: Velocity = Velocity { pan: 0.0, tilt: 0.0, zoom: 0.0 };

    pub fn new(pan: f32, tilt: f32, zoom: f32) -> Self {
        Velocity { pan, tilt, zoom }.clamped()
    }

    pub fn clamped(self) -> Self {
        Velocity {
            pan: self.pan.clamp(-1.0, 1.0),
            tilt: self.tilt.clamp(-1.0, 1.0),
            zoom: self.zoom.clamp(-1.0, 1.0),
        }
    }

    pub fn is_zero(&self) -> bool {
        self.pan == 0.0 && self.tilt == 0.0 && self.zoom == 0.0
    }

    pub fn pan_tilt_zero(&self) -> bool {
        self.pan == 0.0 && self.tilt == 0.0
    }
}
