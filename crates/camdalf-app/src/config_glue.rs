//! Formulario de conexión y lista de cámaras guardadas (sin egui).

use camdalf_core::{AppConfig, CameraProfile, PtzBackendKind};

/// Plantillas de rutas RTSP por familia (principal, secundario). {user}/{pass}
/// se sustituyen al conectar.
pub const RTSP_TEMPLATES: &[(&str, &str, &str)] = &[
    ("Automático (ONVIF)", "", ""),
    (
        "Novatek/Xiongmai (sdp)",
        "user={user}&password={pass}&channel=1&stream=0.sdp?real_stream",
        "user={user}&password={pass}&channel=1&stream=1.sdp?real_stream",
    ),
    ("Hikvision/OEM (h264)", "h264/ch1/main/av_stream", "h264/ch1/sub/av_stream"),
    ("Dahua OEM (1/h264major)", "1/h264major", "1/h264minor"),
    ("Dahua (realmonitor)", "cam/realmonitor?channel=1&subtype=0", "cam/realmonitor?channel=1&subtype=1"),
];

pub const CUSTOM_TEMPLATE: &str = "Personalizado (a mano)";

/// Índice de la plantilla que coincide con las rutas, o None = personalizada.
pub fn template_for(main: &str, sub: &str) -> Option<usize> {
    RTSP_TEMPLATES.iter().position(|(_, m, s)| *m == main.trim() && *s == sub.trim())
}

pub const BACKENDS: &[(PtzBackendKind, &str, &str)] = &[
    (PtzBackendKind::Auto, "Automático", "ONVIF para información y el canal más rápido que responda para mover"),
    (PtzBackendKind::Onvif, "ONVIF", "Sólo ONVIF SOAP"),
    (PtzBackendKind::Dvrip, "DVRIP (Xiongmai)", "Protocolo Sofia por TCP 34567 (cámaras Xiongmai/NETSurveillance)"),
    (PtzBackendKind::FormCgi, "/form/setPTZCfg", "CGI de las IPD/Jidtech (Dahua OEM)"),
    (PtzBackendKind::DahuaCgi, "Dahua ptz.cgi", "Dahua/Amcrest genuinas"),
];

pub fn backend_label(k: PtzBackendKind) -> &'static str {
    BACKENDS.iter().find(|b| b.0 == k).map(|b| b.1).unwrap_or("?")
}

/// Campos editables del formulario (texto tal cual lo escribe el operador).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ProfileForm {
    pub name: String,
    pub host: String,
    pub onvif_port: String,
    pub user: String,
    pub pass: String,
    pub rtsp_port: String,
    pub rtsp_main: String,
    pub rtsp_sub: String,
    pub snap_url: String,
    pub backend: PtzBackendKind,
    pub dvrip_port: String,
    pub http_port: String,
    pub rtsp_udp: bool,
    pub invert_pan: bool,
    pub invert_tilt: bool,
    /// El resto del perfil (enfoque, órdenes /form, flujo elegido) se conserva.
    pub base: CameraProfile,
}

fn parse_port(s: &str, what: &str, default: u16) -> Result<u16, String> {
    let t = s.trim();
    if t.is_empty() {
        return Ok(default);
    }
    match t.parse::<u16>() {
        Ok(p) if p > 0 => Ok(p),
        _ => Err(format!("{what}: «{t}» no es un puerto válido (1-65535)")),
    }
}

impl ProfileForm {
    pub fn from_profile(p: &CameraProfile) -> Self {
        ProfileForm {
            name: p.name.clone(),
            host: p.host.clone(),
            onvif_port: p.onvif_port.to_string(),
            user: p.user.clone(),
            pass: p.pass.clone(),
            rtsp_port: p.rtsp_port.to_string(),
            rtsp_main: p.rtsp_main.clone(),
            rtsp_sub: p.rtsp_sub.clone(),
            snap_url: p.snap_url.clone(),
            backend: p.backend,
            dvrip_port: p.dvrip_port.to_string(),
            http_port: p.http_port.to_string(),
            rtsp_udp: p.rtsp_udp,
            invert_pan: p.invert_pan,
            invert_tilt: p.invert_tilt,
            base: p.clone(),
        }
    }

    pub fn to_profile(&self) -> Result<CameraProfile, String> {
        let host = self.host.trim();
        if host.is_empty() {
            return Err("Falta la IP o el nombre de la cámara".into());
        }
        if host.contains(char::is_whitespace) || host.contains('/') {
            return Err(format!("«{host}» no parece una IP o un nombre de equipo"));
        }
        let mut p = self.base.clone();
        p.name = if self.name.trim().is_empty() { format!("PTZ {host}") } else { self.name.trim().to_string() };
        p.host = host.to_string();
        p.onvif_port = parse_port(&self.onvif_port, "Puerto ONVIF", 80)?;
        p.user = self.user.trim().to_string();
        p.pass = self.pass.clone();
        p.rtsp_port = parse_port(&self.rtsp_port, "Puerto RTSP", 554)?;
        p.rtsp_main = self.rtsp_main.trim().to_string();
        p.rtsp_sub = self.rtsp_sub.trim().to_string();
        p.snap_url = self.snap_url.trim().to_string();
        p.backend = self.backend;
        p.dvrip_port = parse_port(&self.dvrip_port, "Puerto DVRIP", 34567)?;
        p.http_port = parse_port(&self.http_port, "Puerto HTTP", 80)?;
        p.rtsp_udp = self.rtsp_udp;
        p.invert_pan = self.invert_pan;
        p.invert_tilt = self.invert_tilt;
        Ok(p)
    }

