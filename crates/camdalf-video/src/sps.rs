//! Reescritura del SPS para que el decodificador no retenga imágenes.
//!
//! FFmpeg retiene `max_num_reorder_frames` (H.264, VUI) o
//! `sps_max_num_reorder_pics` (H.265) imágenes antes de entregarlas aunque el
//! flujo no tenga B-frames. Muchas cámaras escriben ahí un valor > 0 "por si
//! acaso", y cada unidad cuesta un fotograma entero de retardo (33-40 ms). Si
//! no se observan B-frames reales (marcas RTP no monótonas), se reescribe a 0.

use crate::decoder::Codec;

struct BitReader<'a> {
    d: &'a [u8],
    pos: usize,
}

impl BitReader<'_> {
    fn bit(&mut self) -> Option<u32> {
        let byte = *self.d.get(self.pos / 8)?;
        let b = (byte >> (7 - (self.pos % 8))) & 1;
        self.pos += 1;
        Some(b as u32)
    }
    fn bits(&mut self, n: u32) -> Option<u32> {
        let mut v = 0u32;
        for _ in 0..n {
            v = (v << 1) | self.bit()?;
        }
        Some(v)
    }
    fn ue(&mut self) -> Option<u32> {
        let mut zeros = 0;
        while self.bit()? == 0 {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        Some(((1u64 << zeros) - 1 + self.bits(zeros)? as u64) as u32)
    }
    fn se(&mut self) -> Option<i32> {
        let k = self.ue()? as i64;
        Some(if k % 2 == 1 { ((k + 1) / 2) as i32 } else { -(k / 2) as i32 })
    }
}

#[derive(Default)]
struct BitWriter {
    out: Vec<u8>,
    nbits: usize,
}

impl BitWriter {
    fn bit(&mut self, b: u32) {
        if self.nbits.is_multiple_of(8) {
            self.out.push(0);
        }
        if b != 0 {
            let last = self.out.len() - 1;
            self.out[last] |= 1 << (7 - (self.nbits % 8));
        }
        self.nbits += 1;
    }
    fn bits(&mut self, v: u32, n: u32) {
        for i in (0..n).rev() {
            self.bit((v >> i) & 1);
        }
    }
    fn ue(&mut self, v: u32) {
        let x = v as u64 + 1;
        let len = 64 - x.leading_zeros();
        for _ in 0..len - 1 {
            self.bit(0);
        }
        for i in (0..len).rev() {
            self.bit(((x >> i) & 1) as u32);
        }
    }
}

/// Lector que copia todo lo que lee a un escritor, salvo los campos editados.
struct Copier<'a> {
    r: BitReader<'a>,
    w: BitWriter,
}

impl Copier<'_> {
    fn u(&mut self, n: u32) -> Option<u32> {
        let v = self.r.bits(n)?;
        self.w.bits(v, n);
        Some(v)
    }
    fn ue(&mut self) -> Option<u32> {
        let start = self.r.pos;
        let v = self.r.ue()?;
        self.copy_from(start);
        Some(v)
    }
    fn se(&mut self) -> Option<i32> {
        let start = self.r.pos;
        let v = self.r.se()?;
        self.copy_from(start);
        Some(v)
    }
    fn copy_from(&mut self, start: usize) {
        let end = self.r.pos;
        let mut r = BitReader { d: self.r.d, pos: start };
        while r.pos < end {
            if let Some(b) = r.bit() {
                self.w.bit(b);
            }
        }
    }
    /// Lee un ue(v) y escribe `new` en su lugar.
    fn ue_replace(&mut self, new: u32) -> Option<u32> {
        let v = self.r.ue()?;
        self.w.ue(new);
        Some(v)
    }
    /// Copia el resto de bits (incluidos los de cierre RBSP).
    fn finish(mut self) -> Vec<u8> {
        while let Some(b) = self.r.bit() {
            self.w.bit(b);
        }
        self.w.out
    }
}

fn unescape(d: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(d.len());
    let mut zeros = 0;
    for &b in d {
        if zeros >= 2 && b == 3 {
            zeros = 0;
            continue;
        }
        zeros = if b == 0 { zeros + 1 } else { 0 };
        out.push(b);
    }
    out
}

fn escape(d: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(d.len() + 8);
    let mut zeros = 0;
    for &b in d {
        if zeros >= 2 && b <= 3 {
            out.push(3);
            zeros = 0;
        }
        zeros = if b == 0 { zeros + 1 } else { 0 };
        out.push(b);
    }
    out
}

/// Recorta ceros sobrantes tras el bit de parada (pueden aparecer al acortar).
fn trim_rbsp(mut v: Vec<u8>) -> Vec<u8> {
    while v.len() > 1 && *v.last().unwrap_or(&1) == 0 {
        v.pop();
    }
    v
}

fn scaling_list(c: &mut Copier, size: usize) -> Option<()> {
    let (mut last, mut next) = (8i32, 8i32);
    for _ in 0..size {
        if next != 0 {
            let delta = c.se()?;
            next = (last + delta + 256) % 256;
        }
        last = if next == 0 { last } else { next };
    }
    Some(())
}

