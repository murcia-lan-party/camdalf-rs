//! Servidor obs-websocket v5 simulado para probar el cliente sin OBS.

use camdalf_core::ObsSettings;
use camdalf_obs::{ObsEvent, ObsHandle, ObsSnapshot, ObsStatus};
use futures_util::{SinkExt, StreamExt};
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::{broadcast, mpsc};
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::Message;

const PASSWORD: &str = "supersecretpassword";
const SALT: &str = "lM1GncleQOaCu9lT1yeUZhFYnqhsLLP1G5lAGo3ixaI=";
const CHALLENGE: &str = "+IxH4CnCiqpX1rM9scsNynZzbOe4KhDeYcTNS3PDaeY=";
/// Calculado con openssl, no con el código del crate.
const EXPECTED_AUTH: &str = "1Ct943GAT+6YQUUX47Ia/ncufilbe6+oD6lY+5kaCu4=";
const SOURCE: &str = "Camdalf";

struct MockState {
    require_auth: bool,
    scenes: Vec<String>,
    program: String,
    preview: String,
    studio: bool,
    /// None = la fuente no existe.
    source: Option<(bool, bool)>,
    inputs: HashMap<String, String>,
    device_items: Vec<Value>,
    delays: HashMap<String, u64>,
    log: Vec<(String, Value)>,
}

struct MockInner {
    state: Mutex<MockState>,
    events: broadcast::Sender<String>,
    tasks: Mutex<Vec<JoinHandle<()>>>,
    identifies: AtomicUsize,
    auth_failures: AtomicUsize,
    port: Mutex<u16>,
}

#[derive(Clone)]
struct Mock(Arc<MockInner>);

impl Mock {
    async fn start(require_auth: bool) -> Mock {
        let (events, _) = broadcast::channel(64);
        let m = Mock(Arc::new(MockInner {
            state: Mutex::new(MockState {
                require_auth,
                scenes: vec!["Plano A".into(), "Plano B".into(), "Pizarra".into()],
                program: "Plano A".into(),
                preview: "Plano B".into(),
                studio: false,
                source: Some((false, false)),
                inputs: HashMap::new(),
                device_items: vec![],
                delays: HashMap::new(),
                log: vec![],
            }),
            events,
            tasks: Mutex::new(vec![]),
            identifies: AtomicUsize::new(0),
            auth_failures: AtomicUsize::new(0),
            port: Mutex::new(0),
        }));
        m.listen(0).await;
        m
    }

