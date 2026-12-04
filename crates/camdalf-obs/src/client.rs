//! Tarea de conexión: saludo, sincronización, eventos, peticiones y reconexión.

use crate::proto::{self, close, op, status};
use crate::{ObsEvent, ObsStatus, Shared, State, Tally};
use camdalf_core::ObsSettings;
use futures_util::{SinkExt, StreamExt};
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinSet;
use tokio::time::{timeout, Instant};
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;

const BACKOFF_MIN: Duration = Duration::from_millis(250);
// OBS suele estar en la misma máquina: reintentar a menudo cuesta poco y conecta antes al abrirlo.
const BACKOFF_MAX: Duration = Duration::from_secs(3);
// Con la misma contraseña volvería a fallar; se reintenta antes si cambian los ajustes.
const AUTH_RETRY: Duration = Duration::from_secs(30);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
const PING_EVERY: Duration = Duration::from_secs(5);
const DEAD_AFTER: Duration = Duration::from_secs(15);
// El portal de cámara de OBS enumera los nodos de forma asíncrona tras crear la fuente.
const DEVICE_LIST_ATTEMPTS: u32 = 12;
const DEVICE_LIST_INTERVAL: Duration = Duration::from_millis(500);

enum End {
    Shutdown,
    SettingsChanged,
    Lost { reason: String, identified: bool },
    AuthFailed(String),
}

fn lost(reason: impl Into<String>, identified: bool) -> End {
    End::Lost {
        reason: reason.into(),
        identified,
    }
}

fn connection_params_differ(a: &ObsSettings, b: &ObsSettings) -> bool {
    a.enabled != b.enabled || a.host != b.host || a.port != b.port || a.password != b.password
}

pub(crate) async fn run(shared: Arc<Shared>, mut rx: watch::Receiver<ObsSettings>) {
    let mut backoff = BACKOFF_MIN;
    let mut attempt = 0u32;
    loop {
        let settings = rx.borrow_and_update().clone();
        if !settings.enabled {
            shared.reset(ObsStatus::Disabled);
            if rx.changed().await.is_err() {
                return;
            }
            continue;
        }
        attempt += 1;
        shared.reset(ObsStatus::Connecting { attempt });
        let end = session(&shared, &settings, &mut rx).await;
        let wait = match end {
            End::Shutdown => return,
            End::SettingsChanged => {
                backoff = BACKOFF_MIN;
                attempt = 0;
                continue;
            }
            End::AuthFailed(reason) => {
                tracing::warn!("OBS: autenticación fallida: {reason}");
                shared.reset(ObsStatus::AuthFailed { reason });
                AUTH_RETRY
            }
            End::Lost { reason, identified } => {
                if identified {
                    tracing::info!("OBS: conexión perdida: {reason}");
                    backoff = BACKOFF_MIN;
                    attempt = 0;
                } else {
                    tracing::debug!("OBS: {reason}");
                }
                shared.reset(ObsStatus::Disconnected { reason });
                let w = backoff;
                backoff = (backoff * 2).min(BACKOFF_MAX);
                w
            }
        };
        tokio::select! {
            _ = tokio::time::sleep(wait) => {}
            r = rx.changed() => {
                if r.is_err() {
                    return;
                }
                backoff = BACKOFF_MIN;
                attempt = 0;
            }
        }
    }
}