fn hrd(c: &mut Copier) -> Option<()> {
    let cnt = c.ue()?;
    if cnt > 31 {
        return None;
    }
    c.u(8)?;
    for _ in 0..=cnt {
        c.ue()?;
        c.ue()?;
        c.u(1)?;
    }
    c.u(20)?;
    Some(())
}

/// H.264: devuelve (valor anterior, NAL reescrito) o None si el SPS no lleva
/// bitstream_restriction o no se pudo analizar.
fn h264_rewrite(nal: &[u8], new_reorder: u32) -> Option<(u32, Vec<u8>)> {
    let rbsp = unescape(&nal[1..]);
    let mut c = Copier { r: BitReader { d: &rbsp, pos: 0 }, w: BitWriter::default() };
    let profile = c.u(8)?;
    c.u(16)?;
    c.ue()?;
    if matches!(profile, 100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135) {
        let chroma = c.ue()?;
        if chroma == 3 {
            c.u(1)?;
        }
        c.ue()?;
        c.ue()?;
        c.u(1)?;
        if c.u(1)? == 1 {
            for i in 0..(if chroma == 3 { 12 } else { 8 }) {
                if c.u(1)? == 1 {
                    scaling_list(&mut c, if i < 6 { 16 } else { 64 })?;
                }
            }
        }
    }
    c.ue()?;
    match c.ue()? {
        0 => {
            c.ue()?;
        }
        1 => {
            c.u(1)?;
            c.se()?;
            c.se()?;
            let n = c.ue()?;
            if n > 255 {
                return None;
            }
            for _ in 0..n {
                c.se()?;
            }
        }
        _ => {}
    }
    c.ue()?;
    c.u(1)?;
    c.ue()?;
    c.ue()?;
    if c.u(1)? == 0 {
        c.u(1)?;
    }
    c.u(1)?;
    if c.u(1)? == 1 {
        for _ in 0..4 {
            c.ue()?;
        }
    }
    if c.u(1)? == 0 {
        return None; // sin VUI
    }
    if c.u(1)? == 1 && c.u(8)? == 255 {
        c.u(32)?;
    }
    if c.u(1)? == 1 {
        c.u(1)?;
    }
    if c.u(1)? == 1 {
        c.u(4)?;
        if c.u(1)? == 1 {
            c.u(24)?;
        }
    }
    if c.u(1)? == 1 {
        c.ue()?;
        c.ue()?;
    }
    if c.u(1)? == 1 {
        c.u(32)?;
        c.u(32)?;
        c.u(1)?;
    }
    let nal_hrd = c.u(1)? == 1;
    if nal_hrd {
        hrd(&mut c)?;
    }
    let vcl_hrd = c.u(1)? == 1;
    if vcl_hrd {
        hrd(&mut c)?;
    }
    if nal_hrd || vcl_hrd {
        c.u(1)?;
    }
    c.u(1)?;
    if c.u(1)? == 0 {
        return None; // sin bitstream_restriction: FFmpeg empieza en 0 por sí solo
    }
    c.u(1)?;
    for _ in 0..4 {
        c.ue()?;
    }
    let old = c.ue_replace(new_reorder)?;
    let mut out = vec![nal[0]];
    out.extend(escape(&trim_rbsp(c.finish())));
    Some((old, out))
}

/// H.265: igual que h264_rewrite para sps_max_num_reorder_pics de todas las subcapas.
fn h265_rewrite(nal: &[u8], new_reorder: u32) -> Option<(u32, Vec<u8>)> {
    if nal.len() < 3 {
        return None;
    }
    let rbsp = unescape(&nal[2..]);
    let mut c = Copier { r: BitReader { d: &rbsp, pos: 0 }, w: BitWriter::default() };
    c.u(4)?;
    let max_sub = c.u(3)?;
    c.u(1)?;
    // profile_tier_level(1, max_sub)
    c.u(8)?;
    c.u(32)?;
    c.u(32)?;
    c.u(16)?;
    c.u(8)?;
    let mut prof = [false; 8];
    let mut lvl = [false; 8];
    for i in 0..max_sub as usize {
        prof[i] = c.u(1)? == 1;
        lvl[i] = c.u(1)? == 1;
    }
    if max_sub > 0 {
        for _ in max_sub..8 {
            c.u(2)?;
        }
    }
    for i in 0..max_sub as usize {
        if prof[i] {
            c.u(32)?;
            c.u(32)?;
            c.u(24)?;
        }
        if lvl[i] {
            c.u(8)?;
        }
    }
    c.ue()?;
    if c.ue()? == 3 {
        c.u(1)?;
    }
    c.ue()?;
    c.ue()?;
    if c.u(1)? == 1 {
        for _ in 0..4 {
            c.ue()?;
        }
    }
    c.ue()?;
    c.ue()?;
    c.ue()?;
    let all = c.u(1)? == 1;
    let first = if all { 0 } else { max_sub };
    let mut old_max = 0;
    for _ in first..=max_sub {
        c.ue()?;
        old_max = old_max.max(c.ue_replace(new_reorder)?);
        c.ue()?;
    }
    let mut out = nal[..2].to_vec();
    out.extend(escape(&trim_rbsp(c.finish())));
    Some((old_max, out))
}

