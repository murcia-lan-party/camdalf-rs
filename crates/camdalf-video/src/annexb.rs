//! Utilidades mínimas de Annex-B (H.264/H.265): separar NAL y agrupar en
//! unidades de acceso. Sólo se usan para herramientas, pruebas y el sondeo;
//! en directo retina ya entrega unidades de acceso completas.

use crate::decoder::Codec;

/// Devuelve los NAL (sin código de inicio) de un búfer Annex-B.
pub fn split_nals(data: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            starts.push(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut out = Vec::with_capacity(starts.len());
    for (k, &s) in starts.iter().enumerate() {
        let mut e = starts.get(k + 1).map(|&n| n - 3).unwrap_or(data.len());
        // El cero extra de un código de 4 bytes pertenece al siguiente NAL.
        while e > s && data[e - 1] == 0 && k + 1 < starts.len() {
            e -= 1;
        }
        if e > s {
            out.push(&data[s..e]);
        }
    }
    out
}

/// Tipo de NAL según el códec.
pub fn nal_type(codec: Codec, nal: &[u8]) -> u8 {
    match codec {
        Codec::H264 => nal[0] & 0x1f,
        Codec::H265 => (nal[0] >> 1) & 0x3f,
    }
}

pub fn is_vcl(codec: Codec, nal: &[u8]) -> bool {
    let t = nal_type(codec, nal);
    match codec {
        Codec::H264 => (1..=5).contains(&t),
        Codec::H265 => t < 32,
    }
}

pub fn is_keyframe_nal(codec: Codec, nal: &[u8]) -> bool {
    let t = nal_type(codec, nal);
    match codec {
        Codec::H264 => t == 5,
        Codec::H265 => (16..=23).contains(&t),
    }
}

/// ¿Es el primer segmento de una imagen nueva?
fn first_slice(codec: Codec, nal: &[u8]) -> bool {
    match codec {
        // first_mb_in_slice es ue(v): vale 0 sii el primer bit es 1.
        Codec::H264 => nal.len() > 1 && nal[1] & 0x80 != 0,
        Codec::H265 => nal.len() > 2 && nal[2] & 0x80 != 0,
    }
}

/// Agrupa un flujo Annex-B en unidades de acceso (cada una vuelve a llevar
/// códigos de inicio de 4 bytes).
pub fn split_access_units(codec: Codec, data: &[u8]) -> Vec<Vec<u8>> {
    let mut aus: Vec<Vec<u8>> = Vec::new();
    let mut cur: Vec<u8> = Vec::new();
    let mut cur_has_vcl = false;
    for nal in split_nals(data) {
        let vcl = is_vcl(codec, nal);
        let starts_new = if vcl {
            cur_has_vcl && first_slice(codec, nal)
        } else {
            // AUD/SPS/PPS/VPS/SEI tras una imagen abren la siguiente.
            let t = nal_type(codec, nal);
            let prefix = match codec {
                Codec::H264 => matches!(t, 6..=9),
                Codec::H265 => matches!(t, 32..=35 | 39),
            };
            cur_has_vcl && prefix
        };
        if starts_new {
            aus.push(std::mem::take(&mut cur));
            cur_has_vcl = false;
        }
        cur.extend_from_slice(&[0, 0, 0, 1]);
        cur.extend_from_slice(nal);
        cur_has_vcl |= vcl;
    }
    if !cur.is_empty() {
        aus.push(cur);
    }
    aus
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_clips_are_single_keyframe_aus() {
        let h264 = include_bytes!("probe/probe.h264");
        let aus = split_access_units(Codec::H264, h264);
        assert_eq!(aus.len(), 1);
        assert!(split_nals(&aus[0]).iter().any(|n| is_keyframe_nal(Codec::H264, n)));
        let hevc = include_bytes!("probe/probe.hevc");
        let aus = split_access_units(Codec::H265, hevc);
        assert_eq!(aus.len(), 1);
        assert!(split_nals(&aus[0]).iter().any(|n| is_keyframe_nal(Codec::H265, n)));
    }

    #[test]
    fn splits_three_and_four_byte_start_codes() {
        let d = [0, 0, 0, 1, 0x67, 1, 2, 0, 0, 1, 0x68, 3];
        let n = split_nals(&d);
        assert_eq!(n, vec![&[0x67, 1, 2][..], &[0x68, 3][..]]);
    }
}
