//! Vídeo sintético que sigue a la cámara simulada: lee el pan/tilt de
//! camdalf-mock (GET /state) y escribe yuv420p crudo por stdout con la escena
//! desplazada. Encadenado con ffmpeg -> mediamtx sirve para probar de punta a
//! punta la prueba de retardo sin cámara real.
//!
//!   synthcam --state 127.0.0.1:8899 --size 1280x720 --fps 30 | ffmpeg -f rawvideo ...

use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

fn get_state(addr: &str) -> Option<(f32, f32)> {
    let mut s = TcpStream::connect(addr).ok()?;
    s.set_read_timeout(Some(Duration::from_millis(500))).ok()?;
    write!(s, "GET /state HTTP/1.1\r\nHost: {addr}\r\n\r\n").ok()?;
    // El simulador mantiene la conexión abierta: leer justo Content-Length.
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let n = s.read(&mut chunk).ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
        let text = String::from_utf8_lossy(&buf);
        if let Some(i) = text.find("\r\n\r\n") {
            let len: usize = text[..i]
                .lines()
                .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse().ok()))
                .flatten()?;
            if buf.len() >= i + 4 + len {
                let v: serde_json::Value = serde_json::from_slice(&buf[i + 4..i + 4 + len]).ok()?;
                return Some((v["pan"].as_f64()? as f32, v["tilt"].as_f64()? as f32));
            }
        }
    }
}

fn main() -> anyhow::Result<()> {
    let mut addr = "127.0.0.1:8899".to_string();
    let (mut w, mut h, mut fps) = (1280usize, 720usize, 30u32);
    let mut a = std::env::args().skip(1);
    while let Some(k) = a.next() {
        let v = a.next().unwrap_or_default();
        match k.as_str() {
            "--state" => addr = v,
            "--fps" => fps = v.parse()?,
            "--size" => {
                let (x, y) = v.split_once('x').ok_or_else(|| anyhow::anyhow!("--size WxH"))?;
                w = x.parse()?;
                h = y.parse()?;
            }
            _ => anyhow::bail!("opción desconocida {k}"),
        }
    }
    let pan = Arc::new(AtomicU32::new(0));
    let tilt = Arc::new(AtomicU32::new(0));
    {
        let (pan, tilt, addr) = (pan.clone(), tilt.clone(), addr.clone());
        std::thread::spawn(move || loop {
            if let Some((p, t)) = get_state(&addr) {
                pan.store(p.to_bits(), Ordering::Relaxed);
                tilt.store(t.to_bits(), Ordering::Relaxed);
            }
            std::thread::sleep(Duration::from_millis(5));
        });
    }
    // Escena: bloques pseudoaleatorios grandes, con mucho detalle para medir.
    let tex_w = w * 4;
    let tex: Vec<u8> = (0..tex_w * h)
        .map(|i| {
            let (x, y) = (i % tex_w, i / tex_w);
            let b = ((x / 24) as u32 * 7919) ^ ((y / 24) as u32 * 104729);
            (40 + (b.wrapping_mul(2654435761) >> 24) % 180) as u8
        })
        .collect();
    let mut frame = vec![128u8; w * h * 3 / 2];
    let mut out = std::io::stdout().lock();
    let period = Duration::from_secs_f64(1.0 / fps as f64);
    let mut next = Instant::now();
    loop {
        let p = f32::from_bits(pan.load(Ordering::Relaxed));
        let t = f32::from_bits(tilt.load(Ordering::Relaxed));
        let ox = (((p + 1.0) * 0.5 * (tex_w - w) as f32) as usize).min(tex_w - w);
        let oy = ((t * 200.0) as isize).rem_euclid(h as isize) as usize;
        for y in 0..h {
            let sy = (y + oy) % h;
            frame[y * w..(y + 1) * w].copy_from_slice(&tex[sy * tex_w + ox..sy * tex_w + ox + w]);
        }
        if out.write_all(&frame).is_err() {
            return Ok(());
        }
        next += period;
        let now = Instant::now();
        if next > now {
            std::thread::sleep(next - now);
        } else {
            next = now;
        }
    }
}
