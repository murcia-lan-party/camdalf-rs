//! Utilidades pequeñas sin dependencias: fechas UTC, codificación de URL,
//! cuantización de velocidades.

use std::time::{SystemTime, UNIX_EPOCH};

/// Segundos Unix actuales (UTC) más un desfase.
pub fn unix_now_offset(offset_secs: i64) -> (i64, u32) {
    let d = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    (d.as_secs() as i64 + offset_secs, d.subsec_millis())
}

/// Días desde 1970-01-01 para una fecha civil (algoritmo de H. Hinnant).
pub fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let m = m as i64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

pub fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

pub struct Civil {
    pub year: i64,
    pub month: u32,
    pub day: u32,
    pub hour: u32,
    pub minute: u32,
    pub second: u32,
}

pub fn civil_from_unix(secs: i64) -> Civil {
    let days = secs.div_euclid(86400);
    let rem = secs.rem_euclid(86400);
    let (year, month, day) = civil_from_days(days);
    Civil {
        year,
        month,
        day,
        hour: (rem / 3600) as u32,
        minute: ((rem % 3600) / 60) as u32,
        second: (rem % 60) as u32,
    }
}

pub fn unix_from_civil(c: &Civil) -> i64 {
    days_from_civil(c.year, c.month, c.day) * 86400
        + c.hour as i64 * 3600
        + c.minute as i64 * 60
        + c.second as i64
}

/// Formato xs:dateTime en UTC con milisegundos: 2026-12-04T10:00:00.123Z
pub fn format_utc(secs: i64, millis: u32) -> String {
    let c = civil_from_unix(secs);
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
        c.year, c.month, c.day, c.hour, c.minute, c.second, millis
    )
}

/// Interpreta "YYYY-MM-DDTHH:MM:SS[.fff]Z" (solo UTC). Devuelve segundos Unix.
pub fn parse_utc(s: &str) -> Option<i64> {
    let s = s.trim();
    let b = s.as_bytes();
    if b.len() < 19 {
        return None;
    }
    let num = |r: std::ops::Range<usize>| s.get(r)?.parse::<u32>().ok();
    let c = Civil {
        year: num(0..4)? as i64,
        month: num(5..7)?,
        day: num(8..10)?,
        hour: num(11..13)?,
        minute: num(14..16)?,
        second: num(17..19)?,
    };
    Some(unix_from_civil(&c))
}

/// Codificación de componente de URL (RFC 3986, solo deja los no reservados).
pub fn url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

pub fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            c => out.push(c),
        }
    }
    out
}

/// Cuantiza un eje a pasos de 1/steps con zona muerta.
/// Así el temblor del joystick no genera peticiones nuevas.
pub fn quantize_axis(v: f32, deadband: f32, steps: u32) -> f32 {
    if !v.is_finite() || v.abs() < deadband {
        return 0.0;
    }
    let steps = steps.max(1) as f32;
    let q = (v.abs() * steps).round().max(1.0) / steps;
    q.min(1.0).copysign(v)
}

/// Formato de número corto para SOAP (sin notación exponencial).
pub fn fnum(v: f32) -> String {
    let s = format!("{:.4}", v);
    let s = s.trim_end_matches('0').trim_end_matches('.');
    if s.is_empty() || s == "-" || s == "-0" {
        "0".to_string()
    } else {
        s.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn civil_round_trip() {
        for secs in [0i64, 951_782_400, 1_796_380_800, 4_102_444_799] {
            let c = civil_from_unix(secs);
            assert_eq!(unix_from_civil(&c), secs);
        }
        assert_eq!(format_utc(1_796_342_400, 5), "2026-12-04T00:00:00.005Z");
        assert_eq!(parse_utc("2026-12-04T10:40:00Z"), Some(1_796_380_800));
    }

    #[test]
    fn quantize() {
        assert_eq!(quantize_axis(0.03, 0.05, 16), 0.0);
        assert_eq!(quantize_axis(0.06, 0.05, 16), 1.0 / 16.0);
        assert_eq!(quantize_axis(-0.51, 0.05, 16), -0.5);
        assert_eq!(quantize_axis(0.49, 0.05, 16), 0.5);
        assert_eq!(quantize_axis(f32::NAN, 0.05, 16), 0.0);
        assert_eq!(quantize_axis(2.0, 0.05, 16), 1.0);
    }

    #[test]
    fn encode() {
        assert_eq!(url_encode("a b&c@d"), "a%20b%26c%40d");
        assert_eq!(fnum(0.5), "0.5");
        assert_eq!(fnum(-0.0), "0");
        assert_eq!(fnum(1.0), "1");
        assert_eq!(fnum(-0.0625), "-0.0625");
    }
}
