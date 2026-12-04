//! Cámara PTZ simulada para pruebas e integración: ONVIF (device, media,
//! PTZ, imaging) por HTTP, DVRIP/Sofia por TCP, /form/setPTZCfg, estado en
//! JSON (GET /state) y registro de órdenes (GET /log).
//!
//! Cada petición SOAP se analiza con un parser XML de verdad y se comprueba
//! el UsernameToken; los fallos se cuentan para que las pruebas los vean.

mod dvrip;
mod onvif;
pub mod sim;

use crate::http::read_headers;
use anyhow::{Context, Result};
use parking_lot::Mutex;
use serde::Serialize;
use sim::{FocusSim, Sim};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, UdpSocket};
use tokio::task::JoinHandle;
use tracing::info;

pub use sim::FocusSim as MockFocus;

#[derive(Debug, Clone)]
pub struct MockConfig {
    pub bind: String,
    /// 0 = puerto efímero.
    pub onvif_port: u16,
    /// None = sin DVRIP; Some(0) = puerto efímero.
    pub dvrip_port: Option<u16>,
    /// None = sin WS-Discovery; Some(0) = puerto efímero.
    pub ws_discovery_port: Option<u16>,
    pub user: String,
    pub pass: String,
    /// Latencia artificial de toda respuesta ONVIF/HTTP.
    pub latency: Duration,
    /// Latencia por operación (nombre local SOAP, p. ej. "GotoPreset").
    pub op_latency: HashMap<String, Duration>,
    pub dvrip_latency: Duration,
    /// Desfase del reloj de la cámara respecto al real.
    pub clock_offset_s: i64,
    /// Desfase máximo aceptado en wsu:Created.
    pub max_clock_skew_s: i64,
    /// Anunciar XAddrs con una IP vieja (como la IPD-E2A5L18).
    pub stale_xaddr: bool,
    /// Respetar el Timeout de ContinuousMove (XM lo ignora).
    pub honour_timeout: bool,
    /// tptz:Stop devuelve un fallo (para probar la alternativa de velocidad cero).
    pub stop_faults: bool,
    pub manufacturer: String,
    pub model: String,
    pub focus: FocusSim,
}

