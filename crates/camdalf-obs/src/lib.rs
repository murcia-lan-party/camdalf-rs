//! Enlace de control con OBS Studio por obs-websocket v5: estado de conexión, escenas,
//! modo estudio, tally de nuestra fuente y escena -> preset.
//!
//! El vídeo hacia OBS (nodo de cámara PipeWire) no es cosa de este crate.
//! Todos los métodos de `ObsHandle` son no bloqueantes y se pueden llamar desde el hilo de la UI.

mod client;
pub mod proto;

use camdalf_core::ObsSettings;
use parking_lot::Mutex;
use std::collections::VecDeque;
use std::sync::Arc;
use tokio::sync::{watch, Notify};

/// Nombre del nodo PipeWire que publica el crate de vídeo (se busca sin distinguir mayúsculas).
pub const DEFAULT_PIPEWIRE_NODE: &str = "Camdalf";

/// Máximo de eventos sin leer; si la UI no los recoge se descartan los más antiguos.
const MAX_EVENTS: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ObsStatus {
    /// `ObsSettings.enabled == false`.
    #[default]
    Disabled,
    Connecting {
        attempt: u32,
    },
    Connected {
        obs_version: String,
        websocket_version: String,
    },
    Disconnected {
        reason: String,
    },
    AuthFailed {
        reason: String,
    },
}

impl ObsStatus {
    pub fn is_connected(&self) -> bool {
        matches!(self, ObsStatus::Connected { .. })
    }

    /// Texto para mostrar al operador.
    pub fn describe(&self) -> String {
        match self {
            ObsStatus::Disabled => "OBS: desactivado".into(),
            ObsStatus::Connecting { attempt } if *attempt <= 1 => "OBS: conectando…".into(),
            ObsStatus::Connecting { attempt } => format!("OBS: conectando (intento {attempt})…"),
            ObsStatus::Connected {
                obs_version,
                websocket_version,
            } => {
                format!("OBS {obs_version} conectado (obs-websocket {websocket_version})")
            }
            ObsStatus::Disconnected { reason } => format!("OBS desconectado: {reason}"),
            ObsStatus::AuthFailed { reason } => format!("OBS: autenticación fallida: {reason}"),
        }
    }
}

/// Tally de `ObsSettings.source_name`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Tally {
    /// None = aún no se sabe (desconectado o sin sincronizar); Some(false) = la fuente no existe en OBS.
    pub source_found: Option<bool>,
    /// En programa (`videoActive`): rojo.
    pub program: bool,
    /// Visible en algún sitio de la interfaz (`videoShowing`): vista previa, proyector,
    /// multivista o la ventana de propiedades. Sin modo estudio también es cierto en programa.
    pub showing: bool,
}

