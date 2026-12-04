//! Escena sintética: una textura procedural grande vista a través de una
//! "lente" PTZ. El encuadre se desplaza con pan/tilt, se amplía con el zoom y
//! se desenfoca según |posición de foco − posición nítida|.

use serde::Serialize;
use std::sync::Arc;

/// Lo que la cámara simulada "ve" en un instante.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize)]
pub struct LensState {
    pub pan: f64,
    pub tilt: f64,
    pub zoom: f64,
    pub focus: f64,
    /// Posición de foco nítida para el zoom actual.
    pub sharp: f64,
    pub moving: bool,
    /// Motor de foco en marcha (continuo o hacia un objetivo absoluto).
    pub focus_moving: bool,
}

impl LensState {
    pub fn defocus(&self) -> f64 {
        (self.focus - self.sharp).abs()
    }
}

#[derive(Debug, Clone)]
pub struct SceneParams {
    /// Píxeles de textura por unidad de pan (con zoom 0).
    pub pan_span_px: f64,
    pub tilt_span_px: f64,
    /// Aumento con zoom = 1.
    pub max_zoom: f64,
    /// Sigma del desenfoque (px a 1280 de ancho) por unidad de error de foco.
    pub blur_gain_px: f64,
    pub max_blur_px: f64,
    /// Sigma del ruido de sensor en niveles de luma.
    pub noise: f32,
}

impl Default for SceneParams {
    fn default() -> Self {
        SceneParams {
            pan_span_px: 3000.0,
            tilt_span_px: 1500.0,
            max_zoom: 4.0,
            blur_gain_px: 60.0,
            max_blur_px: 30.0,
            noise: 1.5,
        }
    }
}

pub const TEX_BITS: u32 = 12;
pub const TEX: usize = 1 << TEX_BITS;
const CELL_BITS: u32 = 8;
const CELLS: usize = TEX >> CELL_BITS;

/// Textura de TEX x TEX luma, repetida en mosaico.
pub struct Texture {
    pub px: Vec<u8>,
}

fn splitmix(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

fn h3(seed: u64, a: u64, b: u64) -> u64 {
    splitmix(seed ^ splitmix(a.wrapping_mul(0x1_0000_0001) ^ splitmix(b)))
}

#[derive(Clone, Copy)]
enum Kind {
    Smooth,
    Text,
    Checker,
    Star,
    Blobs,
}

#[derive(Clone, Copy)]
struct Cell {
    kind: Kind,
    base: f32,
    contrast: f32,
    a: u32,
    seed: u64,
    fx: f32,
    fy: f32,
    ph: f32,
}

pub fn threads() -> usize {
    std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).clamp(1, 8)
}

impl Texture {
    pub fn generate(seed: u64) -> Arc<Texture> {
        let mut cells = Vec::with_capacity(CELLS * CELLS);
        for cy in 0..CELLS {
            for cx in 0..CELLS {
                let h = h3(seed, cx as u64, cy as u64);
                let kind = match h % 10 {
                    0 | 1 => Kind::Smooth,
                    2..=4 => Kind::Text,
                    5 | 6 => Kind::Checker,
                    7 => Kind::Star,
                    _ => Kind::Blobs,
                };
                cells.push(Cell {
                    kind,
                    base: 70.0 + ((h >> 8) % 100) as f32,
                    contrast: 50.0 + ((h >> 16) % 60) as f32,
                    a: ((h >> 24) & 0xFFFF) as u32,
                    seed: splitmix(h),
                    fx: 0.5 + ((h >> 40) % 3) as f32 * 0.5,
                    fy: 0.5 + ((h >> 44) % 3) as f32 * 0.5,
                    ph: ((h >> 48) % 628) as f32 / 100.0,
                });
            }
        }
        // El centro de la vista inicial (pan = tilt = 0) cae en la esquina de
        // cuatro celdas: que tengan detalle para que el AF tenga con qué medir.
        let last = CELLS - 1;
        for (cx, cy, k) in [(0, 0, Kind::Text), (last, 0, Kind::Star), (0, last, Kind::Checker), (last, last, Kind::Text)] {
            cells[cy * CELLS + cx].kind = k;
        }
        let mut px = vec![0u8; TEX * TEX];
        let n = threads();
        let band = TEX.div_ceil(n);
        std::thread::scope(|s| {
            for (bi, chunk) in px.chunks_mut(band * TEX).enumerate() {
                let cells = &cells;
                s.spawn(move || {
                    for (ry, row) in chunk.chunks_mut(TEX).enumerate() {
                        let y = bi * band + ry;
                        for (x, p) in row.iter_mut().enumerate() {
                            let c = &cells[(y >> CELL_BITS) * CELLS + (x >> CELL_BITS)];
                            let v = cell_pixel(c, x & 255, y & 255);
                            // Iluminación suave para que el mosaico no parezca una rejilla.
                            let ill = 1.0
                                + 0.12 * ((x as f32 / TEX as f32 * std::f32::consts::TAU * 2.0).sin()
                                    * (y as f32 / TEX as f32 * std::f32::consts::TAU * 3.0).cos());
                            *p = (v * ill).clamp(20.0, 235.0) as u8;
                        }
                    }
                });
            }
        });
        Arc::new(Texture { px })
    }
}