impl Default for MockConfig {
    fn default() -> Self {
        MockConfig {
            bind: "127.0.0.1".into(),
            onvif_port: 0,
            dvrip_port: Some(0),
            ws_discovery_port: None,
            user: "admin".into(),
            pass: "admin".into(),
            latency: Duration::from_millis(5),
            op_latency: HashMap::new(),
            dvrip_latency: Duration::from_millis(5),
            clock_offset_s: 0,
            max_clock_skew_s: 30,
            stale_xaddr: true,
            honour_timeout: true,
            stop_faults: false,
            manufacturer: "Camdalf".into(),
            model: "MOCK-PTZ".into(),
            focus: FocusSim::default(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct LogEntry {
    /// Milisegundos desde el arranque del simulador (reloj monótono).
    pub t_ms: f64,
    pub proto: &'static str,
    pub op: String,
    pub detail: String,
    pub conn: u64,
}

pub(crate) struct Inner {
    pub cfg: MockConfig,
    pub sim: Mutex<Sim>,
    pub log: Mutex<Vec<LogEntry>>,
    pub start: Instant,
    pub parse_errors: AtomicU64,
    pub auth_failures: AtomicU64,
    pub conn_ids: AtomicU64,
    pub onvif_port: u16,
    pub sessions: AtomicU64,
    /// Al soltar el simulador se cierran también las conexiones abiertas.
    pub closed: tokio::sync::watch::Sender<bool>,
}

impl Inner {
    pub fn record(&self, proto: &'static str, op: &str, detail: String, conn: u64) {
        let t_ms = self.start.elapsed().as_secs_f64() * 1000.0;
        info!(target: "camdalf_mock", "{t_ms:10.1} ms  {proto:5} #{conn:<3} {op} {detail}");
        self.log.lock().push(LogEntry { t_ms, proto, op: op.to_string(), detail, conn });
    }

    pub fn latency_for(&self, op: &str) -> Duration {
        self.cfg.op_latency.get(op).copied().unwrap_or(self.cfg.latency)
    }

    pub fn state_json(&self) -> serde_json::Value {
        let mut v = self.sim.lock().snapshot(Instant::now());
        if let Some(o) = v.as_object_mut() {
            o.insert("t_ms".into(), (self.start.elapsed().as_secs_f64() * 1000.0).into());
            o.insert("requests".into(), (self.log.lock().len() as u64).into());
            o.insert("parse_errors".into(), self.parse_errors.load(Ordering::Relaxed).into());
            o.insert("auth_failures".into(), self.auth_failures.load(Ordering::Relaxed).into());
        }
        v
    }
}

pub struct MockCamera {
    inner: Arc<Inner>,
    pub onvif_addr: SocketAddr,
    pub dvrip_addr: Option<SocketAddr>,
    pub ws_discovery_addr: Option<SocketAddr>,
    tasks: Vec<JoinHandle<()>>,
}

impl Drop for MockCamera {
    fn drop(&mut self) {
        self.inner.closed.send_replace(true);
        for t in &self.tasks {
            t.abort();
        }
    }
}

impl MockCamera {
    pub async fn start(cfg: MockConfig) -> Result<MockCamera> {
        let http = TcpListener::bind((cfg.bind.as_str(), cfg.onvif_port)).await.context("puerto ONVIF")?;
        let onvif_addr = http.local_addr()?;
        let dv = match cfg.dvrip_port {
            Some(p) => Some(TcpListener::bind((cfg.bind.as_str(), p)).await.context("puerto DVRIP")?),
            None => None,
        };
        let dvrip_addr = dv.as_ref().and_then(|l| l.local_addr().ok());
        let ws = match cfg.ws_discovery_port {
            Some(p) => Some(UdpSocket::bind((cfg.bind.as_str(), p)).await.context("puerto WS-Discovery")?),
            None => None,
        };
        let ws_discovery_addr = ws.as_ref().and_then(|s| s.local_addr().ok());
        let inner = Arc::new(Inner {
            sim: Mutex::new(Sim::new(cfg.focus.clone())),
            cfg,
            log: Mutex::new(Vec::new()),
            start: Instant::now(),
            parse_errors: AtomicU64::new(0),
            auth_failures: AtomicU64::new(0),
            conn_ids: AtomicU64::new(0),
            onvif_port: onvif_addr.port(),
            sessions: AtomicU64::new(0x0B),
            closed: tokio::sync::watch::channel(false).0,
        });
        let mut tasks = vec![tokio::spawn(serve_http(inner.clone(), http))];
        if let Some(l) = dv {
            tasks.push(tokio::spawn(dvrip::serve(inner.clone(), l)));
        }
        if let Some(s) = ws {
            tasks.push(tokio::spawn(serve_ws_discovery(inner.clone(), s)));
        }
        Ok(MockCamera { inner, onvif_addr, dvrip_addr, ws_discovery_addr, tasks })
    }

    pub fn log(&self) -> Vec<LogEntry> {
        self.inner.log.lock().clone()
    }

    pub fn clear_log(&self) {
        self.inner.log.lock().clear();
    }

    pub fn count(&self, op: &str) -> usize {
        self.inner.log.lock().iter().filter(|e| e.op == op).count()
    }

    /// Milisegundos del reloj del simulador (misma base que `LogEntry::t_ms`).
    pub fn now_ms(&self) -> f64 {
        self.inner.start.elapsed().as_secs_f64() * 1000.0
    }

    pub fn state(&self) -> serde_json::Value {
        self.inner.state_json()
    }

    pub fn parse_errors(&self) -> u64 {
        self.inner.parse_errors.load(Ordering::Relaxed)
    }

    pub fn auth_failures(&self) -> u64 {
        self.inner.auth_failures.load(Ordering::Relaxed)
    }

    pub fn with_sim<T>(&self, f: impl FnOnce(&mut Sim) -> T) -> T {
        let mut s = self.inner.sim.lock();
        s.advance(Instant::now());
        f(&mut s)
    }
}

struct Request {
    method: String,
    path: String,
    body: Vec<u8>,
}

async fn read_request<R: tokio::io::AsyncBufRead + Unpin>(r: &mut R) -> Result<Option<Request>> {
    let mut line = String::new();
    if r.read_line(&mut line).await? == 0 {
        return Ok(None);
    }
    let mut it = line.split_whitespace();
    let method = it.next().unwrap_or("").to_string();
    let path = it.next().unwrap_or("/").to_string();
    let headers = read_headers(r).await?;
    let len = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, v)| v.parse::<usize>().ok())
        .unwrap_or(0)
        .min(8 * 1024 * 1024);
    let mut body = vec![0u8; len];
    r.read_exact(&mut body).await?;
    Ok(Some(Request { method, path, body }))
}

async fn serve_http(inner: Arc<Inner>, l: TcpListener) {
    loop {
        let Ok((sock, _)) = l.accept().await else { continue };
        sock.set_nodelay(true).ok();
        let inner = inner.clone();
        let conn = inner.conn_ids.fetch_add(1, Ordering::Relaxed) + 1;
        let mut closed = inner.closed.subscribe();
        tokio::spawn(async move {
            let (rd, mut wr) = sock.into_split();
            let mut rd = BufReader::new(rd);
            // Peticiones en serie por conexión; conexiones en paralelo.
            loop {
                let req = tokio::select! {
                    r = read_request(&mut rd) => match r {
                        Ok(Some(req)) => req,
                        _ => break,
                    },
                    _ = closed.changed() => break,
                };
                let (status, ctype, body, delay) = handle_http(&inner, req, conn);
                if !delay.is_zero() {
                    tokio::select! {
                        _ = tokio::time::sleep(delay) => {}
                        _ = closed.changed() => break,
                    }
                }
                let head = format!(
                    "HTTP/1.1 {status} {}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n",
                    if status == 200 { "OK" } else { "Error" },
                    body.len()
                );
                if wr.write_all(head.as_bytes()).await.is_err() || wr.write_all(&body).await.is_err() {
                    break;
                }
            }
        });
    }
}

fn handle_http(inner: &Arc<Inner>, req: Request, conn: u64) -> (u16, &'static str, Vec<u8>, Duration) {
    let path_only = req.path.split('?').next().unwrap_or("").to_string();
    let query = req.path.split_once('?').map(|(_, q)| q.to_string()).unwrap_or_default();
    match (req.method.as_str(), path_only.as_str()) {
        ("GET", "/state") => (200, "application/json", inner.state_json().to_string().into_bytes(), Duration::ZERO),
        ("GET", "/log") => {
            let l = serde_json::to_vec(&*inner.log.lock()).unwrap_or_default();
            (200, "application/json", l, Duration::ZERO)
        }
        ("GET", "/snapshot.jpg") => {
            inner.record("http", "Snapshot", String::new(), conn);
            (200, "image/jpeg", vec![0xFF, 0xD8, 0xFF, 0xE0, 0, 0x10, b'J', b'F', b'I', b'F', 0, 0xFF, 0xD9], inner.cfg.latency)
        }
        ("GET", "/form/setPTZCfg") | ("GET", "/form/presetSet") => {
            let (status, text) = form(inner, &path_only, &query, conn);
            (status, "text/plain", text.into_bytes(), inner.cfg.latency)
        }
        ("POST", _) => {
            let (status, body, op) = onvif::handle(inner, &req.body, conn);
            (status, "application/soap+xml; charset=utf-8", body.into_bytes(), inner.latency_for(&op))
        }
        _ => (404, "text/plain", b"no encontrado".to_vec(), Duration::ZERO),
    }
}

fn form(inner: &Arc<Inner>, path: &str, query: &str, conn: u64) -> (u16, String) {
    let q: HashMap<&str, &str> = query.split('&').filter_map(|kv| kv.split_once('=')).collect();
    let now = Instant::now();
    let mut sim = inner.sim.lock();
    if path == "/form/presetSet" {
        inner.record("form", "presetSet", query.to_string(), conn);
        let n = q.get("presetNum").and_then(|v| v.parse::<u32>().ok()).unwrap_or(0) + 1;
        match q.get("flag").copied() {
            Some("4") => {
                if let Some(p) = sim.presets.get(&n.to_string()).cloned() {
                    sim.goto(now, (p.pan, p.tilt, p.zoom));
                }
            }
            Some("3") => {
                sim.advance(now);
                let (pan, tilt, zoom) = (sim.pan, sim.tilt, sim.zoom);
                sim.presets.insert(n.to_string(), sim::PresetPos { name: format!("preset{n}"), pan, tilt, zoom });
            }
            _ => {}
        }
        return (200, "ok".into());
    }
    let cmd = q.get("command").and_then(|v| v.parse::<u32>().ok()).unwrap_or(0);
    let speed = q.get("panSpeed").and_then(|v| v.parse::<f64>().ok()).unwrap_or(5.0) / 8.0;
    inner.record("form", "setPTZCfg", format!("command={cmd} speed={:.2}", speed), conn);
    let s = speed;
    let v = match cmd {
        1 => Some((0.0, s, 0.0)),
        2 => Some((0.0, -s, 0.0)),
        3 => Some((-s, 0.0, 0.0)),
        4 => Some((s, 0.0, 0.0)),
        5 => Some((s, s, 0.0)),
        6 => Some((s, -s, 0.0)),
        7 => Some((-s, -s, 0.0)),
        8 => Some((-s, s, 0.0)),
        13 => Some((0.0, 0.0, s)),
        14 => Some((0.0, 0.0, -s)),
        _ => None,
    };
    sim.advance(now);
    sim.focus_drive = 0.0;
    match (cmd, v) {
        (_, Some(v)) => sim.set_velocity(now, v, None),
        (11, _) => {
            sim.set_velocity(now, (0.0, 0.0, 0.0), None);
            sim.focus_drive = -s;
        }
        (12, _) => {
            sim.set_velocity(now, (0.0, 0.0, 0.0), None);
            sim.focus_drive = s;
        }
        _ => sim.set_velocity(now, (0.0, 0.0, 0.0), None),
    }
    (200, "ok".into())
}

async fn serve_ws_discovery(inner: Arc<Inner>, s: UdpSocket) {
    let mut buf = vec![0u8; 65535];
    loop {
        let Ok((n, from)) = s.recv_from(&mut buf).await else { continue };
        let text = String::from_utf8_lossy(&buf[..n]).to_string();
        if !text.contains("Probe") {
            continue;
        }
        inner.record("wsd", "Probe", from.to_string(), 0);
        let reply = format!(
            concat!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?><e:Envelope xmlns:e=\"http://www.w3.org/2003/05/soap-envelope\" ",
                "xmlns:d=\"http://schemas.xmlsoap.org/ws/2005/04/discovery\"><e:Body><d:ProbeMatches><d:ProbeMatch>",
                "<d:XAddrs>http://{}:{}/onvif/device_service</d:XAddrs></d:ProbeMatch></d:ProbeMatches></e:Body></e:Envelope>"
            ),
            inner.cfg.bind, inner.onvif_port
        );
        let _ = s.send_to(reply.as_bytes(), from).await;
    }
}
