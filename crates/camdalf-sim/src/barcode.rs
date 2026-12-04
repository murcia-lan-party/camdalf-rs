//! Marca de tiempo en los píxeles: mismo esquema que
//! `camdalf-video/examples/common/barcode.rs` (64 bits en la primera franja y
//! su complemento en la segunda, bloques de ancho/64 píxeles).

use std::time::{SystemTime, UNIX_EPOCH};

pub const BITS: usize = 64;

pub fn now_us() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_micros() as u64).unwrap_or(0)
}

pub fn block(width: usize) -> usize {
    width / BITS
}

/// Alto de la franja que ocupa el código (para excluirla de otras medidas).
pub fn rows(width: usize) -> usize {
    2 * block(width)
}

/// Dibuja `value` en el plano Y (stride = width).
pub fn draw(y: &mut [u8], width: usize, value: u64) {
    let b = block(width);
    for (row, v) in [(0usize, value), (1, !value)] {
        for bit in 0..BITS {
            let on = (v >> (BITS - 1 - bit)) & 1 == 1;
            let px = if on { 235 } else { 16 };
            for yy in row * b..(row + 1) * b {
                let start = yy * width + bit * b;
                if let Some(s) = y.get_mut(start..start + b) {
                    s.fill(px);
                }
            }
        }
    }
}

/// None si la fila de validación no cuadra (fotograma corrupto o sin código).
pub fn read(y: &[u8], stride: usize, width: usize) -> Option<u64> {
    let b = block(width);
    if b < 2 {
        return None;
    }
    let mut vals = [0u64; 2];
    for (row, out) in vals.iter_mut().enumerate() {
        for bit in 0..BITS {
            let (mut sum, mut n) = (0u32, 0u32);
            for yy in row * b + b / 4..row * b + 3 * b / 4 {
                for xx in bit * b + b / 4..bit * b + 3 * b / 4 {
                    sum += *y.get(yy * stride + xx)? as u32;
                    n += 1;
                }
            }
            *out = (*out << 1) | u64::from(sum / n.max(1) > 125);
        }
    }
    (vals[0] == !vals[1]).then_some(vals[0])
}

#[cfg(test)]
mod tests {
    #[test]
    fn round_trip() {
        let (w, h) = (640, 360);
        let mut y = vec![128u8; w * h];
        let v = 0x0123_4567_89ab_cdef;
        super::draw(&mut y, w, v);
        assert_eq!(super::read(&y, w, w), Some(v));
        y[w * 2 + 3] = 0; // un píxel fuera de la zona central no cambia nada
        assert_eq!(super::read(&y, w, w), Some(v));
    }
}