/// Valor de reordenación declarado por un NAL SPS (None si no aplica).
pub fn sps_reorder(codec: Codec, nal: &[u8]) -> Option<u32> {
    rewrite_sps_reorder(codec, nal, 0).map(|(old, _)| old)
}

/// Reescribe la reordenación declarada de un NAL SPS. Devuelve (anterior, nuevo NAL).
pub fn rewrite_sps_reorder(codec: Codec, nal: &[u8], value: u32) -> Option<(u32, Vec<u8>)> {
    if nal.is_empty() {
        return None;
    }
    match codec {
        Codec::H264 if nal[0] & 0x1f == 7 => h264_rewrite(nal, value),
        Codec::H265 if (nal[0] >> 1) & 0x3f == 33 => h265_rewrite(nal, value),
        _ => None,
    }
}

/// Recuerda el último SPS visto para no reanalizarlo en cada fotograma clave.
#[derive(Default)]
pub struct SpsPatcher {
    last_in: Vec<u8>,
    last_out: Option<Vec<u8>>,
    /// Reordenación que declaraba la cámara en el último SPS.
    pub declared_reorder: Option<u32>,
}

impl SpsPatcher {
    /// Si la AU lleva un SPS con reordenación > 0, devuelve la AU con el SPS
    /// reescrito a 0. None = usar la AU tal cual.
    pub fn patch(&mut self, codec: Codec, au: &[u8]) -> Option<Vec<u8>> {
        let nals = crate::annexb::split_nals(au);
        let is_sps = |n: &[u8]| match codec {
            Codec::H264 => n[0] & 0x1f == 7,
            Codec::H265 => n.len() > 1 && (n[0] >> 1) & 0x3f == 33,
        };
        if !nals.iter().any(|n| is_sps(n)) {
            return None;
        }
        let mut changed = false;
        let mut out = Vec::with_capacity(au.len() + 8);
        for n in nals {
            out.extend_from_slice(&[0, 0, 0, 1]);
            if is_sps(n) {
                if n != self.last_in.as_slice() {
                    self.last_in = n.to_vec();
                    let r = rewrite_sps_reorder(codec, n, 0);
                    self.declared_reorder = r.as_ref().map(|(old, _)| *old);
                    self.last_out = r.filter(|(old, _)| *old > 0).map(|(_, nal)| nal);
                }
                if let Some(rew) = &self.last_out {
                    out.extend_from_slice(rew);
                    changed = true;
                    continue;
                }
            }
            out.extend_from_slice(n);
        }
        changed.then_some(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::annexb::split_nals;

    fn first_sps(codec: Codec, data: &[u8]) -> Vec<u8> {
        split_nals(data)
            .into_iter()
            .find(|n| rewrite_sps_reorder(codec, n, 0).is_some())
            .expect("SPS con reordenación")
            .to_vec()
    }

    #[test]
    fn exp_golomb_round_trip() {
        for v in [0u32, 1, 2, 3, 7, 8, 255, 1000, 65535] {
            let mut w = BitWriter::default();
            w.ue(v);
            w.bit(1);
            let mut r = BitReader { d: &w.out, pos: 0 };
            assert_eq!(r.ue(), Some(v));
        }
    }

    #[test]
    fn escape_round_trip() {
        let raw = [0u8, 0, 0, 0, 0, 1, 0, 0, 2, 5, 0, 0, 3];
        assert_eq!(unescape(&escape(&raw)), raw);
        assert!(!escape(&raw).windows(3).any(|w| w[0] == 0 && w[1] == 0 && w[2] <= 2));
    }

    #[test]
    fn h264_and_h265_rewrite_is_idempotent() {
        for (codec, data) in [
            (Codec::H264, &include_bytes!("probe/probe.h264")[..]),
            (Codec::H265, &include_bytes!("probe/probe.hevc")[..]),
        ] {
            let sps = first_sps(codec, data);
            let (_, up) = rewrite_sps_reorder(codec, &sps, 3).unwrap();
            assert_eq!(sps_reorder(codec, &up), Some(3), "{codec:?}");
            let (old, down) = rewrite_sps_reorder(codec, &up, 0).unwrap();
            assert_eq!(old, 3);
            assert_eq!(sps_reorder(codec, &down), Some(0));
            // Volver al valor original reproduce el SPS original bit a bit.
            let orig = sps_reorder(codec, &sps).unwrap();
            let (_, back) = rewrite_sps_reorder(codec, &down, orig).unwrap();
            assert_eq!(back, sps, "{codec:?}");
        }
    }
}
