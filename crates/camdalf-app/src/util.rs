//! Utilidades pequeñas sin estado.

use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Fecha y hora local (año, mes, día, hora, minuto, segundo).
pub fn local_time(t: SystemTime) -> (i32, u32, u32, u32, u32, u32) {
    let secs = t.duration_since(UNIX_EPOCH).unwrap_or(Duration::ZERO).as_secs() as libc::time_t;
    // SAFETY: localtime_r sólo escribe en `tm`, que es nuestro.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let ok = unsafe { !libc::localtime_r(&secs, &mut tm).is_null() };
    if !ok {
        return (1970, 1, 1, 0, 0, 0);
    }
    (
        tm.tm_year + 1900,
        (tm.tm_mon + 1) as u32,
        tm.tm_mday as u32,
        tm.tm_hour as u32,
        tm.tm_min as u32,
        tm.tm_sec as u32,
    )
}

pub fn hms(t: SystemTime) -> String {
    let (_, _, _, h, m, s) = local_time(t);
    format!("{h:02}:{m:02}:{s:02}")
}

pub fn stamp(t: SystemTime) -> String {
    let (y, mo, d, h, mi, s) = local_time(t);
    format!("{y:04}{mo:02}{d:02}_{h:02}{mi:02}{s:02}")
}

/// Carpeta de imágenes del usuario (XDG_PICTURES_DIR, en español suele ser ~/Imágenes)
/// más "Camdalf".
pub fn snapshot_dir() -> PathBuf {
    let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
    let from_dirs = std::fs::read_to_string(home.join(".config/user-dirs.dirs")).ok().and_then(|s| {
        s.lines().find_map(|l| {
            let v = l.trim().strip_prefix("XDG_PICTURES_DIR=")?;
            let v = v.trim_matches('"').replace("$HOME", &home.to_string_lossy());
            Some(PathBuf::from(v))
        })
    });
    from_dirs
        .filter(|p| p.is_absolute() && *p != home)
        .unwrap_or_else(|| home.join("Pictures"))
        .join("Camdalf")
}

/// Estadísticos de una lista de milisegundos: (mín, mediana, máx).
pub fn min_med_max(v: &[f32]) -> Option<(f32, f32, f32)> {
    if v.is_empty() {
        return None;
    }
    let mut s: Vec<f32> = v.iter().copied().filter(|x| x.is_finite()).collect();
    if s.is_empty() {
        return None;
    }
    s.sort_by(|a, b| a.total_cmp(b));
    let n = s.len();
    let med = if n % 2 == 1 { s[n / 2] } else { (s[n / 2 - 1] + s[n / 2]) / 2.0 };
    Some((s[0], med, s[n - 1]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn median() {
        assert_eq!(min_med_max(&[3.0, 1.0, 2.0]), Some((1.0, 2.0, 3.0)));
        assert_eq!(min_med_max(&[4.0, 1.0, 2.0, 3.0]), Some((1.0, 2.5, 4.0)));
        assert_eq!(min_med_max(&[]), None);
    }

    #[test]
    fn stamp_format() {
        let s = stamp(SystemTime::now());
        assert_eq!(s.len(), 15);
        assert_eq!(&s[8..9], "_");
    }
}