async fn session(
    shared: &Arc<Shared>,
    s: &ObsSettings,
    rx: &mut watch::Receiver<ObsSettings>,
) -> End {
    let addr = format!("{}:{}", s.host.trim(), s.port);
    let url = format!("ws://{addr}");
    // disable_nagle: las órdenes de corte son mensajes pequeños; que salgan ya.
    let connect = tokio_tungstenite::connect_async_with_config(url.as_str(), None, true);
    let mut ws: Ws = tokio::select! {
        r = timeout(CONNECT_TIMEOUT, connect) => match r {
            Ok(Ok((ws, _))) => ws,
            Ok(Err(e)) => return lost(format!(
                "no se pudo conectar a {addr} ({e}). ¿Está OBS abierto y el servidor WebSocket activado \
                 (Herramientas → Ajustes del servidor WebSocket)?"), false),
            Err(_) => return lost(format!("tiempo de conexión agotado con {addr}"), false),
        },
        r = rx.changed() => return if r.is_err() { End::Shutdown } else { End::SettingsChanged },
    };

    let (obs_version, websocket_version) = tokio::select! {
        r = timeout(HANDSHAKE_TIMEOUT, handshake(&mut ws, &s.password)) => match r {
            Ok(Ok(v)) => v,
            Ok(Err(end)) => return end,
            Err(_) => return lost("OBS no completó el saludo a tiempo", false),
        },
        r = rx.changed() => return if r.is_err() { End::Shutdown } else { End::SettingsChanged },
    };
    tracing::info!("OBS {obs_version} conectado (obs-websocket {websocket_version}) en {addr}");
    let mut source = s.source_name.clone();
    shared.update(|st| {
        st.snap.status = ObsStatus::Connected {
            obs_version,
            websocket_version,
        };
        st.source_name = source.clone();
    });

    let (mut sink, mut stream) = ws.split();
    let (out_tx, mut out_rx) = mpsc::channel::<Message>(64);
    let conn = Arc::new(Conn {
        out: out_tx,
        pending: Mutex::new(HashMap::new()),
        next_id: AtomicU64::new(1),
        rx_seq: AtomicU64::new(0),
    });
    // Al salir de la sesión se suelta el JoinSet y se abortan todas sus tareas.
    let mut tasks = JoinSet::new();
    tasks.spawn(async move {
        while let Some(m) = out_rx.recv().await {
            if let Err(e) = sink.send(m).await {
                tracing::debug!("OBS: error al escribir: {e}");
                break;
            }
        }
    });
    tasks.spawn(initial_sync(shared.clone(), conn.clone(), source.clone()));
    tasks.spawn(action_loop(shared.clone(), conn.clone()));
    tasks.spawn(create_loop(shared.clone(), conn.clone()));

    let mut seq: u64 = 0;
    let mut last_rx = Instant::now();
    let mut ping = tokio::time::interval_at(Instant::now() + PING_EVERY, PING_EVERY);
    ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            m = stream.next() => {
                let m = match m {
                    Some(Ok(m)) => m,
                    Some(Err(e)) => return lost(format!("conexión con OBS perdida ({e})"), true),
                    None => return lost("OBS cerró la conexión", true),
                };
                last_rx = Instant::now();
                match m {
                    Message::Text(t) => {
                        seq += 1;
                        conn.rx_seq.store(seq, Ordering::Release);
                        let v: Value = match serde_json::from_str(t.as_str()) {
                            Ok(v) => v,
                            Err(e) => {
                                tracing::warn!("OBS: mensaje no válido: {e}");
                                continue;
                            }
                        };
                        match v["op"].as_u64() {
                            Some(op::EVENT) => handle_event(shared, &conn, &mut tasks, &v["d"], seq, &source, rx),
                            Some(op::REQUEST_RESPONSE) => conn.resolve(&v["d"]),
                            _ => {}
                        }
                    }
                    Message::Close(f) => return lost(close_reason(f.as_ref()), true),
                    _ => {}
                }
            }
            r = rx.changed() => {
                if r.is_err() {
                    return End::Shutdown;
                }
                let new = rx.borrow_and_update().clone();
                if connection_params_differ(&new, s) {
                    return End::SettingsChanged;
                }
                if new.source_name != source {
                    source = new.source_name;
                    shared.update(|st| {
                        st.source_name = source.clone();
                        st.snap.tally = Tally::default();
                        st.seq.tally = seq;
                    });
                    tasks.spawn(refresh_tally(shared.clone(), conn.clone(), source.clone()));
                }
            }
            _ = ping.tick() => {
                if last_rx.elapsed() > DEAD_AFTER {
                    return lost("OBS no responde", true);
                }
                let _ = conn.out.try_send(Message::Ping(Default::default()));
            }
            // Las tareas de la sesión no deberían terminar con pánico; si lo hacen, se registra.
            Some(Err(e)) = tasks.join_next(), if !tasks.is_empty() => {
                if e.is_panic() {
                    tracing::error!("OBS: tarea interna con pánico: {e}");
                }
            }
        }
    }
}

fn close_reason(f: Option<&CloseFrame>) -> String {
    match f {
        Some(f) if !f.reason.is_empty() => format!(
            "OBS cerró la conexión ({}: {})",
            u16::from(f.code),
            f.reason
        ),
        Some(f) => format!("OBS cerró la conexión (código {})", u16::from(f.code)),
        None => "OBS cerró la conexión".into(),
    }
}

