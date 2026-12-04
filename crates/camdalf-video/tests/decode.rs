//! Pruebas del decodificador con clips reales. Se adaptan a lo que haya en la
//! máquina: en el toolbox/host (ffmpeg-free) sólo hay H.264 por libopenh264;
//! dentro del runtime Flatpak 26.08 hay h264/hevc nativos y VAAPI.
//! Para ejecutarlas en el runtime: compilar con `cargo test --no-run` y lanzar
//! el ejecutable con `flatpak run --device=dri --command=<test> org.freedesktop.Platform//26.08`.

use camdalf_video::annexb::{split_access_units, split_nals};
use camdalf_video::sps::{rewrite_sps_reorder, SpsPatcher};
use camdalf_video::{probe_decoders, Codec, Decoder, DecoderKind, HwPolicy};

const H264: &[u8] = include_bytes!("data/ip12.h264");
const HEVC: &[u8] = include_bytes!("data/ip12.hevc");

fn clip(codec: Codec) -> &'static [u8] {
    match codec {
        Codec::H264 => H264,
        Codec::H265 => HEVC,
    }
}

/// Decodifica y devuelve (imágenes, máxima retención en AU, tipo, nombre).
fn run(codec: Codec, aus: &[Vec<u8>], policy: HwPolicy) -> Option<(usize, i64, DecoderKind, String)> {
    let mut d = match Decoder::new(codec, policy) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("omitido {codec:?} {policy:?}: {e:#}");
            return None;
        }
    };
    let (mut n, mut hold, mut kind) = (0, 0i64, DecoderKind::Software);
    for (i, au) in aus.iter().enumerate() {
        let mut got = Vec::new();
        d.decode(au, i as i64, &mut |p| got.push(p)).expect("decode");
        for p in got {
            assert_eq!((p.width, p.height), (320, 240));
            hold = hold.max(i as i64 - p.tag);
            kind = p.kind;
            n += 1;
        }
    }
    Some((n, hold, kind, d.decoder_name().to_string()))
}

fn with_reorder(codec: Codec, aus: &[Vec<u8>], value: u32) -> Vec<Vec<u8>> {
    aus.iter()
        .map(|au| {
            let mut out = Vec::new();
            for n in split_nals(au) {
                out.extend_from_slice(&[0, 0, 0, 1]);
                match rewrite_sps_reorder(codec, n, value) {
                    Some((_, rew)) => out.extend_from_slice(&rew),
                    None => out.extend_from_slice(n),
                }
            }
            out
        })
        .collect()
}

#[test]
fn probe_reports_something() {
    let caps = probe_decoders();
    eprintln!("sondeo: {} / notas: {:?}", caps.summary(), caps.notes);
    assert!(caps.h264_software || caps.h264_vaapi, "no hay ningún decodificador H.264");
}

#[test]
fn every_access_unit_comes_out_immediately() {
    for codec in [Codec::H264, Codec::H265] {
        let aus = split_access_units(codec, clip(codec));
        assert_eq!(aus.len(), 12);
        for policy in [HwPolicy::Never, HwPolicy::Require] {
            let Some((n, hold, kind, name)) = run(codec, &aus, policy) else { continue };
            eprintln!("{codec:?} {policy:?}: {name} {kind:?} -> {n} imágenes, retención {hold}");
            if policy == HwPolicy::Require {
                assert_eq!(kind, DecoderKind::Vaapi);
            }
            // libopenh264 (sólo en el host sin runtime) retiene 1 en perfil High.
            if name != "libopenh264" {
                assert_eq!(n, 12, "{name}");
                assert_eq!(hold, 0, "{name} retiene imágenes");
            }
        }
    }
}

#[test]
fn sps_patch_removes_reorder_hold() {
    for codec in [Codec::H264, Codec::H265] {
        let aus = split_access_units(codec, clip(codec));
        let inflated = with_reorder(codec, &aus, 2);
        let mut patcher = SpsPatcher::default();
        let patched: Vec<Vec<u8>> = inflated.iter().map(|au| patcher.patch(codec, au).unwrap_or_else(|| au.clone())).collect();
        assert_eq!(patcher.declared_reorder, Some(2));
        for policy in [HwPolicy::Never, HwPolicy::Require] {
            let Some((_, hold_inflated, _, name)) = run(codec, &inflated, policy) else { continue };
            let (n, hold_patched, _, _) = run(codec, &patched, policy).expect("segunda apertura");
            eprintln!("{codec:?} {policy:?} {name}: retención con reorder=2: {hold_inflated}; tras parche: {hold_patched}");
            if name == "libopenh264" {
                continue;
            }
            assert!(hold_inflated >= 1, "{name}: se esperaba que FFmpeg retuviera imágenes");
            assert_eq!(hold_patched, 0, "{name}: el parche no quitó la retención");
            assert_eq!(n, 12);
        }
    }
}
