//! Pruebas extremo a extremo con los clientes reales contra la cámara simulada.
//!
//! Todo corre en un proceso: simulador PTZ, render, ffmpeg+mediamtx (procesos
//! hijos), `PtzHandle`, `VideoHandle` y `FocusEngine`. Así todos los
//! instantes comparten reloj monótono y se puede desglosar el retardo.

pub mod af;
pub mod harness;
pub mod lag;
pub mod robust;

pub use harness::{E2eOptions, FrameRec, Harness, Watcher};

use serde::Serialize;

#[derive(Debug, Clone, Copy, Default, Serialize)]
pub struct Dist {
    pub n: usize,
    pub min: f64,
    pub median: f64,
    pub p90: f64,
    pub max: f64,
}

impl Dist {
    pub fn of(v: impl IntoIterator<Item = f64>) -> Option<Dist> {
        let mut v: Vec<f64> = v.into_iter().filter(|x| x.is_finite()).collect();
        if v.is_empty() {
            return None;
        }
        v.sort_by(|a, b| a.total_cmp(b));
        let q = |p: f64| v[((v.len() - 1) as f64 * p).round() as usize];
        Some(Dist { n: v.len(), min: v[0], median: q(0.5), p90: q(0.9), max: v[v.len() - 1] })
    }

    pub fn row(d: Option<Dist>) -> String {
        match d {
            Some(d) => format!("{:7.1} {:7.1} {:7.1} {:7.1}  (n={})", d.min, d.median, d.p90, d.max, d.n),
            None => "      -       -       -       -".into(),
        }
    }
}

pub(crate) fn ms(d: std::time::Duration) -> f64 {
    d.as_secs_f64() * 1e3
}

/// Diferencia con signo en ms entre dos instantes (b − a).
pub(crate) fn dt(a: std::time::Instant, b: std::time::Instant) -> f64 {
    if b >= a {
        ms(b - a)
    } else {
        -ms(a - b)
    }
}