    async fn listen(&self, port: u16) {
        let listener = TcpListener::bind(("127.0.0.1", port)).await.unwrap();
        *self.0.port.lock() = listener.local_addr().unwrap().port();
        let me = self.clone();
        let h = tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                let me2 = me.clone();
                let h = tokio::spawn(async move { me2.serve(tcp).await });
                me.0.tasks.lock().push(h);
            }
        });
        self.0.tasks.lock().push(h);
    }

    /// Simula que OBS se cierra: se cae el puerto y todas las conexiones.
    fn stop(&self) {
        for h in self.0.tasks.lock().drain(..) {
            h.abort();
        }
    }

    fn port(&self) -> u16 {
        *self.0.port.lock()
    }

    fn emit(&self, event_type: &str, data: Value) {
        let msg = json!({ "op": 5, "d": { "eventType": event_type, "eventIntent": 0, "eventData": data } });
        let _ = self.0.events.send(msg.to_string());
    }

    fn log(&self) -> Vec<(String, Value)> {
        self.0.state.lock().log.clone()
    }

    fn requests_named(&self, ty: &str) -> Vec<Value> {
        self.log()
            .into_iter()
            .filter(|(t, _)| t == ty)
            .map(|(_, d)| d)
            .collect()
    }

    async fn serve(&self, tcp: tokio::net::TcpStream) {
        let Ok(mut ws) = tokio_tungstenite::accept_async(tcp).await else {
            return;
        };
        let require_auth = self.0.state.lock().require_auth;
        let mut hello = json!({ "op": 0, "d": { "obsStudioVersion": "33.0.3", "obsWebSocketVersion": "5.6.3", "rpcVersion": 1 } });
        if require_auth {
            hello["d"]["authentication"] = json!({ "challenge": CHALLENGE, "salt": SALT });
        }
        if ws
            .send(Message::Text(hello.to_string().into()))
            .await
            .is_err()
        {
            return;
        }
        let identify: Value = loop {
            match ws.next().await {
                Some(Ok(Message::Text(t))) => break serde_json::from_str(t.as_str()).unwrap(),
                Some(Ok(_)) => continue,
                _ => return,
            }
        };
        assert_eq!(identify["op"], 1);
        let subs = identify["d"]["eventSubscriptions"].as_u64().unwrap();
        assert_eq!(
            subs & (1 << 17 | 1 << 18 | 1 << 2 | 1 << 10),
            1 << 17 | 1 << 18 | 1 << 2 | 1 << 10
        );
        self.0.identifies.fetch_add(1, Ordering::SeqCst);
        if require_auth && identify["d"]["authentication"].as_str() != Some(EXPECTED_AUTH) {
            self.0.auth_failures.fetch_add(1, Ordering::SeqCst);
            let _ = ws
                .send(Message::Close(Some(CloseFrame {
                    code: CloseCode::from(4009),
                    reason: "Authentication failed.".into(),
                })))
                .await;
            return;
        }
        let ok = json!({ "op": 2, "d": { "negotiatedRpcVersion": 1 } });
        if ws.send(Message::Text(ok.to_string().into())).await.is_err() {
            return;
        }
        let (mut sink, mut stream) = ws.split();
        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        let mut events = self.0.events.subscribe();
        loop {
            tokio::select! {
                m = stream.next() => match m {
                    Some(Ok(Message::Text(t))) => {
                        let v: Value = serde_json::from_str(t.as_str()).unwrap();
                        if v["op"] == 6 {
                            let (resp, delay) = self.handle(&v["d"]);
                            let tx = tx.clone();
                            tokio::spawn(async move {
                                tokio::time::sleep(Duration::from_millis(delay)).await;
                                let _ = tx.send(resp.to_string());
                            });
                        }
                    }
                    Some(Ok(_)) => {}
                    _ => return,
                },
                Some(out) = rx.recv() => {
                    if sink.send(Message::Text(out.into())).await.is_err() { return; }
                }
                Ok(ev) = events.recv() => {
                    if sink.send(Message::Text(ev.into())).await.is_err() { return; }
                }
            }
        }
    }

    fn handle(&self, d: &Value) -> (Value, u64) {
        let ty = d["requestType"].as_str().unwrap().to_string();
        let data = d["requestData"].clone();
        let mut st = self.0.state.lock();
        st.log.push((ty.clone(), data.clone()));
        let delay = st.delays.get(&ty).copied().unwrap_or(0);
        let mut follow: Vec<(&str, Value)> = vec![];
        let r: Result<Value, (i64, &str)> = match ty.as_str() {
            "GetSceneList" => {
                let n = st.scenes.len();
                let scenes: Vec<Value> = st
                    .scenes
                    .iter()
                    .enumerate()
                    .map(|(i, s)| json!({ "sceneIndex": n - 1 - i, "sceneName": s, "sceneUuid": format!("u{i}") }))
                    .rev()
                    .collect();
                Ok(json!({
                    "currentProgramSceneName": st.program,
                    "currentPreviewSceneName": if st.studio { json!(st.preview) } else { Value::Null },
                    "scenes": scenes,
                }))
            }
            "GetStudioModeEnabled" => Ok(json!({ "studioModeEnabled": st.studio })),
            "GetSourceActive" => match st.source {
                Some((a, s)) if data["sourceName"] == SOURCE => {
                    Ok(json!({ "videoActive": a, "videoShowing": s }))
                }
                _ => Err((600, "No source was found by the name of `x`.")),
            },
            "SetCurrentPreviewScene" if !st.studio => Err((506, "Studio mode is not active.")),
            "SetCurrentPreviewScene" => {
                st.preview = data["sceneName"].as_str().unwrap().into();
                follow.push((
                    "CurrentPreviewSceneChanged",
                    json!({ "sceneName": st.preview }),
                ));
                Ok(Value::Null)
            }
            "SetCurrentProgramScene" => {
                st.program = data["sceneName"].as_str().unwrap().into();
                follow.push((
                    "CurrentProgramSceneChanged",
                    json!({ "sceneName": st.program }),
                ));
                Ok(Value::Null)
            }
            "TriggerStudioModeTransition" if !st.studio => Err((506, "Studio mode is not active.")),
            "TriggerStudioModeTransition" => Ok(Value::Null),
            "GetInputKindList" => Ok(
                json!({ "inputKinds": ["ffmpeg_source", "pipewire-camera-source", "v4l2_input"] }),
            ),
            "GetCurrentProgramScene" => Ok(json!({ "sceneName": st.program })),
            "GetInputSettings" => match st.inputs.get(data["inputName"].as_str().unwrap()) {
                Some(k) => Ok(json!({ "inputSettings": {}, "inputKind": k })),
                None => Err((600, "No source was found")),
            },
            "CreateInput" => {
                let name = data["inputName"].as_str().unwrap().to_string();
                st.inputs
                    .insert(name, data["inputKind"].as_str().unwrap().into());
                st.source = Some((false, false));
                Ok(json!({ "inputUuid": "x", "sceneItemId": 1 }))
            }
            "GetInputDefaultSettings" => Ok(
                json!({ "defaultInputSettings": { "device_id": "", "video_format": "", "resolution": "", "framerate": "" } }),
            ),
            "GetInputPropertiesListPropertyItems" if data["propertyName"] == "device_id" => {
                Ok(json!({ "propertyItems": st.device_items }))
            }
            "GetInputPropertiesListPropertyItems" => Err((600, "no such property")),
            "SetInputSettings" => Ok(Value::Null),
            _ => Err((204, "unknown")),
        };
        for (t, d) in follow {
            let msg = json!({ "op": 5, "d": { "eventType": t, "eventIntent": 4, "eventData": d } });
            let _ = self.0.events.send(msg.to_string());
        }
        let resp = match r {
            Ok(v) => json!({ "op": 7, "d": { "requestType": ty, "requestId": d["requestId"],
                "requestStatus": { "result": true, "code": 100 }, "responseData": v } }),
            Err((code, comment)) => {
                json!({ "op": 7, "d": { "requestType": ty, "requestId": d["requestId"],
                "requestStatus": { "result": false, "code": code, "comment": comment } } })
            }
        };
        (resp, delay)
    }
}

