//! Código de barras binario con la marca de tiempo de captura en los píxeles.
//! 64 bits en la fila superior y su complemento en la segunda (validación).

use std::time::{SystemTime, UNIX_EPOCH};

pub const BITS: usize = 64;

pub fn now_us() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_micros() as u64).unwrap_or(0)
}

/// Bloque cuadrado por bit para un ancho dado.
pub fn block(width: usize) -> usize {
    width / BITS
}

/// Dibuja `value` en el plano Y (yuv420p) de `width`x`height`.
pub fn draw(y: &mut [u8], width: usize, value: u64) {
    let b = block(width);
    for (row, v) in [(0usize, value), (1, !value)] {
        for bit in 0..BITS {
            let on = (v >> (BITS - 1 - bit)) & 1 == 1;
            let px = if on { 235 } else { 16 };
            for yy in row * b..(row + 1) * b {
                let start = yy * width + bit * b;
                y[start..start + b].fill(px);
            }
        }
    }
}

/// Lee el valor (None si la fila de validación no cuadra).
#[allow(dead_code)]
pub fn read(y: &[u8], stride: usize, width: usize) -> Option<u64> {
    read_step(y, stride, 1, width)
}

/// Igual que `read` con muestras de luma cada `step` bytes (YUY2: step 2).
pub fn read_step(y: &[u8], stride: usize, step: usize, width: usize) -> Option<u64> {
    let b = block(width);
    let mut vals = [0u64; 2];
    for (row, out) in vals.iter_mut().enumerate() {
        for bit in 0..BITS {
            // Media del cuarto central del bloque: resiste el ruido de compresión.
            let (mut sum, mut n) = (0u32, 0u32);
            for yy in row * b + b / 4..row * b + 3 * b / 4 {
                for xx in bit * b + b / 4..bit * b + 3 * b / 4 {
                    sum += *y.get(yy * stride + xx * step)? as u32;
                    n += 1;
                }
            }
            *out = (*out << 1) | u64::from(sum / n.max(1) > 125);
        }
    }
    (vals[0] == !vals[1]).then_some(vals[0])
}
