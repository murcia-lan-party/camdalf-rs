use crate::metric::{peaking_mask, MetricConfig, PeakingConfig, SharpnessMeter};
use crate::sim::Rng;
use camdalf_core::{Roi, VideoFrame};
use std::time::Instant;

const W: usize = 1920;
const H: usize = 1080;

/// Escena con bordes y textura a varias escalas (determinista).
fn scene(w: usize, h: usize, seed: u64) -> Vec<f32> {
    let mut rng = Rng::new(seed);
    let mut img = vec![0f32; w * h];
    let blocks: Vec<f32> = (0..64 * 64).map(|_| 40.0 + 170.0 * rng.uniform() as f32).collect();
    for y in 0..h {
        for x in 0..w {
            let b = blocks[(y / 17 % 64) * 64 + (x / 23 % 64)];
            let fine = if ((x / 3) + (y / 3)) % 2 == 0 { 12.0 } else { -12.0 };
            img[y * w + x] = b + fine;
        }
    }
    img
}

fn box_blur(img: &[f32], w: usize, h: usize, r: usize) -> Vec<f32> {
    if r == 0 {
        return img.to_vec();
    }
    let mut tmp = vec![0f32; w * h];
    let mut out = vec![0f32; w * h];
    for y in 0..h {
        for x in 0..w {
            let (a, b) = (x.saturating_sub(r), (x + r).min(w - 1));
            tmp[y * w + x] = img[y * w + a..=y * w + b].iter().sum::<f32>() / (b - a + 1) as f32;
        }
    }
    for y in 0..h {
        let (a, b) = (y.saturating_sub(r), (y + r).min(h - 1));
        for x in 0..w {
            out[y * w + x] = (a..=b).map(|k| tmp[k * w + x]).sum::<f32>() / (b - a + 1) as f32;
        }
    }
    out
}

fn to_u8(img: &[f32], gain: f32, offset: f32, noise: f32, rng: &mut Rng) -> Vec<u8> {
    img.iter()
        .map(|&v| (v * gain + offset + noise * rng.normal() as f32).round().clamp(0.0, 255.0) as u8)
        .collect()
}

fn frame(y: Vec<u8>, w: usize, h: usize) -> VideoFrame {
    VideoFrame {
        width: w as u32,
        height: h as u32,
        y,
        y_stride: w,
        uv: vec![128; w * h.div_ceil(2)],
        uv_stride: w,
        full_range: true,
        bt709: true,
        seq: 1,
        t_recv: Instant::now(),
        t_decoded: Instant::now(),
    }
}

fn fv(y: &[u8], w: usize, h: usize, roi: Roi) -> f32 {
    let mut m = SharpnessMeter::new(MetricConfig::default());
    m.measure_luma(y, w, w, h, true, roi).map(|x| x.fv).unwrap_or(-1.0)
}

#[test]
fn tenengrad_decreases_with_blur() {
    let (w, h) = (960, 540);
    let img = scene(w, h, 3);
    let mut rng = Rng::new(9);
    let full = Roi { x: 0.0, y: 0.0, w: 1.0, h: 1.0 };
    let mut prev = f32::MAX;
    let mut vals = Vec::new();
    for r in [0, 1, 2, 4, 8, 16] {
        let y = to_u8(&box_blur(&img, w, h, r), 1.0, 0.0, 2.0, &mut rng);
        for roi in [full, Roi::CENTER] {
            let v = fv(&y, w, h, roi);
            vals.push((r, v));
            if roi == full {
                assert!(v < prev, "radio {r}: {v} >= {prev}");
                prev = v;
            }
        }
    }
    println!("nitidez por radio de desenfoque: {vals:?}");
}

#[test]
fn normalized_for_exposure() {
    let (w, h) = (960, 540);
    let img = box_blur(&scene(w, h, 4), w, h, 1);
    let mut rng = Rng::new(1);
    let a = fv(&to_u8(&img, 1.0, 0.0, 0.0, &mut rng), w, h, Roi::CENTER);
    let b = fv(&to_u8(&img, 0.5, 0.0, 0.0, &mut rng), w, h, Roi::CENTER);
    let ratio = b / a;
    println!("exposición x0.5: ratio de nitidez {ratio:.3}");
    assert!((0.85..1.15).contains(&ratio), "{a} vs {b}");
}

#[test]
fn robust_to_noise_on_flat_scene() {
    let (w, h) = (960, 540);
    let mut rng = Rng::new(2);
    let flat = vec![120f32; w * h];
    let noisy = fv(&to_u8(&flat, 1.0, 0.0, 4.0, &mut rng), w, h, Roi::CENTER);
    let sharp = fv(&to_u8(&scene(w, h, 5), 1.0, 0.0, 4.0, &mut rng), w, h, Roi::CENTER);
    println!("plano con ruido sigma=4: {noisy:.5}; escena nítida: {sharp:.5}");
    assert!(noisy < 0.02 * sharp, "el ruido no debe parecer detalle: {noisy} vs {sharp}");
}

