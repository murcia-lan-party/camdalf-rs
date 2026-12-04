//! Instantáneas del último fotograma (PNG o JPEG, codificadores en Rust puro).

use crate::convert::nv12_to_rgb24;
use anyhow::{bail, Context, Result};
use camdalf_core::{FrameSlot, VideoFrame};
use std::path::Path;

fn rgb(frame: &VideoFrame) -> Vec<u8> {
    nv12_to_rgb24(
        &frame.y,
        frame.y_stride,
        &frame.uv,
        frame.uv_stride,
        frame.width as usize,
        frame.height as usize,
        frame.full_range,
        frame.bt709,
    )
}

pub fn save_png(frame: &VideoFrame, path: &Path) -> Result<()> {
    let file = std::fs::File::create(path).with_context(|| format!("no se pudo crear {}", path.display()))?;
    let mut enc = png::Encoder::new(std::io::BufWriter::new(file), frame.width, frame.height);
    enc.set_color(png::ColorType::Rgb);
    enc.set_depth(png::BitDepth::Eight);
    // La compresión rápida basta: es una captura, no un archivo.
    enc.set_compression(png::Compression::Fast);
    let mut w = enc.write_header()?;
    w.write_image_data(&rgb(frame))?;
    w.finish()?;
    Ok(())
}

pub fn save_jpeg(frame: &VideoFrame, path: &Path, quality: u8) -> Result<()> {
    if frame.width > u16::MAX as u32 || frame.height > u16::MAX as u32 {
        bail!("imagen demasiado grande para JPEG");
    }
    let enc = jpeg_encoder::Encoder::new_file(path, quality.clamp(1, 100))
        .with_context(|| format!("no se pudo crear {}", path.display()))?;
    enc.encode(&rgb(frame), frame.width as u16, frame.height as u16, jpeg_encoder::ColorType::Rgb)?;
    Ok(())
}

/// Guarda el último fotograma del buzón; el formato sale de la extensión
/// (.png, o .jpg/.jpeg con calidad 92).
pub fn save_snapshot(slot: &FrameSlot, path: &Path) -> Result<()> {
    let Some(frame) = slot.latest() else {
        bail!("todavía no hay imagen que capturar");
    };
    match path.extension().and_then(|e| e.to_str()).map(|e| e.to_ascii_lowercase()).as_deref() {
        Some("jpg") | Some("jpeg") => save_jpeg(&frame, path, 92),
        _ => save_png(&frame, path),
    }
}
