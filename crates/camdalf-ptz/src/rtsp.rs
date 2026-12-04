//! Resolución de URLs RTSP (plantillas manuales o GetStreamUri).

use crate::http::split_host_port;
use crate::util::url_encode;
use camdalf_core::CameraProfile;

/// Destino RTSP con las credenciales separadas: el cliente RTSP decide si las
/// mete en la URL o las usa para Digest.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct RtspTarget {
    /// URL sin usuario:contraseña en la autoridad.
    pub url: String,
    pub user: String,
    pub pass: String,
    /// Las credenciales ya van en la ruta (estilo Xiongmai
    /// `user=..&password=..`); no hay que añadirlas a la autoridad.
    pub credentials_in_path: bool,
    /// Vino de GetStreamUri (no de una plantilla manual).
    pub from_onvif: bool,
}

impl RtspTarget {
    /// URL con `usuario:contraseña@` en la autoridad (codificados), salvo
    /// que las credenciales ya vayan en la ruta.
    pub fn url_with_userinfo(&self) -> String {
        if self.credentials_in_path || self.user.is_empty() {
            return self.url.clone();
        }
        match self.url.split_once("://") {
            Some((scheme, rest)) if !authority(rest).contains('@') => {
                format!("{scheme}://{}:{}@{rest}", url_encode(&self.user), url_encode(&self.pass))
            }
            _ => self.url.clone(),
        }
    }
}

fn authority(rest: &str) -> &str {
    rest.split('/').next().unwrap_or(rest)
}

fn has_path_credentials(s: &str) -> bool {
    let l = s.to_ascii_lowercase();
    (l.contains("user=") || l.contains("username=")) && (l.contains("password=") || l.contains("pwd="))
}

/// Construye la URL a partir de la ruta manual del perfil ("" = no hay).
pub fn from_template(p: &CameraProfile, main: bool) -> Option<RtspTarget> {
    let tpl = if main { &p.rtsp_main } else { &p.rtsp_sub }.trim();
    if tpl.is_empty() {
        return None;
    }
    let creds_in_path = tpl.contains("{user}") || tpl.contains("{pass}") || has_path_credentials(tpl);
    let filled = tpl.replace("{user}", &url_encode(&p.user)).replace("{pass}", &url_encode(&p.pass));
    let url = if filled.contains("://") {
        strip_userinfo(&filled)
    } else {
        let port = if p.rtsp_port == 0 { 554 } else { p.rtsp_port };
        format!("rtsp://{}:{}/{}", host_for_url(&p.host), port, filled.trim_start_matches('/'))
    };
    Some(RtspTarget {
        url,
        user: p.user.clone(),
        pass: p.pass.clone(),
        credentials_in_path: creds_in_path,
        from_onvif: false,
    })
}

/// URL de GetStreamUri: se quita cualquier userinfo y se sustituye el host
/// por el configurado (estas cámaras anuncian a veces una IP vieja).
pub fn from_onvif(uri: &str, p: &CameraProfile) -> RtspTarget {
    let clean = strip_userinfo(uri.trim());
    let url = match clean.split_once("://") {
        Some((scheme, rest)) => {
            let auth = authority(rest);
            let tail = &rest[auth.len()..];
            let port = split_host_port(auth, 554).map(|(_, port)| port).unwrap_or(554);
            format!("{scheme}://{}:{port}{tail}", host_for_url(&p.host))
        }
        None => clean,
    };
    RtspTarget {
        credentials_in_path: has_path_credentials(&url),
        url,
        user: p.user.clone(),
        pass: p.pass.clone(),
        from_onvif: true,
    }
}

fn host_for_url(h: &str) -> String {
    if h.contains(':') && !h.starts_with('[') {
        format!("[{h}]")
    } else {
        h.to_string()
    }
}

fn strip_userinfo(url: &str) -> String {
    match url.split_once("://") {
        Some((scheme, rest)) => {
            let auth = authority(rest);
            match auth.rfind('@') {
                Some(i) => format!("{scheme}://{}", &rest[i + 1..]),
                None => url.to_string(),
            }
        }
        None => url.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prof() -> CameraProfile {
        CameraProfile {
            host: "10.0.0.5".into(),
            user: "admin".into(),
            pass: "p@ss word".into(),
            rtsp_port: 554,
            ..Default::default()
        }
    }

    #[test]
    fn xiongmai_template_keeps_path_credentials() {
        let mut p = prof();
        p.rtsp_main = "user={user}&password={pass}&channel=1&stream=0.sdp?real_stream".into();
        let t = from_template(&p, true).unwrap();
        assert!(t.credentials_in_path);
        assert_eq!(
            t.url,
            "rtsp://10.0.0.5:554/user=admin&password=p%40ss%20word&channel=1&stream=0.sdp?real_stream"
        );
        assert_eq!(t.url_with_userinfo(), t.url);
    }

    #[test]
    fn dahua_template_gets_userinfo() {
        let mut p = prof();
        p.rtsp_sub = "/1/h264minor".into();
        let t = from_template(&p, false).unwrap();
        assert!(!t.credentials_in_path);
        assert_eq!(t.url, "rtsp://10.0.0.5:554/1/h264minor");
        assert_eq!(t.url_with_userinfo(), "rtsp://admin:p%40ss%20word@10.0.0.5:554/1/h264minor");
        assert!(from_template(&p, true).is_none());
    }

    #[test]
    fn onvif_uri_is_rehosted() {
        let p = prof();
        let t = from_onvif("rtsp://x:y@192.168.0.254:5544/1/h264major", &p);
        assert_eq!(t.url, "rtsp://10.0.0.5:5544/1/h264major");
        let t = from_onvif("rtsp://192.168.1.10/user=admin&password=&channel=1&stream=0.sdp?", &p);
        assert_eq!(t.url, "rtsp://10.0.0.5:554/user=admin&password=&channel=1&stream=0.sdp?");
        assert!(t.credentials_in_path);
    }
}