fn cell_pixel(c: &Cell, u: usize, v: usize) -> f32 {
    let (uf, vf) = (u as f32, v as f32);
    match c.kind {
        Kind::Smooth => {
            let t = std::f32::consts::TAU / 256.0;
            c.base + 0.5 * c.contrast * (uf * t * c.fx + c.ph).sin() * (vf * t * c.fy).cos()
        }
        Kind::Text => {
            let s = 1 + (c.a % 3) as usize;
            let (gw, gh) = (6 * s, 9 * s);
            let (gx, gy) = (u / gw, v / gh);
            let (dx, dy) = ((u % gw) / s, (v % gh) / s);
            if dx >= 5 || dy >= 7 {
                return c.base + 0.4 * c.contrast;
            }
            let g = h3(c.seed, gx as u64, gy as u64);
            // ~15 % de huecos (espacios entre "palabras").
            if g.is_multiple_of(7) {
                return c.base + 0.4 * c.contrast;
            }
            let bits = g & splitmix(g);
            let ink = (bits >> (dy * 5 + dx)) & 1 == 1;
            if ink {
                c.base - 0.6 * c.contrast
            } else {
                c.base + 0.4 * c.contrast
            }
        }
        Kind::Checker => {
            const SIZES: [usize; 6] = [1, 2, 3, 5, 8, 13];
            let q = (u >= 128) as usize + 2 * (v >= 128) as usize;
            let k = SIZES[(q + c.a as usize) % SIZES.len()];
            if ((u / k) + (v / k)) & 1 == 0 {
                c.base + 0.5 * c.contrast
            } else {
                c.base - 0.5 * c.contrast
            }
        }
        Kind::Star => {
            let (dx, dy) = (uf - 127.5, vf - 127.5);
            let r = (dx * dx + dy * dy).sqrt();
            let spokes = 24.0 + (c.a % 3) as f32 * 12.0;
            let s = if r < 110.0 { (dy.atan2(dx) * spokes / 2.0).sin() } else { (r * 0.8).sin() };
            c.base + if s >= 0.0 { 0.5 } else { -0.5 } * c.contrast
        }
        Kind::Blobs => {
            let cell = 8usize;
            let (gx, gy) = (u / cell, v / cell);
            let (fx, fy) = ((u % cell) as f32 / cell as f32, (v % cell) as f32 / cell as f32);
            let val = |x: usize, y: usize| (h3(c.seed, x as u64, y as u64) % 1000) as f32 / 1000.0;
            let top = val(gx, gy) * (1.0 - fx) + val(gx + 1, gy) * fx;
            let bot = val(gx, gy + 1) * (1.0 - fx) + val(gx + 1, gy + 1) * fx;
            c.base + c.contrast * ((top * (1.0 - fy) + bot * fy) - 0.5) * 1.6
        }
    }
}

/// Renderizador con búferes reutilizables (sin reservas por fotograma).
pub struct Renderer {
    tex: Arc<Texture>,
    pub params: SceneParams,
    pub w: usize,
    pub h: usize,
    a: Vec<f32>,
    b: Vec<f32>,
    frame_no: u64,
    threads: usize,
}

impl Renderer {
    pub fn new(tex: Arc<Texture>, params: SceneParams, w: usize, h: usize) -> Renderer {
        Renderer { tex, params, w, h, a: vec![0.0; w * h], b: vec![0.0; w * h], frame_no: 0, threads: threads() }
    }

    /// Tamaño de un fotograma yuv420p.
    pub fn frame_len(&self) -> usize {
        self.w * self.h + 2 * (self.w.div_ceil(2) * self.h.div_ceil(2))
    }

    /// Sigma del desenfoque en píxeles de salida.
    pub fn blur_sigma(&self, lens: &LensState) -> f32 {
        let p = &self.params;
        ((p.blur_gain_px * lens.defocus()).min(p.max_blur_px) * self.w as f64 / 1280.0) as f32
    }

