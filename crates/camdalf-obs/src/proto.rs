//! Constantes y autenticación del protocolo obs-websocket v5.

use base64::Engine;
use sha2::{Digest, Sha256};

pub const RPC_VERSION: u64 = 1;

pub mod op {
    pub const HELLO: u64 = 0;
    pub const IDENTIFY: u64 = 1;
    pub const IDENTIFIED: u64 = 2;
    pub const EVENT: u64 = 5;
    pub const REQUEST: u64 = 6;
    pub const REQUEST_RESPONSE: u64 = 7;
}

pub mod sub {
    pub const GENERAL: u64 = 1 << 0;
    pub const CONFIG: u64 = 1 << 1;
    pub const SCENES: u64 = 1 << 2;
    pub const INPUTS: u64 = 1 << 3;
    pub const TRANSITIONS: u64 = 1 << 4;
    pub const UI: u64 = 1 << 10;
    pub const INPUT_ACTIVE_STATE_CHANGED: u64 = 1 << 17;
    pub const INPUT_SHOW_STATE_CHANGED: u64 = 1 << 18;
}

/// Sin InputVolumeMeters ni SceneItemTransformChanged: son de alto volumen y no los usamos.
/// StudioModeStateChanged vive en la categoría Ui.
pub const EVENT_SUBSCRIPTIONS: u64 = sub::GENERAL
    | sub::CONFIG
    | sub::SCENES
    | sub::INPUTS
    | sub::TRANSITIONS
    | sub::UI
    | sub::INPUT_ACTIVE_STATE_CHANGED
    | sub::INPUT_SHOW_STATE_CHANGED;

pub mod close {
    pub const AUTHENTICATION_FAILED: u16 = 4009;
    pub const UNSUPPORTED_RPC_VERSION: u16 = 4010;
}

pub mod status {
    pub const UNKNOWN_REQUEST_TYPE: i64 = 204;
    pub const STUDIO_MODE_ACTIVE: i64 = 505;
    pub const STUDIO_MODE_NOT_ACTIVE: i64 = 506;
    pub const RESOURCE_NOT_FOUND: i64 = 600;
    pub const RESOURCE_ALREADY_EXISTS: i64 = 601;
}

/// auth = base64(sha256(base64(sha256(password + salt)) + challenge))
pub fn auth_string(password: &str, salt: &str, challenge: &str) -> String {
    let b64 = base64::engine::general_purpose::STANDARD;
    let secret = b64.encode(Sha256::digest(format!("{password}{salt}").as_bytes()));
    b64.encode(Sha256::digest(format!("{secret}{challenge}").as_bytes()))
}

/// Texto en castellano para los códigos de estado de petición más habituales.
pub fn describe_status(code: i64) -> &'static str {
    match code {
        status::UNKNOWN_REQUEST_TYPE => "petición desconocida para esta versión de OBS",
        status::STUDIO_MODE_ACTIVE => "el modo estudio está activo",
        status::STUDIO_MODE_NOT_ACTIVE => "el modo estudio no está activo",
        status::RESOURCE_NOT_FOUND => "no existe",
        status::RESOURCE_ALREADY_EXISTS => "ya existe",
        300..=399 => "faltan datos o son inválidos",
        500..=599 => "OBS no está en el estado adecuado",
        700..=799 => "OBS no pudo completar la petición",
        _ => "error",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Valores de ejemplo de docs/generated/protocol.md; el resultado esperado se calculó
    /// aparte con `openssl dgst -sha256 -binary | base64`.
    #[test]
    fn auth_matches_protocol_docs_example() {
        assert_eq!(
            auth_string(
                "supersecretpassword",
                "lM1GncleQOaCu9lT1yeUZhFYnqhsLLP1G5lAGo3ixaI=",
                "+IxH4CnCiqpX1rM9scsNynZzbOe4KhDeYcTNS3PDaeY="
            ),
            "1Ct943GAT+6YQUUX47Ia/ncufilbe6+oD6lY+5kaCu4="
        );
    }
}