    pub fn apply_template(&mut self, idx: usize) {
        if let Some((_, m, s)) = RTSP_TEMPLATES.get(idx) {
            self.rtsp_main = m.to_string();
            self.rtsp_sub = s.to_string();
        }
    }
}

/// Guarda (o sustituye por nombre) una cámara en la lista y la marca como última.
pub fn upsert_camera(cfg: &mut AppConfig, p: CameraProfile) {
    match cfg.cameras.iter_mut().find(|c| c.name == p.name) {
        Some(c) => *c = p.clone(),
        None => cfg.cameras.push(p.clone()),
    }
    cfg.last = Some(p);
}

/// Lleva a la copia guardada de la cámara activa (mismo nombre y host) sólo
/// lo que se ajusta en marcha (enfoque, flujo, transporte); lo demás es del
/// formulario y no se pisa.
pub fn sync_active(cfg: &mut AppConfig, p: &CameraProfile) {
    if let Some(c) = cfg.cameras.iter_mut().find(|c| c.name == p.name && c.host == p.host) {
        c.focus = p.focus.clone();
        c.use_main_stream = p.use_main_stream;
        c.rtsp_udp = p.rtsp_udp;
    }
    cfg.last = Some(p.clone());
}

pub fn remove_camera(cfg: &mut AppConfig, name: &str) -> bool {
    let before = cfg.cameras.len();
    cfg.cameras.retain(|c| c.name != name);
    before != cfg.cameras.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn form_round_trip_keeps_focus_settings() {
        let mut p = CameraProfile { name: "Sala".into(), host: "10.0.0.5".into(), ..Default::default() };
        p.focus.latency_ms = 420;
        let f = ProfileForm::from_profile(&p);
        let back = f.to_profile().unwrap();
        assert_eq!(back, p);
    }

    #[test]
    fn form_validation() {
        let mut f = ProfileForm::from_profile(&CameraProfile::default());
        f.onvif_port = "99999".into();
        assert!(f.to_profile().unwrap_err().contains("ONVIF"));
        f.onvif_port = " 8899 ".into();
        f.host = "".into();
        assert!(f.to_profile().is_err());
        f.host = "192.168.1.9".into();
        f.name = "  ".into();
        let p = f.to_profile().unwrap();
        assert_eq!(p.onvif_port, 8899);
        assert_eq!(p.name, "PTZ 192.168.1.9");
    }

    #[test]
    fn templates() {
        let mut f = ProfileForm::default();
        f.apply_template(3);
        assert_eq!(f.rtsp_main, "1/h264major");
        assert_eq!(template_for(&f.rtsp_main, &f.rtsp_sub), Some(3));
        assert_eq!(template_for("", ""), Some(0));
        assert_eq!(template_for("x", ""), None);
    }

    #[test]
    fn camera_list_ops() {
        let mut cfg = AppConfig::default();
        let a = CameraProfile { name: "A".into(), host: "1.1.1.1".into(), ..Default::default() };
        upsert_camera(&mut cfg, a.clone());
        upsert_camera(&mut cfg, CameraProfile { onvif_port: 8899, ..a.clone() });
        assert_eq!(cfg.cameras.len(), 1);
        assert_eq!(cfg.cameras[0].onvif_port, 8899);
        let mut a2 = cfg.cameras[0].clone();
        a2.focus.settle_ms = 1234;
        a2.user = "otro".into();
        sync_active(&mut cfg, &a2);
        assert_eq!(cfg.cameras[0].focus.settle_ms, 1234);
        assert_eq!(cfg.cameras[0].user, "admin", "los datos del formulario no se pisan");
        assert!(remove_camera(&mut cfg, "A"));
        assert!(cfg.cameras.is_empty());
    }

    #[test]
    fn legacy_file_loads_into_form() {
        let dir = std::env::temp_dir().join(format!("camdalf-app-legacy-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("cameras.json");
        std::fs::write(
            &path,
            r#"{"last": {"name": "Novatek", "host": "192.168.254.20", "onvif_port": "8899", "user": "admin",
                "pass": "", "rtsp_port": "554",
                "rtsp_main": "user={user}&password={pass}&channel=1&stream=0.sdp?real_stream",
                "rtsp_sub": "user={user}&password={pass}&channel=1&stream=1.sdp?real_stream", "snap_url": ""},
               "cameras": [{"name": "Novatek", "host": "192.168.254.20", "onvif_port": "8899"}]}"#,
        )
        .unwrap();
        let cfg = AppConfig::load_from(&path);
        let f = ProfileForm::from_profile(&cfg.active());
        assert_eq!(f.onvif_port, "8899");
        assert_eq!(template_for(&f.rtsp_main, &f.rtsp_sub), Some(1));
        let _ = std::fs::remove_dir_all(dir);
    }
}