    /// Pinta un fotograma yuv420p en `out` (`frame_len()` bytes). No dibuja el código de tiempo.
    pub fn render(&mut self, lens: &LensState, out: &mut [u8]) {
        let (w, h) = (self.w, self.h);
        self.frame_no += 1;
        self.sample(lens);
        let sigma = self.blur_sigma(lens);
        if sigma > 0.15 {
            // Dos pasadas de caja (H+V) aproximan una gaussiana; radio fraccionario
            // para que la nitidez varíe de forma continua con el foco.
            let r = ((-1.0 + (1.0 + 6.0 * sigma * sigma).sqrt()) / 2.0).max(0.0);
            for _ in 0..2 {
                box_h(&self.a, &mut self.b, w, h, r, self.threads);
                box_v(&self.b, &mut self.a, w, h, r, self.threads);
            }
        }
        let (ylen, rest) = out.split_at_mut(w * h);
        let k = self.params.noise * 6f32.sqrt();
        let band = h.div_ceil(self.threads);
        let frame_no = self.frame_no;
        let src = &self.a;
        std::thread::scope(|s| {
            for (bi, chunk) in ylen.chunks_mut(band * w).enumerate() {
                s.spawn(move || {
                    let mut rng = (splitmix(frame_no.wrapping_mul(131) ^ bi as u64) as u32) | 1;
                    let off = bi * band * w;
                    for (i, p) in chunk.iter_mut().enumerate() {
                        rng ^= rng << 13;
                        rng ^= rng >> 17;
                        rng ^= rng << 5;
                        let n = ((rng & 0xFF) as f32 + ((rng >> 8) & 0xFF) as f32 - 255.0) / 255.0;
                        *p = (src[off + i] + n * k).clamp(16.0, 235.0) as u8;
                    }
                });
            }
        });
        rest.fill(128);
    }

    fn sample(&mut self, lens: &LensState) {
        let (w, h) = (self.w, self.h);
        let p = &self.params;
        let m = 1.0 + (p.max_zoom - 1.0) * lens.zoom.clamp(0.0, 1.0);
        let s = (1280.0 / w as f64) / m;
        let cx = lens.pan * p.pan_span_px;
        let cy = -lens.tilt * p.tilt_span_px;
        let step = (s * 65536.0) as i64;
        let x0 = ((cx + (0.5 - w as f64 / 2.0) * s) * 65536.0) as i64;
        let tex = &self.tex.px;
        let mask = TEX as i64 - 1;
        let band = h.div_ceil(self.threads);
        std::thread::scope(|sc| {
            for (bi, chunk) in self.a.chunks_mut(band * w).enumerate() {
                sc.spawn(move || {
                    for (ry, row) in chunk.chunks_mut(w).enumerate() {
                        let y = bi * band + ry;
                        let ty = ((cy + (y as f64 + 0.5 - h as f64 / 2.0) * s) * 65536.0) as i64;
                        let iy0 = ((ty >> 16) & mask) as usize;
                        let iy1 = (iy0 + 1) & mask as usize;
                        let wy = (ty & 0xFFFF) as f32 / 65536.0;
                        let r0 = &tex[iy0 * TEX..iy0 * TEX + TEX];
                        let r1 = &tex[iy1 * TEX..iy1 * TEX + TEX];
                        let mut fx = x0;
                        for o in row.iter_mut() {
                            let ix0 = ((fx >> 16) & mask) as usize;
                            let ix1 = (ix0 + 1) & mask as usize;
                            let wx = (fx & 0xFFFF) as f32 / 65536.0;
                            let t = r0[ix0] as f32 * (1.0 - wx) + r0[ix1] as f32 * wx;
                            let b = r1[ix0] as f32 * (1.0 - wx) + r1[ix1] as f32 * wx;
                            *o = t * (1.0 - wy) + b * wy;
                            fx += step;
                        }
                    }
                });
            }
        });
    }
}

/// Caja horizontal de radio fraccionario r: pesos 1 en |k| <= n y f en |k| = n+1.
fn box_h(src: &[f32], dst: &mut [f32], w: usize, h: usize, r: f32, threads: usize) {
    let n = r.floor() as isize;
    let f = r - n as f32;
    let norm = 1.0 / (2.0 * n as f32 + 1.0 + 2.0 * f);
    let band = h.div_ceil(threads);
    let pad = n as usize + 2;
    std::thread::scope(|s| {
        for (bi, chunk) in dst.chunks_mut(band * w).enumerate() {
            s.spawn(move || {
                // Fila con los bordes replicados: el bucle interior no necesita recortes.
                let mut p = vec![0f32; w + 2 * pad];
                for (ry, out) in chunk.chunks_mut(w).enumerate() {
                    let y = bi * band + ry;
                    let row = &src[y * w..y * w + w];
                    p[..pad].fill(row[0]);
                    p[pad..pad + w].copy_from_slice(row);
                    p[pad + w..].fill(row[w - 1]);
                    let n = n as usize;
                    // Centro del píxel x en p: x + pad.
                    let mut acc: f32 = p[pad - n..=pad + n].iter().sum();
                    for (x, o) in out.iter_mut().enumerate() {
                        let c = x + pad;
                        *o = (acc + f * (p[c - n - 1] + p[c + n + 1])) * norm;
                        acc += p[c + n + 1] - p[c - n];
                    }
                }
            });
        }
    });
}

