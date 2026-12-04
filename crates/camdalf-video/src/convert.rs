//! Conversiones de píxeles en CPU, sin dependencias. Todas trabajan con planos
//! y `stride` explícitos porque los planos de libavcodec y VAAPI llevan relleno.

/// Copia `rows` filas de `row_bytes` bytes entre planos con distinto stride.
pub fn copy_plane(dst: &mut [u8], dst_stride: usize, src: &[u8], src_stride: usize, row_bytes: usize, rows: usize) {
    if dst_stride == src_stride && dst_stride == row_bytes {
        let n = row_bytes * rows;
        dst[..n].copy_from_slice(&src[..n]);
        return;
    }
    for r in 0..rows {
        dst[r * dst_stride..r * dst_stride + row_bytes]
            .copy_from_slice(&src[r * src_stride..r * src_stride + row_bytes]);
    }
}

/// U y V separados (yuv420p) -> UV intercalado (NV12). `cw`/`ch` = tamaño del croma.
#[allow(clippy::too_many_arguments)]
pub fn interleave_uv(
    dst: &mut [u8],
    dst_stride: usize,
    u: &[u8],
    u_stride: usize,
    v: &[u8],
    v_stride: usize,
    cw: usize,
    ch: usize,
) {
    for r in 0..ch {
        let d = &mut dst[r * dst_stride..r * dst_stride + cw * 2];
        let us = &u[r * u_stride..r * u_stride + cw];
        let vs = &v[r * v_stride..r * v_stride + cw];
        for ((pair, &a), &b) in d.as_chunks_mut::<2>().0.iter_mut().zip(us).zip(vs) {
            pair[0] = a;
            pair[1] = b;
        }
    }
}

/// Muestras de 16 bits little-endian -> 8 bits, desplazando `shift` bits.
/// P010 (MSB alineado) usa shift=8; yuv420p10le (LSB alineado) usa shift=2.
pub fn narrow16(dst: &mut [u8], dst_stride: usize, src: &[u8], src_stride: usize, samples: usize, rows: usize, shift: u32) {
    for r in 0..rows {
        let d = &mut dst[r * dst_stride..r * dst_stride + samples];
        let s = &src[r * src_stride..r * src_stride + samples * 2];
        for (o, px) in d.iter_mut().zip(s.as_chunks::<2>().0) {
            let v = u16::from_le_bytes([px[0], px[1]]) >> shift;
            *o = v.min(255) as u8;
        }
    }
}

/// U y V separados de 16 bits -> UV intercalado de 8 bits.
#[allow(clippy::too_many_arguments)]
pub fn interleave_uv16(
    dst: &mut [u8],
    dst_stride: usize,
    u: &[u8],
    u_stride: usize,
    v: &[u8],
    v_stride: usize,
    cw: usize,
    ch: usize,
    shift: u32,
) {
    for r in 0..ch {
        let d = &mut dst[r * dst_stride..r * dst_stride + cw * 2];
        let us = &u[r * u_stride..r * u_stride + cw * 2];
        let vs = &v[r * v_stride..r * v_stride + cw * 2];
        for ((pair, a), b) in d.as_chunks_mut::<2>().0.iter_mut().zip(us.as_chunks::<2>().0).zip(vs.as_chunks::<2>().0) {
            pair[0] = (u16::from_le_bytes([a[0], a[1]]) >> shift).min(255) as u8;
            pair[1] = (u16::from_le_bytes([b[0], b[1]]) >> shift).min(255) as u8;
        }
    }
}

/// NV12 -> YUY2 (YUYV 4:2:2) con stride exacto `width*2`, el único que el
/// origen de cámara PipeWire de OBS interpreta bien. El croma se repite en
/// vertical (sin interpolar): es lo que hace cualquier capturadora barata y
/// no se nota en vídeo de cámara.
pub fn nv12_to_yuy2(y: &[u8], y_stride: usize, uv: &[u8], uv_stride: usize, width: usize, height: usize, dst: &mut [u8]) {
    let out_stride = width * 2;
    for row in 0..height {
        let yr = &y[row * y_stride..row * y_stride + width];
        let uvr = &uv[(row / 2) * uv_stride..];
        let d = &mut dst[row * out_stride..row * out_stride + out_stride];
        let pairs = width / 2;
        for i in 0..pairs {
            let o = &mut d[i * 4..i * 4 + 4];
            o[0] = yr[i * 2];
            o[1] = uvr[i * 2];
            o[2] = yr[i * 2 + 1];
            o[3] = uvr[i * 2 + 1];
        }
        if width % 2 == 1 {
            // Último píxel suelto: se completa con él mismo.
            let o = &mut d[pairs * 4..pairs * 4 + 2];
            o[0] = yr[width - 1];
            o[1] = uvr[pairs * 2];
        }
    }
}

/// Coeficientes YCbCr -> RGB en punto fijo (x 2^16).
struct Coefs {
    y_off: i32,
    y_mul: i32,
    rv: i32,
    gu: i32,
    gv: i32,
    bu: i32,
}