fn settings(port: u16, password: &str) -> ObsSettings {
    let mut presets = BTreeMap::new();
    presets.insert("Plano A".to_string(), "1".to_string());
    presets.insert("Pizarra".to_string(), "pizarra-token".to_string());
    ObsSettings {
        enabled: true,
        host: "127.0.0.1".into(),
        port,
        password: password.into(),
        source_name: SOURCE.into(),
        scene_presets: presets,
        ..Default::default()
    }
}

fn start(port: u16, password: &str) -> ObsHandle {
    ObsHandle::start(
        &tokio::runtime::Handle::current(),
        settings(port, password),
        None,
    )
}

async fn wait_for(h: &ObsHandle, what: &str, f: impl Fn(&ObsSnapshot) -> bool) -> Arc<ObsSnapshot> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    loop {
        let s = h.snapshot();
        if f(&s) {
            return s;
        }
        if tokio::time::Instant::now() > deadline {
            panic!("tiempo agotado esperando {what}: {s:?}");
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn wait_event(h: &ObsHandle, what: &str, f: impl Fn(&ObsEvent) -> bool) -> ObsEvent {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    let mut seen = vec![];
    loop {
        for e in h.poll_events() {
            if f(&e) {
                return e;
            }
            seen.push(e);
        }
        if tokio::time::Instant::now() > deadline {
            panic!("tiempo agotado esperando {what}; eventos vistos: {seen:?}");
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn synced(h: &ObsHandle) -> Arc<ObsSnapshot> {
    wait_for(h, "sincronizado", |s| s.status.is_connected() && s.synced).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn auth_success_and_initial_sync() {
    let mock = Mock::start(true).await;
    let pokes = Arc::new(AtomicUsize::new(0));
    let p = pokes.clone();
    let h = ObsHandle::start(
        &tokio::runtime::Handle::current(),
        settings(mock.port(), PASSWORD),
        Some(Arc::new(move || {
            p.fetch_add(1, Ordering::SeqCst);
        })),
    );
    let s = synced(&h).await;
    assert_eq!(
        s.status,
        ObsStatus::Connected {
            obs_version: "33.0.3".into(),
            websocket_version: "5.6.3".into()
        }
    );
    assert_eq!(s.scenes, vec!["Plano A", "Plano B", "Pizarra"]);
    assert_eq!(s.program_scene.as_deref(), Some("Plano A"));
    assert_eq!(s.preview_scene, None);
    assert!(!s.studio_mode);
    assert_eq!(s.tally.source_found, Some(true));
    assert!(pokes.load(Ordering::SeqCst) > 0);
    assert_eq!(mock.0.auth_failures.load(Ordering::SeqCst), 0);
    assert!(s.status.describe().contains("conectado"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn auth_failure_then_fixed_password() {
    let mock = Mock::start(true).await;
    let h = start(mock.port(), "mala");
    let s = wait_for(&h, "fallo de autenticación", |s| {
        matches!(s.status, ObsStatus::AuthFailed { .. })
    })
    .await;
    assert!(
        s.status.describe().contains("contraseña incorrecta"),
        "{}",
        s.status.describe()
    );
    // No insiste con la misma contraseña.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(mock.0.auth_failures.load(Ordering::SeqCst), 1);

    h.update_settings(settings(mock.port(), PASSWORD));
    synced(&h).await;

    let h2 = start(mock.port(), "");
    let s = wait_for(&h2, "sin contraseña", |s| {
        matches!(s.status, ObsStatus::AuthFailed { .. })
    })
    .await;
    assert!(s.status.describe().contains("no hay ninguna configurada"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reconnects_after_server_restart() {
    let mock = Mock::start(false).await;
    let port = mock.port();
    let h = start(port, "");
    synced(&h).await;

    mock.stop();
    let s = wait_for(&h, "desconexión", |s| {
        matches!(s.status, ObsStatus::Disconnected { .. })
    })
    .await;
    assert_eq!(
        s.tally.source_found, None,
        "sin conexión el tally no puede quedar encendido"
    );
    assert!(s.scenes.is_empty());

    tokio::time::sleep(Duration::from_millis(1200)).await;
    mock.listen(port).await;
    synced(&h).await;
    assert_eq!(mock.0.identifies.load(Ordering::SeqCst), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn starts_before_obs_and_disabled_does_nothing() {
    // Puerto libre: se reserva y se suelta.
    let port = TcpListener::bind("127.0.0.1:0")
        .await
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let h = start(port, "");
    wait_for(&h, "desconectado", |s| {
        matches!(s.status, ObsStatus::Disconnected { .. })
    })
    .await;
    h.transition();
    assert_eq!(
        h.poll_events(),
        vec![ObsEvent::Error("OBS no está conectado".into())]
    );

    let mut off = settings(port, "");
    off.enabled = false;
    h.update_settings(off);
    wait_for(&h, "desactivado", |s| s.status == ObsStatus::Disabled).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tally_transitions() {
    let mock = Mock::start(false).await;
    let h = start(mock.port(), "");
    let s = synced(&h).await;
    assert!(!s.tally.program && !s.tally.preview());

    mock.emit(
        "InputShowStateChanged",
        json!({ "inputName": SOURCE, "inputUuid": "x", "videoShowing": true }),
    );
    let s = wait_for(&h, "tally verde", |s| s.tally.preview()).await;
    assert!(!s.tally.program);

    // Otra fuente no afecta.
    mock.emit(
        "InputActiveStateChanged",
        json!({ "inputName": "Otra", "inputUuid": "y", "videoActive": true }),
    );
    mock.emit(
        "InputActiveStateChanged",
        json!({ "inputName": SOURCE, "inputUuid": "x", "videoActive": true }),
    );
    let s = wait_for(&h, "tally rojo", |s| s.tally.program).await;
    assert!(!s.tally.preview());

    mock.emit(
        "InputActiveStateChanged",
        json!({ "inputName": SOURCE, "inputUuid": "x", "videoActive": false }),
    );
    mock.emit(
        "InputShowStateChanged",
        json!({ "inputName": SOURCE, "inputUuid": "x", "videoShowing": false }),
    );
    wait_for(&h, "tally apagado", |s| {
        !s.tally.program && !s.tally.showing
    })
    .await;

    // La fuente desaparece de OBS.
    mock.0.state.lock().source = None;
    mock.emit(
        "InputRemoved",
        json!({ "inputName": SOURCE, "inputUuid": "x" }),
    );
    wait_for(&h, "fuente inexistente", |s| {
        s.tally.source_found == Some(false)
    })
    .await;

    // Cambiar la fuente en los ajustes re-consulta el tally sin reconectar.
    mock.0.state.lock().source = Some((true, true));
    let mut st = settings(mock.port(), "");
    st.source_name = "Otra cosa".into();
    h.update_settings(st);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !mock
        .requests_named("GetSourceActive")
        .iter()
        .any(|d| d["sourceName"] == "Otra cosa")
    {
        assert!(
            tokio::time::Instant::now() < deadline,
            "no consultó la fuente nueva"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    wait_for(&h, "fuente nueva inexistente", |s| {
        s.tally.source_found == Some(false)
    })
    .await;
    h.update_settings(settings(mock.port(), ""));
    wait_for(&h, "rojo de nuevo", |s| {
        s.tally.program && s.tally.source_found == Some(true)
    })
    .await;
    assert_eq!(mock.0.identifies.load(Ordering::SeqCst), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn preset_event_without_studio_mode() {
    let mock = Mock::start(false).await;
    let h = start(mock.port(), "");
    synced(&h).await;

    mock.emit(
        "CurrentPreviewSceneChanged",
        json!({ "sceneName": "Pizarra" }),
    );
    mock.emit(
        "CurrentProgramSceneChanged",
        json!({ "sceneName": "Plano B" }),
    );
    mock.emit(
        "CurrentProgramSceneChanged",
        json!({ "sceneName": "Pizarra" }),
    );
    let e = wait_event(&h, "preset", |e| matches!(e, ObsEvent::RecallPreset { .. })).await;
    assert_eq!(
        e,
        ObsEvent::RecallPreset {
            scene: "Pizarra".into(),
            preset: "pizarra-token".into(),
            camera_on_program: false
        }
    );
    let s = h.snapshot();
    assert_eq!(s.program_scene.as_deref(), Some("Pizarra"));
    // Solo uno: la vista previa sin modo estudio y "Plano B" (sin preset) no disparan nada.
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(h.poll_events().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn preset_event_with_studio_mode() {
    let mock = Mock::start(false).await;
    mock.0.state.lock().studio = true;
    let h = start(mock.port(), "");
    let s = synced(&h).await;
    assert!(s.studio_mode);
    assert_eq!(s.preview_scene.as_deref(), Some("Plano B"));

    mock.emit(
        "InputActiveStateChanged",
        json!({ "inputName": SOURCE, "videoActive": true }),
    );
    wait_for(&h, "en el aire", |s| s.tally.program).await;
    // En modo estudio el programa no dispara presets (la cámara ya estaría en el aire).
    mock.emit(
        "CurrentProgramSceneChanged",
        json!({ "sceneName": "Pizarra" }),
    );
    mock.emit(
        "CurrentPreviewSceneChanged",
        json!({ "sceneName": "Plano A" }),
    );
    let e = wait_event(&h, "preset", |e| matches!(e, ObsEvent::RecallPreset { .. })).await;
    assert_eq!(
        e,
        ObsEvent::RecallPreset {
            scene: "Plano A".into(),
            preset: "1".into(),
            camera_on_program: true
        }
    );
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(h.poll_events().is_empty());

    // Al salir de modo estudio vuelve a mandar el programa.
    mock.emit(
        "StudioModeStateChanged",
        json!({ "studioModeEnabled": false }),
    );
    wait_for(&h, "modo estudio apagado", |s| {
        !s.studio_mode && s.preview_scene.is_none()
    })
    .await;
    mock.emit(
        "CurrentProgramSceneChanged",
        json!({ "sceneName": "Plano A" }),
    );
    wait_event(
        &h,
        "preset sin estudio",
        |e| matches!(e, ObsEvent::RecallPreset { preset, .. } if preset == "1"),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn request_response_correlation_out_of_order() {
    let mock = Mock::start(false).await;
    {
        let mut st = mock.0.state.lock();
        st.studio = true;
        st.source = Some((true, true));
        // GetSceneList responde el último aunque se pidió el primero.
        st.delays.insert("GetSceneList".into(), 300);
        st.delays.insert("GetStudioModeEnabled".into(), 150);
    }
    let h = start(mock.port(), "");
    let s = synced(&h).await;
    assert_eq!(s.scenes.len(), 3);
    assert_eq!(s.program_scene.as_deref(), Some("Plano A"));
    assert_eq!(s.preview_scene.as_deref(), Some("Plano B"));
    assert!(s.studio_mode);
    assert!(s.tally.program && s.tally.showing);
    let ids: Vec<String> = mock.log().iter().map(|(t, _)| t.clone()).collect();
    assert!(ids.contains(&"GetSourceActive".to_string()));

    // Un evento posterior a la petición pero anterior a su respuesta no lo pisa una respuesta vieja.
    mock.0
        .state
        .lock()
        .delays
        .insert("GetSceneList".into(), 300);
    mock.emit(
        "SceneCreated",
        json!({ "sceneName": "Nueva", "isGroup": false }),
    );
    tokio::time::sleep(Duration::from_millis(50)).await;
    mock.emit(
        "CurrentPreviewSceneChanged",
        json!({ "sceneName": "Pizarra" }),
    );
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(h.snapshot().preview_scene.as_deref(), Some("Pizarra"));

    // Órdenes: escena y corte, en ese orden.
    h.set_preview_scene("Plano A");
    h.transition();
    wait_for(&h, "preview Plano A", |s| {
        s.preview_scene.as_deref() == Some("Plano A")
    })
    .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let order: Vec<String> = mock
        .log()
        .into_iter()
        .map(|(t, _)| t)
        .filter(|t| t.starts_with("Set") || t.starts_with("Trigger"))
        .collect();
    assert_eq!(
        order,
        vec!["SetCurrentPreviewScene", "TriggerStudioModeTransition"]
    );
    assert!(h
        .poll_events()
        .iter()
        .all(|e| !matches!(e, ObsEvent::Error(_))));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn request_errors_are_reported_in_spanish() {
    let mock = Mock::start(false).await;
    let h = start(mock.port(), "");
    synced(&h).await;
    h.transition();
    let e = wait_event(&h, "error", |e| matches!(e, ObsEvent::Error(_))).await;
    let ObsEvent::Error(msg) = e else {
        unreachable!()
    };
    assert!(msg.contains("modo estudio no está activo"), "{msg}");

    h.set_program_scene("Pizarra");
    wait_for(&h, "programa Pizarra", |s| {
        s.program_scene.as_deref() == Some("Pizarra")
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn create_source_selects_pipewire_node() {
    let mock = Mock::start(false).await;
    {
        let mut st = mock.0.state.lock();
        st.source = None;
        st.device_items = vec![
            json!({ "itemName": "Webcam integrada", "itemEnabled": true, "itemValue": "41" }),
            json!({ "itemName": "Camdalf", "itemEnabled": true, "itemValue": "57" }),
        ];
    }
    let h = start(mock.port(), "");
    let s = synced(&h).await;
    assert_eq!(s.tally.source_found, Some(false));

    h.create_source("camdalf");
    let e = wait_event(&h, "info", |e| {
        matches!(e, ObsEvent::Info(_) | ObsEvent::Error(_))
    })
    .await;
    assert!(
        matches!(&e, ObsEvent::Info(m) if m.contains("creada en «Plano A»") && m.contains("«Camdalf» seleccionado")),
        "{e:?}"
    );
    let create = mock.requests_named("CreateInput");
    assert_eq!(create.len(), 1);
    assert_eq!(create[0]["inputKind"], "pipewire-camera-source");
    assert_eq!(create[0]["sceneName"], "Plano A");
    assert_eq!(create[0]["inputName"], SOURCE);
    let set = mock.requests_named("SetInputSettings");
    assert_eq!(set[0]["inputSettings"], json!({ "device_id": "57" }));
    wait_for(&h, "fuente encontrada", |s| {
        s.tally.source_found == Some(true)
    })
    .await;

    // Segunda vez: ya existe, no se duplica.
    h.create_source("camdalf");
    wait_event(&h, "info 2", |e| {
        matches!(e, ObsEvent::Info(_) | ObsEvent::Error(_))
    })
    .await;
    assert_eq!(mock.requests_named("CreateInput").len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn create_source_reports_missing_node() {
    let mock = Mock::start(false).await;
    mock.0.state.lock().device_items =
        vec![json!({ "itemName": "Webcam integrada", "itemEnabled": true, "itemValue": "41" })];
    let h = start(mock.port(), "");
    synced(&h).await;
    h.create_source("Camdalf");
    let e = wait_event(&h, "error", |e| {
        matches!(e, ObsEvent::Error(_) | ObsEvent::Info(_))
    })
    .await;
    assert!(
        matches!(&e, ObsEvent::Error(m) if m.contains("no lista ningún dispositivo") && m.contains("Webcam integrada")),
        "{e:?}"
    );
    assert!(mock.requests_named("SetInputSettings").is_empty());
}