impl Tally {
    /// Verde: visible pero no en programa.
    pub fn preview(&self) -> bool {
        self.showing && !self.program
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct ObsSnapshot {
    pub status: ObsStatus,
    /// true cuando la sincronización inicial tras conectar ha terminado.
    pub synced: bool,
    /// Escenas en el orden de la lista de OBS (arriba primero).
    pub scenes: Vec<String>,
    pub program_scene: Option<String>,
    /// Solo con modo estudio.
    pub preview_scene: Option<String>,
    pub studio_mode: bool,
    pub tally: Tally,
    /// Aumenta con cada cambio; sirve para saber si hay que repintar.
    pub generation: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ObsEvent {
    /// Una escena de `ObsSettings.scene_presets` ha entrado en vista previa (o en programa sin
    /// modo estudio). `camera_on_program` es el tally en ese instante, para que la app decida si
    /// mover la cámara estando en el aire.
    RecallPreset {
        scene: String,
        preset: String,
        camera_on_program: bool,
    },
    Info(String),
    Error(String),
}

#[derive(Default)]
pub(crate) struct Seqs {
    scenes: u64,
    program: u64,
    preview: u64,
    studio: u64,
    tally: u64,
}

pub(crate) struct State {
    snap: ObsSnapshot,
    published: Arc<ObsSnapshot>,
    studio_known: bool,
    /// Fuente actual para el tally; las respuestas de una fuente anterior se descartan.
    source_name: String,
    /// Número de mensaje entrante a partir del cual cada campo es válido: una respuesta más vieja
    /// que el último evento que tocó ese campo no lo sobrescribe.
    seq: Seqs,
}

/// Órdenes pendientes: el último gana; nada se acumula mientras OBS está desconectado.
#[derive(Default)]
pub(crate) struct Actions {
    preview: Option<String>,
    program: Option<String>,
    transition: bool,
    create_source: Option<String>,
}

pub(crate) struct Shared {
    state: Mutex<State>,
    events: Mutex<VecDeque<ObsEvent>>,
    actions: Mutex<Actions>,
    wake_actions: Notify,
    wake_create: Notify,
    notify: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl Shared {
    pub(crate) fn update<R>(&self, f: impl FnOnce(&mut State) -> R) -> R {
        let r = {
            let mut st = self.state.lock();
            let r = f(&mut st);
            st.snap.generation += 1;
            st.published = Arc::new(st.snap.clone());
            r
        };
        self.poke();
        r
    }

    /// Vuelve al estado "sin datos de OBS" con el estado de conexión dado.
    pub(crate) fn reset(&self, status: ObsStatus) {
        *self.actions.lock() = Actions::default();
        self.update(|st| {
            st.snap = ObsSnapshot {
                status,
                generation: st.snap.generation,
                ..Default::default()
            };
            st.studio_known = false;
            st.seq = Seqs::default();
        });
    }

    pub(crate) fn push_event(&self, ev: ObsEvent) {
        {
            let mut q = self.events.lock();
            if q.len() >= MAX_EVENTS {
                q.pop_front();
            }
            q.push_back(ev);
        }
        self.poke();
    }

    fn poke(&self) {
        if let Some(n) = &self.notify {
            n();
        }
    }

    fn connected(&self) -> bool {
        self.state.lock().snap.status.is_connected()
    }
}

/// Asa del enlace con OBS. Clonable; al soltar la última copia se cierra la conexión.
#[derive(Clone)]
pub struct ObsHandle {
    shared: Arc<Shared>,
    settings_tx: Arc<watch::Sender<ObsSettings>>,
}

impl ObsHandle {
    /// Lanza la tarea de conexión (con reconexión automática) en el runtime dado.
    /// `notify` se llama tras cada cambio de estado o evento nuevo (p. ej. `ctx.request_repaint()`);
    /// debe ser barato y no bloquear.
    pub fn start(
        rt: &tokio::runtime::Handle,
        settings: ObsSettings,
        notify: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> ObsHandle {
        let snap = ObsSnapshot::default();
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                published: Arc::new(snap.clone()),
                snap,
                studio_known: false,
                source_name: settings.source_name.clone(),
                seq: Seqs::default(),
            }),
            events: Mutex::new(VecDeque::new()),
            actions: Mutex::new(Actions::default()),
            wake_actions: Notify::new(),
            wake_create: Notify::new(),
            notify,
        });
        let (tx, rx) = watch::channel(settings);
        rt.spawn(client::run(shared.clone(), rx));
        ObsHandle {
            shared,
            settings_tx: Arc::new(tx),
        }
    }

    /// Cambiar host/puerto/contraseña/activado reconecta; cambiar la fuente o los presets no.
    pub fn update_settings(&self, settings: ObsSettings) {
        self.settings_tx.send_if_modified(|cur| {
            if *cur == settings {
                false
            } else {
                *cur = settings;
                true
            }
        });
    }

    pub fn settings(&self) -> ObsSettings {
        self.settings_tx.borrow().clone()
    }

    /// Reintenta ya, sin esperar al siguiente intervalo de reconexión.
    pub fn reconnect_now(&self) {
        self.settings_tx.send_modify(|_| {});
    }

    /// Copia del último estado (solo clona un `Arc`).
    pub fn snapshot(&self) -> Arc<ObsSnapshot> {
        self.shared.state.lock().published.clone()
    }

    /// Vacía la cola de eventos (como mucho 64).
    pub fn poll_events(&self) -> Vec<ObsEvent> {
        self.shared.events.lock().drain(..).collect()
    }

    pub fn set_preview_scene(&self, scene: &str) {
        self.queue(|a| a.preview = Some(scene.to_string()), false);
    }

    pub fn set_program_scene(&self, scene: &str) {
        self.queue(|a| a.program = Some(scene.to_string()), false);
    }

    /// Transición de modo estudio (vista previa -> programa) con la transición actual de OBS.
    pub fn transition(&self) {
        self.queue(|a| a.transition = true, false);
    }

    /// "Crear la fuente en OBS": crea (si no existe) una entrada `pipewire-camera-source` llamada
    /// `source_name` en la escena actual y selecciona el nodo PipeWire cuyo nombre contenga
    /// `pipewire_node`. El resultado llega como `ObsEvent::Info` o `ObsEvent::Error`.
    pub fn create_source(&self, pipewire_node: &str) {
        self.queue(|a| a.create_source = Some(pipewire_node.to_string()), true);
    }

    fn queue(&self, f: impl FnOnce(&mut Actions), create: bool) {
        if !self.shared.connected() {
            self.shared
                .push_event(ObsEvent::Error("OBS no está conectado".into()));
            return;
        }
        f(&mut self.shared.actions.lock());
        if create {
            self.shared.wake_create.notify_one();
        } else {
            self.shared.wake_actions.notify_one();
        }
    }
}
