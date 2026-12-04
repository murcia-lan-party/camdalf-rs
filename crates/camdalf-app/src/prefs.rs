//! Preferencias de la interfaz que no son de la cámara (superposiciones,
//! lupa, prueba de retardo...). Se guardan en ui.json junto a cameras.json.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum PresentPref {
    /// Mailbox si la superficie lo admite; si no, Fifo.
    #[default]
    Auto,
    Fifo,
    Mailbox,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct UiPrefs {
    pub overlay_dot: bool,
    pub overlay_cross: bool,
    pub overlay_thirds: bool,
    pub overlay_stats: bool,
    pub overlay_tally: bool,
    pub overlay_roi: bool,
    pub peaking: bool,
    pub peaking_sensitivity: f32,
    /// 0 = sin lupa, 2 o 4 = aumento.
    pub magnifier: u8,
    pub lag_runs: u32,
    pub lag_pulse_speed: f32,
    pub present: PresentPref,
    /// Radio del joystick virtual del ratón como fracción del lado menor del vídeo.
    pub joystick_radius: f32,
}

impl Default for UiPrefs {
    fn default() -> Self {
        UiPrefs {
            overlay_dot: true,
            overlay_cross: false,
            overlay_thirds: false,
            overlay_stats: false,
            overlay_tally: true,
            overlay_roi: true,
            peaking: false,
            peaking_sensitivity: 0.5,
            magnifier: 0,
            lag_runs: 5,
            lag_pulse_speed: 0.6,
            present: PresentPref::Auto,
            joystick_radius: 0.22,
        }
    }
}

impl UiPrefs {
    pub fn path_for(config_file: &Path) -> PathBuf {
        config_file.with_file_name("ui.json")
    }

    pub fn load_from(path: &Path) -> UiPrefs {
        std::fs::read_to_string(path).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
    }

    pub fn save_to(&self, path: &Path) -> anyhow::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_string_pretty(self)?)?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_fields_take_defaults() {
        let p: UiPrefs = serde_json::from_str(r#"{"overlay_cross": true}"#).unwrap();
        assert!(p.overlay_cross);
        assert_eq!(p.present, PresentPref::Auto);
    }
}