fn coefs(full_range: bool, bt709: bool) -> Coefs {
    // Kr/Kb de BT.709 y BT.601.
    let (kr, kb) = if bt709 { (0.2126f64, 0.0722f64) } else { (0.299, 0.114) };
    let kg = 1.0 - kr - kb;
    let (y_off, y_scale, c_scale) = if full_range {
        (0, 1.0, 1.0)
    } else {
        (16, 255.0 / 219.0, 255.0 / 224.0)
    };
    let f = |x: f64| (x * 65536.0).round() as i32;
    Coefs {
        y_off,
        y_mul: f(y_scale),
        rv: f(2.0 * (1.0 - kr) * c_scale),
        gu: f(2.0 * (1.0 - kb) * kb / kg * c_scale),
        gv: f(2.0 * (1.0 - kr) * kr / kg * c_scale),
        bu: f(2.0 * (1.0 - kb) * c_scale),
    }
}

/// NV12 -> RGB24 empaquetado (para instantáneas; no está en el camino caliente).
#[allow(clippy::too_many_arguments)]
pub fn nv12_to_rgb24(
    y: &[u8],
    y_stride: usize,
    uv: &[u8],
    uv_stride: usize,
    width: usize,
    height: usize,
    full_range: bool,
    bt709: bool,
) -> Vec<u8> {
    let c = coefs(full_range, bt709);
    let mut out = vec![0u8; width * height * 3];
    let clamp = |v: i32| ((v + 32768) >> 16).clamp(0, 255) as u8;
    for row in 0..height {
        let uvr = &uv[(row / 2) * uv_stride..];
        for col in 0..width {
            let yy = (y[row * y_stride + col] as i32 - c.y_off) * c.y_mul;
            let u = uvr[(col / 2) * 2] as i32 - 128;
            let v = uvr[(col / 2) * 2 + 1] as i32 - 128;
            let o = &mut out[(row * width + col) * 3..(row * width + col) * 3 + 3];
            o[0] = clamp(yy + c.rv * v);
            o[1] = clamp(yy - c.gu * u - c.gv * v);
            o[2] = clamp(yy + c.bu * u);
        }
    }
    out
}

/// NV12 -> BGRx empaquetado (stride exacto width*4) para la salida PipeWire.
#[allow(clippy::too_many_arguments)]
pub fn nv12_to_bgrx(
    y: &[u8],
    y_stride: usize,
    uv: &[u8],
    uv_stride: usize,
    width: usize,
    height: usize,
    full_range: bool,
    bt709: bool,
    dst: &mut [u8],
) {
    let c = coefs(full_range, bt709);
    let clamp = |v: i32| ((v + 32768) >> 16).clamp(0, 255) as u8;
    for row in 0..height {
        let yr = &y[row * y_stride..row * y_stride + width];
        let uvr = &uv[(row / 2) * uv_stride..];
        let d = &mut dst[row * width * 4..(row + 1) * width * 4];
        for (col, (o, &yv)) in d.as_chunks_mut::<4>().0.iter_mut().zip(yr).enumerate() {
            let yy = (yv as i32 - c.y_off) * c.y_mul;
            let u = uvr[(col / 2) * 2] as i32 - 128;
            let v = uvr[(col / 2) * 2 + 1] as i32 - 128;
            o[0] = clamp(yy + c.bu * u);
            o[1] = clamp(yy - c.gu * u - c.gv * v);
            o[2] = clamp(yy + c.rv * v);
            o[3] = 255;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interleave_and_yuy2() {
        // 4x2: Y = 0..8, U = [10, 11], V = [20, 21]
        let y: Vec<u8> = (0..8).collect();
        let mut uv = vec![0u8; 4];
        interleave_uv(&mut uv, 4, &[10, 11], 2, &[20, 21], 2, 2, 1);
        assert_eq!(uv, [10, 20, 11, 21]);
        let mut out = vec![0u8; 4 * 2 * 2];
        nv12_to_yuy2(&y, 4, &uv, 4, 4, 2, &mut out);
        assert_eq!(&out[..8], &[0, 10, 1, 20, 2, 11, 3, 21]);
        assert_eq!(&out[8..], &[4, 10, 5, 20, 6, 11, 7, 21]);
    }

    #[test]
    fn narrow_p010_and_p10le() {
        // P010: 0x3FF << 6 = 0xFFC0 -> 255; yuv420p10le: 0x200 -> 128
        let p010 = 0xFFC0u16.to_le_bytes();
        let mut d = [0u8; 1];
        narrow16(&mut d, 1, &p010, 2, 1, 1, 8);
        assert_eq!(d[0], 255);
        let p10 = 0x200u16.to_le_bytes();
        narrow16(&mut d, 1, &p10, 2, 1, 1, 2);
        assert_eq!(d[0], 128);
    }

    #[test]
    fn copy_with_padding() {
        let src = [1, 2, 9, 9, 3, 4, 9, 9];
        let mut dst = [0u8; 4];
        copy_plane(&mut dst, 2, &src, 4, 2, 2);
        assert_eq!(dst, [1, 2, 3, 4]);
    }

    #[test]
    fn rgb_limited_bt709_white_black_gray() {
        // Blanco limitado (235,128,128) -> 255; negro (16) -> 0; gris medio.
        for (yv, expect) in [(235u8, 255u8), (16, 0), (126, 128)] {
            let rgb = nv12_to_rgb24(&[yv, yv], 2, &[128, 128], 2, 2, 1, false, true);
            for &c in &rgb {
                assert!((c as i32 - expect as i32).abs() <= 1, "y={yv} -> {c}");
            }
        }
        // Rojo puro BT.709 limitado: Y=63 Cb=102 Cr=240
        let rgb = nv12_to_rgb24(&[63], 1, &[102, 240], 2, 1, 1, false, true);
        assert!(rgb[0] > 250 && rgb[1] < 5 && rgb[2] < 5, "{rgb:?}");
    }
}
