//! Medida de nitidez (Tenengrad) sobre el plano de luma NV12 y máscara de "focus peaking".

use camdalf_core::{Roi, VideoFrame};

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MetricConfig {
    /// Ancho máximo del recorte reducido sobre el que se mide.
    pub max_width: usize,
    /// Umbral de ruido en desviaciones típicas (gradientes por debajo no cuentan).
    pub noise_k: f32,
    /// Escala del medidor 0..100 (sin calibrar con cámaras reales).
    pub meter_scale: f32,
}

impl Default for MetricConfig {
    fn default() -> Self {
        MetricConfig { max_width: 256, noise_k: 2.5, meter_scale: 0.35 }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Measurement {
    /// Tenengrad normalizado por la exposición, de este fotograma.
    pub fv: f32,
    /// Mediana de los 3 últimos `fv`.
    pub fv_smooth: f32,
    /// Luminancia media de la zona, 0..255.
    pub luma: f32,
    /// Ruido estimado (desviación típica en niveles de luma del recorte reducido).
    pub noise: f32,
    /// Medidor 0..100.
    pub meter: f32,
    /// Máximo del medidor desde el último reinicio.
    pub meter_peak: f32,
}

/// Medidor con estado (mediana de 3, ruido suavizado, pico de sesión).
pub struct SharpnessMeter {
    cfg: MetricConfig,
    small: Vec<f32>,
    acc: Vec<u32>,
    g2: Vec<f32>,
    lap: Vec<f32>,
    hist: [f32; 3],
    n: usize,
    noise_ema: Option<f32>,
    peak: f32,
}

impl SharpnessMeter {
    pub fn new(cfg: MetricConfig) -> Self {
        SharpnessMeter {
            cfg,
            small: Vec::new(),
            acc: Vec::new(),
            g2: Vec::new(),
            lap: Vec::new(),
            hist: [0.0; 3],
            n: 0,
            noise_ema: None,
            peak: 0.0,
        }
    }

    /// Olvida el historial (al cambiar de zona o de sesión de vídeo).
    pub fn reset(&mut self) {
        self.n = 0;
        self.noise_ema = None;
        self.peak = 0.0;
    }

    pub fn reset_peak(&mut self) {
        self.peak = 0.0;
    }

    pub fn measure_frame(&mut self, f: &VideoFrame, roi: Roi) -> Option<Measurement> {
        self.measure_luma(&f.y, f.y_stride, f.width as usize, f.height as usize, f.full_range, roi)
    }

    /// `None` si la zona es demasiado pequeña o el búfer no cuadra con las dimensiones.
    pub fn measure_luma(
        &mut self,
        y: &[u8],
        stride: usize,
        width: usize,
        height: usize,
        full_range: bool,
        roi: Roi,
    ) -> Option<Measurement> {
        let (dw, dh, mean) =
            crop_downscale(y, stride, width, height, roi, self.cfg.max_width, &mut self.acc, &mut self.small)?;
        let black = if full_range { 0.0 } else { 16.0 };
        let norm = (mean - black).max(4.0);
        sobel_lap(&self.small, dw, dh, &mut self.g2, &mut self.lap);
        if self.g2.is_empty() {
            return None;
        }
        // Estimador robusto de Immerkær: la mediana ignora los bordes reales.
        let mid = self.lap.len() / 2;
        let (_, m, _) = self.lap.select_nth_unstable_by(mid, |a, b| a.total_cmp(b));
        let sigma_now = *m / (0.6745 * 6.0);
        let sigma = match self.noise_ema {
            Some(s) => 0.8 * s + 0.2 * sigma_now,
            None => sigma_now,
        };
        self.noise_ema = Some(sigma);
        let thr = self.cfg.noise_k * self.cfg.noise_k * 12.0 * sigma * sigma;
        let sum: f64 = self.g2.iter().filter(|&&g| g > thr).map(|&g| g as f64).sum();
        let fv = (sum / self.g2.len() as f64 / (norm as f64 * norm as f64)) as f32;

        self.hist[self.n % 3] = fv;
        self.n += 1;
        let fv_smooth = if self.n >= 3 {
            let mut h = self.hist;
            h.sort_by(|a, b| a.total_cmp(b));
            h[1]
        } else {
            fv
        };
        let meter = meter_from_fv(fv_smooth, self.cfg.meter_scale);
        self.peak = self.peak.max(meter);
        Some(Measurement { fv, fv_smooth, luma: mean, noise: sigma, meter, meter_peak: self.peak })
    }
}

/// Escala de presentación 0..100, saturante.
pub fn meter_from_fv(fv: f32, scale: f32) -> f32 {
    100.0 * (1.0 - (-(fv.max(0.0).sqrt()) / scale.max(1e-6)).exp())
}

/// Píxeles de la zona en coordenadas enteras, o `None` si es degenerada.
fn roi_px(roi: Roi, width: usize, height: usize) -> Option<(usize, usize, usize, usize)> {
    let x0 = (roi.x.clamp(0.0, 1.0) * width as f32) as usize;
    let y0 = (roi.y.clamp(0.0, 1.0) * height as f32) as usize;
    let x1 = (((roi.x + roi.w).clamp(0.0, 1.0)) * width as f32) as usize;
    let y1 = (((roi.y + roi.h).clamp(0.0, 1.0)) * height as f32) as usize;
    let (x1, y1) = (x1.min(width), y1.min(height));
    if x1 <= x0 + 8 || y1 <= y0 + 8 {
        return None;
    }
    Some((x0, y0, x1 - x0, y1 - y0))
}

/// Recorte + reducción por promedio de cajas (factor entero). Devuelve (ancho, alto, media).
#[allow(clippy::too_many_arguments)]
fn crop_downscale(
    y: &[u8],
    stride: usize,
    width: usize,
    height: usize,
    roi: Roi,
    max_w: usize,
    acc: &mut Vec<u32>,
    out: &mut Vec<f32>,
) -> Option<(usize, usize, f32)> {
    let (x0, y0, cw, ch) = roi_px(roi, width, height)?;
    let f = cw.div_ceil(max_w.max(8)).max(1);
    let (dw, dh) = (cw / f, ch / f);
    if dw < 5 || dh < 5 || stride < width {
        return None;
    }
    let used_w = dw * f;
    let last = (y0 + dh * f - 1) * stride + x0 + used_w;
    if y.len() < last {
        return None;
    }
    acc.clear();
    acc.resize(used_w, 0);
    out.clear();
    out.reserve(dw * dh);
    let inv = 1.0 / (f * f) as f32;
    let mut total: u64 = 0;
    for oy in 0..dh {
        acc.iter_mut().for_each(|a| *a = 0);
        for r in 0..f {
            let start = (y0 + oy * f + r) * stride + x0;
            let row = &y[start..start + used_w];
            // Suma vertical primero: bucle simple que el compilador vectoriza.
            for (a, &p) in acc.iter_mut().zip(row) {
                *a += p as u32;
            }
        }
        for chunk in acc.chunks_exact(f) {
            let s: u32 = chunk.iter().sum();
            total += s as u64;
            out.push(s as f32 * inv);
        }
    }
    let mean = total as f32 / (used_w * dh * f) as f32;
    Some((dw, dh, mean))
}

/// Sobel (gx²+gy²) y |laplaciano de Immerkær| en el interior de la imagen.
fn sobel_lap(img: &[f32], w: usize, h: usize, g2: &mut Vec<f32>, lap: &mut Vec<f32>) {
    g2.clear();
    lap.clear();
    if w < 3 || h < 3 {
        return;
    }
    g2.reserve((w - 2) * (h - 2));
    lap.reserve((w - 2) * (h - 2));
    for yy in 1..h - 1 {
        let r0 = &img[(yy - 1) * w..yy * w];
        let r1 = &img[yy * w..(yy + 1) * w];
        let r2 = &img[(yy + 1) * w..(yy + 2) * w];
        for x in 1..w - 1 {
            let (a, b, c) = (r0[x - 1], r0[x], r0[x + 1]);
            let (d, e, f) = (r1[x - 1], r1[x], r1[x + 1]);
            let (g, hh, i) = (r2[x - 1], r2[x], r2[x + 1]);
            let gx = (c + 2.0 * f + i) - (a + 2.0 * d + g);
            let gy = (g + 2.0 * hh + i) - (a + 2.0 * b + c);
            g2.push(gx * gx + gy * gy);
            let l = (a - 2.0 * b + c) - 2.0 * (d - 2.0 * e + f) + (g - 2.0 * hh + i);
            lap.push(l.abs());
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PeakingConfig {
    /// Ancho máximo de la máscara.
    pub max_width: usize,
    /// 0..1: más alto marca más bordes.
    pub sensitivity: f32,
}

impl Default for PeakingConfig {
    fn default() -> Self {
        PeakingConfig { max_width: 640, sensitivity: 0.5 }
    }
}

/// Mapa de bordes a resolución reducida; 0 = nada, 255 = borde muy nítido.
/// Cubre el fotograma completo: la GUI lo escala y lo tiñe encima del vídeo.
#[derive(Debug, Clone, PartialEq)]
pub struct PeakingMask {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
    /// `seq` del fotograma de origen.
    pub seq: u64,
}

pub fn peaking_mask(frame: &VideoFrame, cfg: PeakingConfig) -> Option<PeakingMask> {
    let full = Roi { x: 0.0, y: 0.0, w: 1.0, h: 1.0 };
    let mut acc = Vec::new();
    let mut img = Vec::new();
    let (w, h, mean) = crop_downscale(
        &frame.y,
        frame.y_stride,
        frame.width as usize,
        frame.height as usize,
        full,
        cfg.max_width,
        &mut acc,
        &mut img,
    )?;
    let black = if frame.full_range { 0.0 } else { 16.0 };
    let norm = (mean - black).max(4.0);
    // Laplaciano (segunda derivada): un borde desenfocado tiene gradiente pero casi no tiene
    // laplaciano, así que solo se marca el detalle realmente nítido. Umbral relativo a la media.
    let thr = 0.12 * (1.6 - cfg.sensitivity.clamp(0.0, 1.0)) * norm;
    let mut data = vec![0u8; w * h];
    for yy in 1..h - 1 {
        let r0 = &img[(yy - 1) * w..yy * w];
        let r1 = &img[yy * w..(yy + 1) * w];
        let r2 = &img[(yy + 1) * w..(yy + 2) * w];
        let row = &mut data[yy * w..(yy + 1) * w];
        for x in 1..w - 1 {
            let m = (4.0 * r1[x] - r1[x - 1] - r1[x + 1] - r0[x] - r2[x]).abs();
            if m > thr {
                row[x] = (((m - thr) / thr) * 255.0).clamp(1.0, 255.0) as u8;
            }
        }
    }
    Some(PeakingMask { width: w as u32, height: h as u32, data, seq: frame.seq })
}
