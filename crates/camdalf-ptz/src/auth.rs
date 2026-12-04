//! Autenticación: WS-Security UsernameToken (ONVIF), HTTP Basic y HTTP Digest
//! con reutilización del nonce (sin un 401 por petición).

use base64::Engine;
use sha1::{Digest, Sha1};
use std::sync::atomic::{AtomicU64, Ordering};

pub fn b64(data: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(data)
}

pub fn b64_decode(s: &str) -> Option<Vec<u8>> {
    base64::engine::general_purpose::STANDARD.decode(s.trim()).ok()
}

pub fn sha1(data: &[u8]) -> [u8; 20] {
    let d = Sha1::digest(data);
    let mut out = [0u8; 20];
    out.copy_from_slice(d.as_slice());
    out
}

pub fn md5_hex(data: &[u8]) -> String {
    format!("{:x}", md5::compute(data))
}

static NONCE_CTR: AtomicU64 = AtomicU64::new(0);

/// Nonce de 16 bytes. No necesita calidad criptográfica: solo que no se repita.
pub fn fresh_nonce() -> [u8; 16] {
    let n = NONCE_CTR.fetch_add(1, Ordering::Relaxed);
    let t = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let mut seed = Vec::with_capacity(40);
    seed.extend_from_slice(&n.to_le_bytes());
    seed.extend_from_slice(&t.to_le_bytes());
    seed.extend_from_slice(&std::process::id().to_le_bytes());
    let h = sha1(&seed);
    let mut out = [0u8; 16];
    out.copy_from_slice(&h[..16]);
    out
}

/// PasswordDigest = Base64(SHA1(nonce ‖ created ‖ password)).
pub fn wsse_digest(nonce: &[u8], created: &str, password: &str) -> String {
    let mut buf = Vec::with_capacity(nonce.len() + created.len() + password.len());
    buf.extend_from_slice(nonce);
    buf.extend_from_slice(created.as_bytes());
    buf.extend_from_slice(password.as_bytes());
    b64(&sha1(&buf))
}

/// Cabecera SOAP con UsernameToken. `created` ya viene corregido con el
/// desfase de reloj de la cámara.
pub fn wsse_header(user: &str, password: &str, created: &str) -> String {
    let nonce = fresh_nonce();
    let digest = wsse_digest(&nonce, created, password);
    format!(
        concat!(
            "<s:Header><wsse:Security s:mustUnderstand=\"1\" ",
            "xmlns:wsse=\"http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-wssecurity-secext-1.0.xsd\" ",
            "xmlns:wsu=\"http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-wssecurity-utility-1.0.xsd\">",
            "<wsse:UsernameToken><wsse:Username>{}</wsse:Username>",
            "<wsse:Password Type=\"http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-username-token-profile-1.0#PasswordDigest\">{}</wsse:Password>",
            "<wsse:Nonce EncodingType=\"http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-soap-message-security-1.0#Base64Binary\">{}</wsse:Nonce>",
            "<wsu:Created>{}</wsu:Created></wsse:UsernameToken></wsse:Security></s:Header>"
        ),
        crate::util::xml_escape(user),
        digest,
        b64(&nonce),
        created
    )
}

pub fn basic(user: &str, pass: &str) -> String {
    format!("Basic {}", b64(format!("{user}:{pass}").as_bytes()))
}

/// Estado Digest cacheado por conexión: se calcula una vez con el reto del
/// servidor y después se envía de forma preventiva con nc creciente.
#[derive(Debug, Clone)]
pub struct DigestState {
    realm: String,
    nonce: String,
    opaque: Option<String>,
    qop_auth: bool,
    algorithm: Option<String>,
    nc: u32,
}

impl DigestState {
    /// Lee un reto `WWW-Authenticate: Digest ...`.
    pub fn from_challenge(header: &str) -> Option<DigestState> {
        let rest = header.trim();
        let rest = rest.strip_prefix("Digest").or_else(|| rest.strip_prefix("digest"))?;
        let params = parse_auth_params(rest);
        let get = |k: &str| params.iter().find(|(n, _)| n.eq_ignore_ascii_case(k)).map(|(_, v)| v.clone());
        let qop = get("qop").unwrap_or_default();
        Some(DigestState {
            realm: get("realm").unwrap_or_default(),
            nonce: get("nonce")?,
            opaque: get("opaque"),
            qop_auth: qop.split(',').any(|q| q.trim().eq_ignore_ascii_case("auth")),
            algorithm: get("algorithm"),
            nc: 0,
        })
    }

    pub fn authorization(&mut self, method: &str, uri: &str, user: &str, pass: &str) -> String {
        self.nc += 1;
        let cnonce = format!("{:x}", md5::compute(fresh_nonce()));
        self.authorization_with(method, uri, user, pass, &cnonce)
    }

