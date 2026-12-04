use parking_lot::{Condvar, Mutex};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Fotograma decodificado, SIEMPRE en NV12 de 8 bits en memoria de sistema.
/// `y` tiene `y_stride * height` bytes; `uv` tiene `uv_stride * ((height + 1) / 2)` bytes
/// (U y V intercalados).
#[derive(Debug)]
pub struct VideoFrame {
    pub width: u32,
    pub height: u32,
    pub y: Vec<u8>,
    pub y_stride: usize,
    pub uv: Vec<u8>,
    pub uv_stride: usize,
    /// true = rango completo (0..255), false = limitado (16..235).
    pub full_range: bool,
    /// true = BT.709, false = BT.601.
    pub bt709: bool,
    /// Contador monótono de fotogramas mostrados por esta sesión de vídeo.
    pub seq: u64,
    /// Llegada por red del último paquete del fotograma.
    pub t_recv: Instant,
    /// Salida del decodificador (ya en memoria de sistema).
    pub t_decoded: Instant,
}

/// Buzón de un solo hueco: el productor nunca espera y el consumidor siempre
/// ve el fotograma más reciente. Los intermedios se descartan a propósito.
#[derive(Default)]
pub struct FrameSlot {
    inner: Mutex<Option<Arc<VideoFrame>>>,
    cv: Condvar,
}

impl FrameSlot {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn publish(&self, f: Arc<VideoFrame>) {
        *self.inner.lock() = Some(f);
        self.cv.notify_all();
    }

    pub fn clear(&self) {
        *self.inner.lock() = None;
    }

    pub fn latest(&self) -> Option<Arc<VideoFrame>> {
        self.inner.lock().clone()
    }

    /// Espera un fotograma con `seq` distinto de `last_seq` (o cualquiera si es None).
    pub fn wait_newer(&self, last_seq: Option<u64>, timeout: Duration) -> Option<Arc<VideoFrame>> {
        let deadline = Instant::now() + timeout;
        let mut g = self.inner.lock();
        loop {
            if let Some(f) = g.as_ref() {
                if last_seq != Some(f.seq) {
                    return Some(f.clone());
                }
            }
            if self.cv.wait_until(&mut g, deadline).timed_out() {
                return None;
            }
        }
    }
}
