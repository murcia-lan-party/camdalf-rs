use camdalf_core::{FocusCaps, FocusMode, Roi};
use std::time::Duration;

/// Estado visible del motor de enfoque.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FocusState {
    #[default]
    Idle,
    /// El operador está moviendo el foco a mano.
    Manual,
    /// AF continuo de la cámara activo.
    CameraAf,
    /// Enfoque fijado tras una pasada correcta.
    Locked,
    /// Esperando a que el PTZ/zoom se asiente antes de reenfocar.
    WaitingSettle,
    /// Barrido grueso buscando la cresta de nitidez.
    SweepingCoarse,
    /// Aproximación fina / pasos cortos.
    Refining,
    Calibrating,
    Failed,
    /// El modo pedido no es posible con esta cámara.
    Unavailable,
}

impl FocusState {
    pub fn label(self) -> &'static str {
        match self {
            FocusState::Idle => "En espera",
            FocusState::Manual => "Manual",
            FocusState::CameraAf => "AF de la cámara",
            FocusState::Locked => "Bloqueado",
            FocusState::WaitingSettle => "Esperando estabilidad",
            FocusState::SweepingCoarse => "Barrido",
            FocusState::Refining => "Ajuste fino",
            FocusState::Calibrating => "Calibrando",
            FocusState::Failed => "Fallo",
            FocusState::Unavailable => "No disponible",
        }
    }

    /// true mientras una pasada automática mueve (o puede mover) el motor.
    pub fn is_busy(self) -> bool {
        matches!(
            self,
            FocusState::SweepingCoarse | FocusState::Refining | FocusState::Calibrating
        )
    }
}

/// Estrategia de búsqueda usada por la pasada en curso o la última.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchStrategy {
    /// AF propio de la cámara (un toque nativo o AUTO→estable→MANUAL).
    Camera,
    /// Búsqueda local temporizada desde la posición actual (la habitual).
    Local,
    /// Barrido temporizado de extremo a extremo (respaldo o pedido por el operador).
    FullSweep,
    /// Búsqueda local con posición absoluta.
    LocalPosition,
    /// Rejilla completa con posición absoluta.
    FullPosition,
}

impl SearchStrategy {
    pub fn label(self) -> &'static str {
        match self {
            SearchStrategy::Camera => "AF de la cámara",
            SearchStrategy::Local => "Búsqueda local",
            SearchStrategy::FullSweep => "Barrido completo",
            SearchStrategy::LocalPosition => "Búsqueda local por posición",
            SearchStrategy::FullPosition => "Rejilla completa por posición",
        }
    }
}

/// Resultado de la calibración automática, para guardarlo en `FocusSettings`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Calibration {
    pub latency_ms: u32,
    /// Siempre >= 1: en `FocusSettings` el 0 significa "sin calibrar".
    pub backlash_ms: u32,
    /// Recorrido de extremo a extremo; 0 = no se pudo medir (solo se mide con lectura de posición).
    pub travel_ms: u32,
}

/// Instantánea barata del estado para la UI.
#[derive(Debug, Clone, PartialEq)]
pub struct FocusStatus {
    pub mode: FocusMode,
    pub state: FocusState,
    /// Mensaje para el operador, en castellano.
    pub message: String,
    /// 0..1 de la pasada en curso.
    pub progress: f32,
    /// Medidor de nitidez 0..100 de la zona activa.
    pub sharpness: f32,
    /// Máximo del medidor en la sesión (se reinicia al cambiar la zona).
    pub sharpness_peak: f32,
    /// Valor bruto del enfoque (Tenengrad normalizado, mediana de 3).
    pub fv: f32,
    /// Mejor valor visto en la pasada actual/última.
    pub best_fv: f32,
    /// Luminancia media de la zona (0..255).
    pub luma: f32,
    pub last_run: Option<Duration>,
    /// Valores en uso (calibrados o por defecto).
    pub latency_ms: u32,
    pub backlash_ms: u32,
    pub calibrated: bool,
    /// Zona sobre la que se mide ahora mismo.
    pub roi: Roi,
    pub caps: FocusCaps,
    /// Estrategia de la pasada en curso o de la última.
    pub strategy: Option<SearchStrategy>,
}

impl Default for FocusStatus {
    fn default() -> Self {
        FocusStatus {
            mode: FocusMode::Manual,
            state: FocusState::Idle,
            message: String::new(),
            progress: 0.0,
            sharpness: 0.0,
            sharpness_peak: 0.0,
            fv: 0.0,
            best_fv: 0.0,
            luma: 0.0,
            last_run: None,
            latency_ms: 0,
            backlash_ms: 0,
            calibrated: false,
            roi: Roi::CENTER,
            caps: FocusCaps::default(),
            strategy: None,
        }
    }
}

/// Si un modo es posible con estas capacidades; `Err` lleva el motivo para la UI.
pub fn mode_availability(caps: FocusCaps, mode: FocusMode) -> Result<(), &'static str> {
    let movable = caps.continuous || caps.absolute;
    match mode {
        FocusMode::CameraAuto if !caps.camera_af => {
            Err("La cámara no anuncia autoenfoque propio (AF continuo)")
        }
        FocusMode::Manual if !movable => Err("La cámara no permite mover el foco"),
        FocusMode::OnePush | FocusMode::AfterMove
            if !(movable || caps.camera_af || caps.native_one_push) =>
        {
            Err("La cámara no permite mover el foco ni tiene AF propio")
        }
        FocusMode::SoftwareRoi if !movable => {
            Err("El AF por zona necesita mover el foco y la cámara no lo permite")
        }
        _ => Ok(()),
    }
}
