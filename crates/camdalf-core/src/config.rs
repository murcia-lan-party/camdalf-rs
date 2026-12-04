use crate::focus::FocusMode;
use serde::{Deserialize, Deserializer, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum PtzBackendKind {
    /// Probar el canal más rápido disponible y caer a ONVIF.
    #[default]
    Auto,
    Onvif,
    /// Xiongmai/Sofia por TCP 34567.
    Dvrip,
    /// Jidtech/Secuplug: GET /form/setPTZCfg.
    FormCgi,
    /// Dahua genuina: /cgi-bin/ptz.cgi.
    DahuaCgi,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct FocusSettings {
    pub mode: FocusMode,
    /// Velocidad del foco manual 0..1.
    pub speed: f32,
    /// Espera tras parar el movimiento antes de reenfocar (modo AfterMove).
    pub settle_ms: u32,
    /// Calibración: retardo orden -> efecto visible en el vídeo. 0 = sin calibrar.
    pub latency_ms: u32,
    /// Calibración: tiempo de motor perdido al invertir el sentido. 0 = sin calibrar.
    pub backlash_ms: u32,
    /// Lado de la zona de interés, fracción del fotograma.
    pub roi_size: f32,
    /// Calibración: tiempo de motor de un extremo al otro del recorrido. 0 = sin calibrar.
    pub travel_ms: u32,
    /// Espera antes de reenfocar cuando lo que terminó fue un zoom (las lentes
    /// Xiongmai siguen recolocando el foco varios segundos).
    pub zoom_settle_ms: u32,
    /// Invertir cerca/lejos en los canales temporizados.
    pub invert: bool,
}

impl Default for FocusSettings {
    fn default() -> Self {
        FocusSettings {
            mode: FocusMode::Manual,
            speed: 0.5,
            settle_ms: 3000,
            latency_ms: 0,
            backlash_ms: 0,
            roi_size: 0.25,
            travel_ms: 0,
            zoom_settle_ms: 6000,
            invert: false,
        }
    }
}

/// El fichero antiguo (Python) guardaba los puertos como cadenas.
fn port_any<'de, D: Deserializer<'de>>(d: D) -> Result<u16, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum P {
        N(u16),
        S(String),
    }
    Ok(match P::deserialize(d)? {
        P::N(n) => n,
        P::S(s) => s.trim().parse().unwrap_or(0),
    })
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CameraProfile {
    pub name: String,
    pub host: String,
    #[serde(deserialize_with = "port_any")]
    pub onvif_port: u16,
    pub user: String,
    pub pass: String,
    #[serde(deserialize_with = "port_any")]
    pub rtsp_port: u16,
    /// Ruta RTSP manual (admite {user} y {pass}); vacío = pedirla por ONVIF.
    pub rtsp_main: String,
    pub rtsp_sub: String,
    pub snap_url: String,
    pub backend: PtzBackendKind,
    pub dvrip_port: u16,
    pub http_port: u16,
    /// true = RTSP sobre UDP; false = TCP intercalado.
    pub rtsp_udp: bool,
    /// true = ver el stream principal.
    pub use_main_stream: bool,
    pub invert_pan: bool,
    pub invert_tilt: bool,
    /// Mapa de órdenes para el backend FormCgi (nombre -> número). Vacío = valores por defecto.
    pub form_commands: BTreeMap<String, u32>,
    pub focus: FocusSettings,
}

impl Default for CameraProfile {
    fn default() -> Self {
        let env = |k: &str, d: &str| std::env::var(k).unwrap_or_else(|_| d.to_string());
        CameraProfile {
            name: "Cámara PTZ".into(),
            host: env("CAM_HOST", "192.168.254.15"),
            onvif_port: env("CAM_PORT", "8999").parse().unwrap_or(8999),
            user: env("CAM_USER", "admin"),
            pass: env("CAM_PASS", "admin"),
            rtsp_port: 554,
            rtsp_main: String::new(),
            rtsp_sub: String::new(),
            snap_url: String::new(),
            backend: PtzBackendKind::Auto,
            dvrip_port: 34567,
            http_port: 80,
            rtsp_udp: false,
            use_main_stream: false,
            invert_pan: false,
            invert_tilt: false,
            form_commands: BTreeMap::new(),
            focus: FocusSettings::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ObsSettings {
    pub enabled: bool,
    pub host: String,
    pub port: u16,
    pub password: String,
    /// Publicar el vídeo como cámara PipeWire para OBS.
    pub pipewire_camera: bool,
    /// Nombre de la fuente de OBS que representa esta cámara (para el tally).
    pub source_name: String,
    /// escena de OBS -> token de preset a recuperar cuando la escena entra en vista previa.
    pub scene_presets: BTreeMap<String, String>,
    /// No recuperar presets por cambio de escena mientras la cámara está en programa.
    pub block_recall_on_program: bool,
}

impl Default for ObsSettings {
    fn default() -> Self {
        ObsSettings {
            enabled: false,
            host: "127.0.0.1".into(),
            port: 4455,
            password: String::new(),
            pipewire_camera: true,
            source_name: "Camdalf".into(),
            scene_presets: BTreeMap::new(),
            block_recall_on_program: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct AppConfig {
    pub last: Option<CameraProfile>,
    pub cameras: Vec<CameraProfile>,
    pub obs: ObsSettings,
    /// Velocidad PTZ 0.05..1.
    pub speed: Option<f32>,
}

impl AppConfig {
    pub fn path() -> PathBuf {
        let base = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .unwrap_or_else(|| {
                PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".config")
            });
        base.join("camdalf").join("cameras.json")
    }

    pub fn load() -> AppConfig {
        Self::load_from(&Self::path())
    }

    pub fn load_from(path: &std::path::Path) -> AppConfig {
        let mut cfg: AppConfig = std::fs::read_to_string(path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        cfg.cameras.retain(|c| !c.host.is_empty());
        if cfg.cameras.is_empty() {
            let mut p = cfg.last.clone().unwrap_or_default();
            p.name = format!("PTZ {}", p.host);
            cfg.cameras.push(p);
        }
        cfg
    }

    pub fn active(&self) -> CameraProfile {
        self.last
            .clone()
            .filter(|c| !c.host.is_empty())
            .or_else(|| self.cameras.first().cloned())
            .unwrap_or_default()
    }

    /// Escritura atómica con permisos 600 (la contraseña va en claro).
    pub fn save(&self) -> anyhow::Result<()> {
        self.save_to(&Self::path())
    }

    pub fn save_to(&self, path: &std::path::Path) -> anyhow::Result<()> {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension("json.tmp");
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(serde_json::to_string_pretty(self)?.as_bytes())?;
        f.sync_all()?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_legacy_python_file() {
        let old = r#"{"last": {"name": "A", "host": "10.0.0.2", "onvif_port": "8899", "user": "admin",
            "pass": "x", "rtsp_port": "554", "rtsp_main": "", "rtsp_sub": "", "snap_url": ""},
            "cameras": [{"name": "A", "host": "10.0.0.2", "onvif_port": "8899"}]}"#;
        let cfg: AppConfig = serde_json::from_str(old).unwrap();
        assert_eq!(cfg.last.as_ref().unwrap().onvif_port, 8899);
        assert_eq!(cfg.cameras[0].rtsp_port, 554);
        assert_eq!(cfg.cameras[0].backend, PtzBackendKind::Auto);
    }

    #[test]
    fn round_trip() {
        let dir = std::env::temp_dir().join(format!("camdalf-test-{}", std::process::id()));
        let path = dir.join("cameras.json");
        let mut cfg = AppConfig::default();
        cfg.cameras.push(CameraProfile::default());
        cfg.save_to(&path).unwrap();
        assert_eq!(AppConfig::load_from(&path).cameras, cfg.cameras);
        let _ = std::fs::remove_dir_all(dir);
    }
}
