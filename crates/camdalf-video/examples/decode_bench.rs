//! Hito 1: decodifica un fichero Annex-B (.h264/.hevc) e imprime los tiempos
//! por fotograma de decodificación y descarga.
//!
//!   decode_bench FICHERO [auto|sw|hw]

use camdalf_video::{annexb, probe_decoders, Codec, Decoder, HwPolicy};
use std::time::Instant;

fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let path = args.next().ok_or_else(|| anyhow::anyhow!("uso: decode_bench FICHERO [auto|sw|hw]"))?;
    let policy = match args.next().as_deref() {
        Some("sw") => HwPolicy::Never,
        Some("hw") => HwPolicy::Require,
        _ => HwPolicy::Auto,
    };
    let caps = probe_decoders();
    println!("sondeo: {} (libavcodec {})", caps.summary(), caps.libavcodec_version);
    for n in &caps.notes {
        println!("  nota: {n}");
    }
    let codec = if path.ends_with(".hevc") || path.ends_with(".h265") { Codec::H265 } else { Codec::H264 };
    if codec == Codec::H265 && !caps.hevc_vaapi && !caps.hevc_software {
        println!("H.265 NO disponible en este FFmpeg: lanza Camdalf dentro del runtime Flatpak.");
        return Ok(());
    }
    let data = std::fs::read(&path)?;
    let aus = annexb::split_access_units(codec, &data);
    let mut dec = Decoder::new(codec, policy)?;
    println!("{}: {} AU, decodificador {} (VAAPI intentado: {})", path, aus.len(), dec.decoder_name(), dec.hw_attempted());
    let mut n = 0u64;
    let (mut sum_dec, mut sum_dl, mut max_total) = (0u64, 0u64, 0u64);
    let mut out_frames = 0u64;
    let t0 = Instant::now();
    let mut first = None;
    for (i, au) in aus.iter().enumerate() {
        let mut got = Vec::new();
        dec.decode(au, i as i64, &mut |p| got.push(p))?;
        let t = dec.timing;
        for p in got {
            if first.is_none() {
                first = Some(format!("{}x{} {} full_range={} bt709={} bits={}", p.width, p.height, p.kind.label(), p.full_range, p.bt709, p.src_bits));
            }
            if p.tag != i as i64 {
                println!("  AU {i} -> imagen de la AU {} (retenida {} AU)", p.tag, i as i64 - p.tag);
            }
            out_frames += 1;
            dec.recycle(p.y);
            dec.recycle(p.uv);
        }
        if i < 5 || i % 25 == 0 {
            println!("  AU {i:4}: decode {:6.2} ms  descarga+NV12 {:6.2} ms (mapear {:5.2})", t.decode_us as f64 / 1e3, t.download_us as f64 / 1e3, t.map_us as f64 / 1e3);
        }
        if i >= 3 {
            n += 1;
            sum_dec += t.decode_us;
            sum_dl += t.download_us;
            max_total = max_total.max(t.decode_us + t.download_us);
        }
    }
    println!("primera imagen: {}", first.unwrap_or_default());
    println!(
        "RESUMEN {}: {} AU -> {} imágenes, media decode {:.2} ms + descarga {:.2} ms, máx {:.2} ms, reorder_delay={}, total {:.0} ms",
        dec.decoder_name(),
        aus.len(),
        out_frames,
        sum_dec as f64 / n.max(1) as f64 / 1e3,
        sum_dl as f64 / n.max(1) as f64 / 1e3,
        max_total as f64 / 1e3,
        dec.reorder_delay(),
        t0.elapsed().as_secs_f64() * 1e3
    );
    Ok(())
}