/// Lee el siguiente mensaje JSON del saludo; un cierre se traduce a `End`.
async fn next_json(ws: &mut Ws) -> Result<Value, End> {
    loop {
        match ws.next().await {
            Some(Ok(Message::Text(t))) => match serde_json::from_str(t.as_str()) {
                Ok(v) => return Ok(v),
                Err(e) => tracing::warn!("OBS: mensaje no válido en el saludo: {e}"),
            },
            Some(Ok(Message::Close(f))) => {
                let code = f.as_ref().map(|f| u16::from(f.code));
                return Err(match code {
                    Some(close::AUTHENTICATION_FAILED) => {
                        End::AuthFailed("contraseña incorrecta".into())
                    }
                    Some(close::UNSUPPORTED_RPC_VERSION) => lost(
                        "esta versión de obs-websocket no admite el protocolo RPC 1",
                        false,
                    ),
                    _ => lost(close_reason(f.as_ref()), false),
                });
            }
            Some(Ok(_)) => {}
            Some(Err(e)) => {
                return Err(lost(
                    format!("conexión cortada durante el saludo ({e})"),
                    false,
                ))
            }
            None => return Err(lost("conexión cerrada durante el saludo", false)),
        }
    }
}

async fn handshake(ws: &mut Ws, password: &str) -> Result<(String, String), End> {
    let hello = loop {
        let v = next_json(ws).await?;
        if v["op"].as_u64() == Some(op::HELLO) {
            break v["d"].clone();
        }
    };
    let text = |k: &str| hello[k].as_str().unwrap_or("?").to_string();
    let versions = (text("obsStudioVersion"), text("obsWebSocketVersion"));
    let mut d = json!({ "rpcVersion": proto::RPC_VERSION, "eventSubscriptions": proto::EVENT_SUBSCRIPTIONS });
    if let Some(auth) = hello.get("authentication").filter(|a| a.is_object()) {
        if password.is_empty() {
            return Err(End::AuthFailed(
                "OBS pide contraseña y no hay ninguna configurada".into(),
            ));
        }
        let challenge = auth["challenge"].as_str().unwrap_or_default();
        let salt = auth["salt"].as_str().unwrap_or_default();
        d["authentication"] = json!(proto::auth_string(password, salt, challenge));
    }
    let identify = json!({ "op": op::IDENTIFY, "d": d }).to_string();
    if let Err(e) = ws.send(Message::Text(identify.into())).await {
        return Err(lost(
            format!("no se pudo enviar la identificación ({e})"),
            false,
        ));
    }
    loop {
        let v = next_json(ws).await?;
        if v["op"].as_u64() == Some(op::IDENTIFIED) {
            return Ok(versions);
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum ReqError {
    #[error("OBS rechazó la petición ({}{})", proto::describe_status(*code), comment.as_deref().map(|c| format!(": {c}")).unwrap_or_default())]
    Status { code: i64, comment: Option<String> },
    #[error("OBS se desconectó antes de responder")]
    Disconnected,
    #[error("OBS no respondió a tiempo")]
    Timeout,
}

impl ReqError {
    fn code(&self) -> Option<i64> {
        match self {
            ReqError::Status { code, .. } => Some(*code),
            _ => None,
        }
    }
}

type Reply = Result<Value, ReqError>;

pub(crate) struct Conn {
    out: mpsc::Sender<Message>,
    pending: Mutex<HashMap<String, oneshot::Sender<Reply>>>,
    next_id: AtomicU64,
    rx_seq: AtomicU64,
}

impl Conn {
    /// Devuelve también el número del último mensaje recibido al enviar la petición: si después
    /// llegó un evento que toca el mismo campo, el evento manda (ver `State::seq`).
    async fn request_seq(&self, request_type: &str, data: Value) -> (u64, Result<Value, ReqError>) {
        let sent_at = self.rx_seq.load(Ordering::Acquire);
        (sent_at, self.request(request_type, data).await)
    }

    async fn request(&self, request_type: &str, data: Value) -> Result<Value, ReqError> {
        let id = format!("camdalf-{}", self.next_id.fetch_add(1, Ordering::Relaxed));
        let (tx, rx) = oneshot::channel();
        self.pending.lock().insert(id.clone(), tx);
        let msg = json!({
            "op": op::REQUEST,
            "d": { "requestType": request_type, "requestId": id, "requestData": data },
        });
        if self
            .out
            .send(Message::Text(msg.to_string().into()))
            .await
            .is_err()
        {
            self.pending.lock().remove(&id);
            return Err(ReqError::Disconnected);
        }
        match timeout(REQUEST_TIMEOUT, rx).await {
            Ok(Ok(r)) => r,
            Ok(Err(_)) => Err(ReqError::Disconnected),
            Err(_) => {
                self.pending.lock().remove(&id);
                Err(ReqError::Timeout)
            }
        }
    }

    fn resolve(&self, d: &Value) {
        let Some(id) = d["requestId"].as_str() else {
            return;
        };
        let Some(tx) = self.pending.lock().remove(id) else {
            tracing::debug!("OBS: respuesta sin petición pendiente ({id})");
            return;
        };
        let st = &d["requestStatus"];
        let r = if st["result"].as_bool() == Some(true) {
            Ok(d.get("responseData").cloned().unwrap_or(Value::Null))
        } else {
            Err(ReqError::Status {
                code: st["code"].as_i64().unwrap_or(0),
                comment: st["comment"].as_str().map(str::to_string),
            })
        };
        let _ = tx.send(r);
    }
}

fn str_field(v: &Value, k: &str) -> Option<String> {
    v[k].as_str().map(str::to_string)
}

/// OBS da `sceneIndex` 0 a la escena de abajo de su lista; se ordena para mostrarla igual que OBS.
fn parse_scenes(v: &Value) -> Vec<String> {
    let Some(arr) = v.as_array() else {
        return Vec::new();
    };
    let mut scenes: Vec<(i64, String)> = arr
        .iter()
        .enumerate()
        .filter_map(|(i, s)| {
            Some((
                s["sceneIndex"].as_i64().unwrap_or(i as i64),
                str_field(s, "sceneName")?,
            ))
        })
        .collect();
    scenes.sort_by_key(|s| std::cmp::Reverse(s.0));
    scenes.into_iter().map(|(_, n)| n).collect()
}

fn maybe_preset(
    shared: &Shared,
    rx: &watch::Receiver<ObsSettings>,
    scene: &str,
    camera_on_program: bool,
) {
    let preset = rx.borrow().scene_presets.get(scene).cloned();
    if let Some(preset) = preset {
        tracing::info!("OBS: escena «{scene}» -> preset {preset}");
        shared.push_event(ObsEvent::RecallPreset {
            scene: scene.to_string(),
            preset,
            camera_on_program,
        });
    }
}

fn handle_event(
    shared: &Arc<Shared>,
    conn: &Arc<Conn>,
    tasks: &mut JoinSet<()>,
    d: &Value,
    seq: u64,
    source: &str,
    rx: &watch::Receiver<ObsSettings>,
) {
    let data = &d["eventData"];
    let input_is_ours = |k: &str| data[k].as_str() == Some(source);
    match d["eventType"].as_str().unwrap_or_default() {
        "CurrentProgramSceneChanged" => {
            let Some(name) = str_field(data, "sceneName") else {
                return;
            };
            let (emit, on_air) = shared.update(|st| {
                st.snap.program_scene = Some(name.clone());
                st.seq.program = seq;
                (
                    st.studio_known && !st.snap.studio_mode,
                    st.snap.tally.program,
                )
            });
            if emit {
                maybe_preset(shared, rx, &name, on_air);
            }
        }
        "CurrentPreviewSceneChanged" => {
            let Some(name) = str_field(data, "sceneName") else {
                return;
            };
            let (emit, on_air) = shared.update(|st| {
                st.snap.preview_scene = Some(name.clone());
                st.seq.preview = seq;
                (
                    st.studio_known && st.snap.studio_mode,
                    st.snap.tally.program,
                )
            });
            if emit {
                maybe_preset(shared, rx, &name, on_air);
            }
        }
        "StudioModeStateChanged" => {
            let enabled = data["studioModeEnabled"].as_bool().unwrap_or(false);
            shared.update(|st| {
                st.snap.studio_mode = enabled;
                st.studio_known = true;
                st.seq.studio = seq;
                if !enabled {
                    st.snap.preview_scene = None;
                    st.seq.preview = seq;
                }
            });
            if enabled {
                tasks.spawn(refresh_scenes(shared.clone(), conn.clone()));
            }
        }
        "SceneListChanged" => {
            let scenes = parse_scenes(&data["scenes"]);
            shared.update(|st| {
                st.snap.scenes = scenes;
                st.seq.scenes = seq;
            });
        }
        "SceneCreated" | "SceneRemoved" | "SceneNameChanged" => {
            tasks.spawn(refresh_scenes(shared.clone(), conn.clone()));
        }
        "InputActiveStateChanged" if input_is_ours("inputName") => {
            let active = data["videoActive"].as_bool().unwrap_or(false);
            shared.update(|st| set_tally(st, seq, |t| t.program = active));
        }
        "InputShowStateChanged" if input_is_ours("inputName") => {
            let showing = data["videoShowing"].as_bool().unwrap_or(false);
            shared.update(|st| set_tally(st, seq, |t| t.showing = showing));
        }
        "InputRemoved" if input_is_ours("inputName") => {
            shared.update(|st| {
                st.snap.tally = Tally {
                    source_found: Some(false),
                    program: false,
                    showing: false,
                };
                st.seq.tally = seq;
            });
        }
        "InputCreated" if input_is_ours("inputName") => {
            tasks.spawn(refresh_tally(
                shared.clone(),
                conn.clone(),
                source.to_string(),
            ));
        }
        "InputNameChanged" if input_is_ours("inputName") || input_is_ours("oldInputName") => {
            tasks.spawn(refresh_tally(
                shared.clone(),
                conn.clone(),
                source.to_string(),
            ));
        }
        "ExitStarted" => tracing::info!("OBS se está cerrando"),
        _ => {}
    }
}

fn set_tally(st: &mut State, seq: u64, f: impl FnOnce(&mut Tally)) {
    st.snap.tally.source_found = Some(true);
    f(&mut st.snap.tally);
    st.seq.tally = seq;
}

async fn refresh_scenes(shared: Arc<Shared>, conn: Arc<Conn>) {
    match conn.request_seq("GetSceneList", json!({})).await {
        (sent, Ok(v)) => {
            shared.update(|st| {
                if sent >= st.seq.scenes {
                    st.snap.scenes = parse_scenes(&v["scenes"]);
                }
                if sent >= st.seq.program {
                    st.snap.program_scene = str_field(&v, "currentProgramSceneName");
                }
                if sent >= st.seq.preview {
                    st.snap.preview_scene = str_field(&v, "currentPreviewSceneName");
                }
            });
        }
        (_, Err(e)) => tracing::warn!("OBS: GetSceneList: {e}"),
    }
}

async fn refresh_studio(shared: Arc<Shared>, conn: Arc<Conn>) {
    match conn.request_seq("GetStudioModeEnabled", json!({})).await {
        (sent, Ok(v)) => shared.update(|st| {
            if sent >= st.seq.studio {
                st.snap.studio_mode = v["studioModeEnabled"].as_bool().unwrap_or(false);
                st.studio_known = true;
            }
        }),
        (_, Err(e)) => tracing::warn!("OBS: GetStudioModeEnabled: {e}"),
    }
}

async fn refresh_tally(shared: Arc<Shared>, conn: Arc<Conn>, source: String) {
    let (sent, r) = conn
        .request_seq("GetSourceActive", json!({ "sourceName": source }))
        .await;
    let tally = match r {
        Ok(v) => Tally {
            source_found: Some(true),
            program: v["videoActive"].as_bool().unwrap_or(false),
            showing: v["videoShowing"].as_bool().unwrap_or(false),
        },
        Err(ReqError::Status {
            code: status::RESOURCE_NOT_FOUND,
            ..
        }) => Tally {
            source_found: Some(false),
            program: false,
            showing: false,
        },
        Err(e) => {
            tracing::warn!("OBS: GetSourceActive «{source}»: {e}");
            return;
        }
    };
    shared.update(|st| {
        if st.source_name == source && sent >= st.seq.tally {
            st.snap.tally = tally;
        }
    });
}

async fn initial_sync(shared: Arc<Shared>, conn: Arc<Conn>, source: String) {
    // En paralelo: la latencia de la sincronización es la de la petición más lenta, no la suma.
    tokio::join!(
        refresh_scenes(shared.clone(), conn.clone()),
        refresh_studio(shared.clone(), conn.clone()),
        refresh_tally(shared.clone(), conn.clone(), source),
    );
    shared.update(|st| st.snap.synced = true);
}

async fn action_loop(shared: Arc<Shared>, conn: Arc<Conn>) {
    loop {
        shared.wake_actions.notified().await;
        let a = {
            let mut g = shared.actions.lock();
            crate::Actions {
                preview: g.preview.take(),
                program: g.program.take(),
                transition: std::mem::take(&mut g.transition),
                create_source: None,
            }
        };
        // Orden fijo: escena primero y luego la transición, para que "elegir y cortar" funcione.
        if let Some(scene) = a.preview {
            if let Err(e) = conn
                .request("SetCurrentPreviewScene", json!({ "sceneName": scene }))
                .await
            {
                shared.push_event(ObsEvent::Error(format!(
                    "No se pudo poner «{scene}» en vista previa: {e}"
                )));
            }
        }
        if let Some(scene) = a.program {
            if let Err(e) = conn
                .request("SetCurrentProgramScene", json!({ "sceneName": scene }))
                .await
            {
                shared.push_event(ObsEvent::Error(format!(
                    "No se pudo poner «{scene}» en programa: {e}"
                )));
            }
        }
        if a.transition {
            if let Err(e) = conn.request("TriggerStudioModeTransition", json!({})).await {
                shared.push_event(ObsEvent::Error(format!(
                    "No se pudo lanzar la transición: {e}"
                )));
            }
        }
    }
}

async fn create_loop(shared: Arc<Shared>, conn: Arc<Conn>) {
    loop {
        shared.wake_create.notified().await;
        let Some(node) = shared.actions.lock().create_source.take() else {
            continue;
        };
        let source = shared.state.lock().source_name.clone();
        match create_source(&shared, &conn, &source, &node).await {
            Ok(msg) => shared.push_event(ObsEvent::Info(msg)),
            Err(msg) => shared.push_event(ObsEvent::Error(msg)),
        }
        refresh_tally(shared.clone(), conn.clone(), source).await;
    }
}

async fn create_source(
    shared: &Shared,
    conn: &Conn,
    source: &str,
    node: &str,
) -> Result<String, String> {
    if source.trim().is_empty() {
        return Err("Crear la fuente en OBS: falta el nombre de la fuente en los ajustes".into());
    }

    let kinds = conn
        .request("GetInputKindList", json!({ "unversioned": false }))
        .await
        .map_err(ctx("tipos de fuente"))?;
    let kinds: Vec<&str> = kinds["inputKinds"]
        .as_array()
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let Some(kind) = kinds
        .iter()
        .find(|k| **k == "pipewire-camera-source")
        .or_else(|| {
            kinds
                .iter()
                .find(|k| k.starts_with("pipewire-camera-source"))
        })
        .map(|k| k.to_string())
    else {
        return Err("Esta instalación de OBS no ofrece la fuente «Dispositivo de captura de vídeo (PipeWire)» \
                    (pipewire-camera-source)"
            .into());
    };

    let (studio, preview, program) = {
        let st = shared.state.lock();
        (
            st.snap.studio_mode,
            st.snap.preview_scene.clone(),
            st.snap.program_scene.clone(),
        )
    };
    let scene = match if studio { preview.or(program) } else { program } {
        Some(s) => s,
        None => {
            let v = conn
                .request("GetCurrentProgramScene", json!({}))
                .await
                .map_err(ctx("escena actual"))?;
            str_field(&v, "sceneName")
                .ok_or("Crear la fuente en OBS: OBS no indicó la escena actual")?
        }
    };

    let mut report = Vec::new();
    match conn
        .request("GetInputSettings", json!({ "inputName": source }))
        .await
    {
        Ok(v) => {
            let existing = v["inputKind"].as_str().unwrap_or_default();
            if !existing.starts_with("pipewire-camera-source") {
                return Err(format!(
                    "Ya existe en OBS una fuente «{source}» de otro tipo ({existing}); bórrala o cambia el nombre en los ajustes"
                ));
            }
            match conn
                .request(
                    "GetSceneItemId",
                    json!({ "sceneName": scene, "sourceName": source }),
                )
                .await
            {
                Ok(_) => report.push(format!("la fuente «{source}» ya existía en «{scene}»")),
                Err(e) if e.code() == Some(status::RESOURCE_NOT_FOUND) => {
                    conn.request("CreateSceneItem", json!({ "sceneName": scene, "sourceName": source, "sceneItemEnabled": true }))
                        .await
                        .map_err(ctx("añadir a la escena"))?;
                    report.push(format!("fuente «{source}» existente añadida a «{scene}»"));
                }
                Err(e) => return Err(ctx("buscar en la escena")(e)),
            }
        }
        Err(e) if e.code() == Some(status::RESOURCE_NOT_FOUND) => {
            conn.request(
                "CreateInput",
                json!({ "sceneName": scene, "inputName": source, "inputKind": kind, "inputSettings": {}, "sceneItemEnabled": true }),
            )
            .await
            .map_err(ctx("crear la entrada"))?;
            report.push(format!("fuente «{source}» creada en «{scene}»"));
        }
        Err(e) => return Err(ctx("comprobar si existe")(e)),
    }

    // El nombre de la propiedad del dispositivo se descubre en los ajustes por defecto del tipo.
    let defaults = conn
        .request("GetInputDefaultSettings", json!({ "inputKind": kind }))
        .await
        .map_err(ctx("ajustes por defecto"))?;
    let keys: Vec<String> = defaults["defaultInputSettings"]
        .as_object()
        .map(|o| o.keys().cloned().collect())
        .unwrap_or_default();
    tracing::info!("OBS: ajustes de {kind}: {keys:?}");
    let mut props = vec!["device_id".to_string()];
    props.extend(
        keys.into_iter()
            .filter(|k| k != "device_id" && k.contains("device")),
    );

    let needle = node.to_lowercase();
    let mut seen: Vec<String> = Vec::new();
    for attempt in 0..DEVICE_LIST_ATTEMPTS {
        for prop in &props {
            let items = match conn
                .request(
                    "GetInputPropertiesListPropertyItems",
                    json!({ "inputName": source, "propertyName": prop }),
                )
                .await
            {
                Ok(v) => v["propertyItems"].as_array().cloned().unwrap_or_default(),
                Err(e) => {
                    tracing::debug!("OBS: lista «{prop}»: {e}");
                    continue;
                }
            };
            seen = items
                .iter()
                .filter_map(|i| str_field(i, "itemName"))
                .collect();
            let hit = items.iter().find(|i| {
                i["itemEnabled"].as_bool() != Some(false)
                    && (i["itemName"]
                        .as_str()
                        .is_some_and(|n| n.to_lowercase().contains(&needle))
                        || i["itemValue"]
                            .as_str()
                            .is_some_and(|n| n.to_lowercase().contains(&needle)))
            });
            if let Some(item) = hit {
                let name = item["itemName"].as_str().unwrap_or_default().to_string();
                conn.request(
                    "SetInputSettings",
                    json!({ "inputName": source, "inputSettings": { prop.as_str(): item["itemValue"].clone() }, "overlay": true }),
                )
                .await
                .map_err(ctx("seleccionar el dispositivo"))?;
                report.push(format!("dispositivo «{name}» seleccionado"));
                return Ok(capitalize(&report.join("; ")));
            }
        }
        if attempt + 1 < DEVICE_LIST_ATTEMPTS {
            tokio::time::sleep(DEVICE_LIST_INTERVAL).await;
        }
    }
    let listed = if seen.is_empty() {
        "ninguno".to_string()
    } else {
        seen.join(", ")
    };
    Err(format!(
        "{}, pero OBS no lista ningún dispositivo «{node}» (dispositivos: {listed}). Comprueba que Camdalf publica \
         la cámara PipeWire y que OBS tiene permiso de cámara en el portal; si no, elígelo a mano en las propiedades de la fuente",
        capitalize(&report.join("; "))
    ))
}

fn ctx(what: &'static str) -> impl Fn(ReqError) -> String {
    move |e| format!("Crear la fuente en OBS: {what}: {e}")
}

fn capitalize(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_uppercase().chain(c).collect(),
        None => String::new(),
    }
}