fn box_v(src: &[f32], dst: &mut [f32], w: usize, h: usize, r: f32, threads: usize) {
    let n = r.floor() as isize;
    let f = r - n as f32;
    let norm = 1.0 / (2.0 * n as f32 + 1.0 + 2.0 * f);
    let band = h.div_ceil(threads);
    std::thread::scope(|s| {
        for (bi, chunk) in dst.chunks_mut(band * w).enumerate() {
            s.spawn(move || {
                let row = |i: isize| {
                    let y = i.clamp(0, h as isize - 1) as usize;
                    &src[y * w..y * w + w]
                };
                let y0 = (bi * band) as isize;
                let mut acc = vec![0f32; w];
                for k in -n..=n {
                    for (a, v) in acc.iter_mut().zip(row(y0 + k)) {
                        *a += v;
                    }
                }
                for (ry, out) in chunk.chunks_mut(w).enumerate() {
                    let y = y0 + ry as isize;
                    let (lo, hi) = (row(y - n - 1), row(y + n + 1));
                    for x in 0..w {
                        out[x] = (acc[x] + f * (lo[x] + hi[x])) * norm;
                    }
                    let gone = row(y - n);
                    for x in 0..w {
                        acc[x] += hi[x] - gone[x];
                    }
                }
            });
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use camdalf_core::Roi;
    use camdalf_focus::{MetricConfig, SharpnessMeter};

    fn fv(r: &mut Renderer, lens: LensState) -> f32 {
        let mut out = vec![0u8; r.frame_len()];
        r.render(&lens, &mut out);
        let mut m = SharpnessMeter::new(MetricConfig::default());
        m.measure_luma(&out[..r.w * r.h], r.w, r.w, r.h, false, Roi::CENTER).map(|m| m.fv).unwrap_or(0.0)
    }

    #[test]
    fn sharpness_peaks_at_sharp_position() {
        let tex = Texture::generate(7);
        let mut r = Renderer::new(tex, SceneParams::default(), 640, 360);
        let base = LensState { sharp: 0.3, focus: 0.3, ..Default::default() };
        let errs = [0.0, 0.01, 0.03, 0.08, 0.2, 0.5];
        let vals: Vec<f32> = errs.iter().map(|e| fv(&mut r, LensState { focus: 0.3 + e, ..base })).collect();
        for w in vals.windows(2) {
            assert!(w[0] > w[1], "la nitidez debe bajar con el desenfoque: {vals:?}");
        }
        // Simétrico: cerca y lejos desenfocan igual.
        let near = fv(&mut r, LensState { focus: 0.3 - 0.08, ..base });
        assert!((near - vals[3]).abs() / vals[3] < 0.2, "{near} vs {}", vals[3]);
    }

    #[test]
    fn pan_moves_picture_and_still_is_still() {
        let tex = Texture::generate(7);
        let mut r = Renderer::new(tex, SceneParams { noise: 0.0, ..Default::default() }, 320, 180);
        let mut a = vec![0u8; r.frame_len()];
        let mut b = vec![0u8; r.frame_len()];
        let lens = LensState { sharp: 0.3, focus: 0.3, ..Default::default() };
        r.render(&lens, &mut a);
        r.render(&lens, &mut b);
        assert_eq!(a, b);
        r.render(&LensState { pan: 0.002, ..lens }, &mut b);
        let diff: u64 = a.iter().zip(&b).map(|(x, y)| x.abs_diff(*y) as u64).sum();
        assert!(diff > (r.w * r.h) as u64, "un paneo de 6 px debe cambiar la imagen ({diff})");
    }

    #[test]
    fn box_blur_preserves_mean() {
        let (w, h) = (64, 32);
        let src: Vec<f32> = (0..w * h).map(|i| ((i * 37) % 255) as f32).collect();
        let mut t = vec![0.0; w * h];
        let mut d = vec![0.0; w * h];
        box_h(&src, &mut t, w, h, 2.5, 3);
        box_v(&t, &mut d, w, h, 2.5, 3);
        let m0: f32 = src.iter().sum::<f32>() / src.len() as f32;
        let m1: f32 = d.iter().sum::<f32>() / d.len() as f32;
        assert!((m0 - m1).abs() < 3.0, "{m0} {m1}");
        let flat = vec![100.0f32; w * h];
        box_h(&flat, &mut t, w, h, 3.7, 2);
        assert!(t.iter().all(|v| (v - 100.0).abs() < 1e-3));
    }
}