    fn authorization_with(&self, method: &str, uri: &str, user: &str, pass: &str, cnonce: &str) -> String {
        let ha1 = md5_hex(format!("{user}:{}:{pass}", self.realm).as_bytes());
        let ha2 = md5_hex(format!("{method}:{uri}").as_bytes());
        let nc = format!("{:08x}", self.nc);
        let response = if self.qop_auth {
            md5_hex(format!("{ha1}:{}:{nc}:{cnonce}:auth:{ha2}", self.nonce).as_bytes())
        } else {
            md5_hex(format!("{ha1}:{}:{ha2}", self.nonce).as_bytes())
        };
        let mut h = format!(
            "Digest username=\"{user}\", realm=\"{}\", nonce=\"{}\", uri=\"{uri}\", response=\"{response}\"",
            self.realm, self.nonce
        );
        if self.qop_auth {
            h.push_str(&format!(", qop=auth, nc={nc}, cnonce=\"{cnonce}\""));
        }
        if let Some(o) = &self.opaque {
            h.push_str(&format!(", opaque=\"{o}\""));
        }
        if let Some(a) = &self.algorithm {
            h.push_str(&format!(", algorithm={a}"));
        }
        h
    }
}

/// Parámetros `k=v` / `k="v"` separados por comas.
pub fn parse_auth_params(s: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        while i < b.len() && (b[i] == b',' || b[i].is_ascii_whitespace()) {
            i += 1;
        }
        let ks = i;
        while i < b.len() && b[i] != b'=' && b[i] != b',' {
            i += 1;
        }
        let key = s[ks..i].trim().to_string();
        if i >= b.len() || b[i] == b',' {
            continue;
        }
        i += 1;
        let val = if i < b.len() && b[i] == b'"' {
            i += 1;
            let mut v = String::new();
            while i < b.len() && b[i] != b'"' {
                if b[i] == b'\\' && i + 1 < b.len() {
                    i += 1;
                }
                v.push(b[i] as char);
                i += 1;
            }
            i += 1;
            v
        } else {
            let vs = i;
            while i < b.len() && b[i] != b',' {
                i += 1;
            }
            s[vs..i].trim().to_string()
        };
        if !key.is_empty() {
            out.push((key, val));
        }
    }
    out
}

/// Autenticación HTTP de un canal: Basic preventivo o Digest cacheado.
#[derive(Debug, Clone, Default)]
pub enum HttpAuth {
    #[default]
    Unknown,
    Basic,
    Digest(DigestState),
}

impl HttpAuth {
    /// Cabecera Authorization preventiva, si ya conocemos el esquema.
    pub fn header(&mut self, method: &str, uri: &str, user: &str, pass: &str) -> Option<String> {
        match self {
            HttpAuth::Unknown => None,
            HttpAuth::Basic => Some(basic(user, pass)),
            HttpAuth::Digest(d) => Some(d.authorization(method, uri, user, pass)),
        }
    }

    /// Aprende del 401. Devuelve false si no hay nada nuevo que probar.
    pub fn learn<'a>(&mut self, challenges: impl Iterator<Item = &'a str>) -> bool {
        let mut basic_offered = false;
        for c in challenges {
            if let Some(d) = DigestState::from_challenge(c) {
                *self = HttpAuth::Digest(d);
                return true;
            }
            if c.trim_start().to_ascii_lowercase().starts_with("basic") {
                basic_offered = true;
            }
        }
        if basic_offered && !matches!(self, HttpAuth::Basic) {
            *self = HttpAuth::Basic;
            return true;
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wsse_digest_vector() {
        // Vector calculado aparte con Python:
        // base64(sha1(bytes(range(16)) + b"2026-12-04T10:00:00.000Z" + b"secreto"))
        let nonce: Vec<u8> = (0u8..16).collect();
        assert_eq!(
            wsse_digest(&nonce, "2026-12-04T10:00:00.000Z", "secreto"),
            "w8o56lvpb/ABvTk2I+rvg4+EUVY="
        );
    }

    #[test]
    fn digest_rfc2617_vector() {
        // Ejemplo de la RFC 2617 §3.5.
        let ch = r#"Digest realm="testrealm@host.com", qop="auth,auth-int", nonce="dcd98b7102dd2f0e8b11d0f600bfb0c093", opaque="5ccc069c403ebaf9f0171e9517f40e41""#;
        let mut d = DigestState::from_challenge(ch).unwrap();
        d.nc = 1;
        let h = d.authorization_with("GET", "/dir/index.html", "Mufasa", "Circle Of Life", "0a4f113b");
        assert!(h.contains("response=\"6629fae49393a05397450978507c4ef1\""), "{h}");
        assert!(h.contains("nc=00000001"));
        assert!(h.contains("opaque=\"5ccc069c403ebaf9f0171e9517f40e41\""));
    }

    #[test]
    fn learns_scheme() {
        let mut a = HttpAuth::Unknown;
        assert!(a.learn(["Basic realm=\"x\""].into_iter()));
        assert!(matches!(a, HttpAuth::Basic));
        assert!(!a.learn(["Basic realm=\"x\""].into_iter()));
        assert!(a.learn(["Digest realm=\"r\", nonce=\"n\", qop=\"auth\""].into_iter()));
        assert!(matches!(a, HttpAuth::Digest(_)));
    }
}