#[test]
fn roi_selects_region() {
    let (w, h) = (960, 540);
    let mut img = vec![100f32; w * h];
    let tex = scene(w, h, 6);
    for y in h / 3..2 * h / 3 {
        for x in w / 3..2 * w / 3 {
            img[y * w + x] = tex[y * w + x];
        }
    }
    let mut rng = Rng::new(3);
    let y = to_u8(&img, 1.0, 0.0, 1.0, &mut rng);
    let c = fv(&y, w, h, Roi::CENTER);
    let corner = fv(&y, w, h, Roi { x: 0.0, y: 0.0, w: 0.25, h: 0.25 });
    assert!(c > 50.0 * corner.max(1e-6), "{c} vs {corner}");
    // Zona fuera de rango o diminuta: None, sin pánico.
    let mut m = SharpnessMeter::new(MetricConfig::default());
    assert!(m.measure_luma(&y, w, w, h, true, Roi { x: 0.99, y: 0.99, w: 0.5, h: 0.5 }).is_none());
    assert!(m.measure_luma(&y[..100], w, w, h, true, Roi::CENTER).is_none(), "búfer corto");
}

#[test]
fn median_and_meter() {
    let (w, h) = (640, 360);
    let mut rng = Rng::new(4);
    let sharp = to_u8(&scene(w, h, 7), 1.0, 0.0, 1.0, &mut rng);
    let blurred = to_u8(&box_blur(&scene(w, h, 7), w, h, 6), 1.0, 0.0, 1.0, &mut rng);
    let mut m = SharpnessMeter::new(MetricConfig::default());
    let roi = Roi::CENTER;
    let b1 = m.measure_luma(&blurred, w, w, h, true, roi).map(|x| x.fv).unwrap_or(0.0);
    let _ = m.measure_luma(&blurred, w, w, h, true, roi);
    // Un fotograma nítido suelto (pico) no mueve la mediana de 3.
    let spike = m.measure_luma(&sharp, w, w, h, true, roi).unwrap_or_default();
    assert!((spike.fv_smooth - b1).abs() < 0.2 * b1.max(1e-6), "{spike:?}");
    let s = m.measure_luma(&sharp, w, w, h, true, roi).unwrap_or_default();
    let s = if s.fv_smooth > b1 * 2.0 { s } else { m.measure_luma(&sharp, w, w, h, true, roi).unwrap_or_default() };
    assert!(s.meter > 0.0 && s.meter <= 100.0);
    assert!(s.meter_peak >= s.meter);
    println!("medidor: desenfocado fv={b1:.4}, nítido fv={:.4} medidor={:.1} pico={:.1}", s.fv, s.meter, s.meter_peak);
    m.reset_peak();
    let after = m.measure_luma(&blurred, w, w, h, true, roi).unwrap_or_default();
    assert!(after.meter_peak <= s.meter_peak);
}

#[test]
fn peaking_marks_sharp_edges_only() {
    let (w, h) = (1280, 720);
    let mut rng = Rng::new(5);
    let img = scene(w, h, 8);
    let sharp = frame(to_u8(&img, 1.0, 0.0, 2.0, &mut rng), w, h);
    let soft = frame(to_u8(&box_blur(&img, w, h, 8), 1.0, 0.0, 2.0, &mut rng), w, h);
    let cfg = PeakingConfig::default();
    let a = peaking_mask(&sharp, cfg).expect("máscara");
    let b = peaking_mask(&soft, cfg).expect("máscara");
    assert!(a.width as usize <= cfg.max_width && a.data.len() == (a.width * a.height) as usize);
    let count = |m: &crate::metric::PeakingMask| m.data.iter().filter(|&&v| v > 0).count();
    println!("peaking: nítido {} px, desenfocado {} px de {}", count(&a), count(&b), a.data.len());
    assert!(count(&a) > 5 * count(&b).max(1));
}

/// Banco: `cargo test --release -p camdalf-focus bench_metric -- --ignored --nocapture`.
#[test]
#[ignore]
fn bench_metric_1080p() {
    let mut rng = Rng::new(6);
    let y = to_u8(&scene(W, H, 9), 1.0, 0.0, 2.0, &mut rng);
    let f = frame(y, W, H);
    let mut m = SharpnessMeter::new(MetricConfig::default());
    for (name, roi) in [("zona centro 30%", Roi::CENTER), ("fotograma completo", Roi { x: 0.0, y: 0.0, w: 1.0, h: 1.0 })] {
        for _ in 0..20 {
            let _ = m.measure_frame(&f, roi);
        }
        let n = 300;
        let t = Instant::now();
        for _ in 0..n {
            std::hint::black_box(m.measure_frame(&f, roi));
        }
        println!("nitidez 1080p {name}: {:.3} ms/fotograma", t.elapsed().as_secs_f64() * 1000.0 / n as f64);
    }
    let n = 100;
    let t = Instant::now();
    for _ in 0..n {
        std::hint::black_box(peaking_mask(&f, PeakingConfig::default()));
    }
    println!("peaking 1080p -> 640 px: {:.3} ms/fotograma", t.elapsed().as_secs_f64() * 1000.0 / n as f64);
}
