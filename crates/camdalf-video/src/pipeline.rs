//! RTSP -> decodificador -> FrameSlot, con reconexión automática.
//!
//! Hilos: una tarea tokio recibe con retina y deja cada unidad de acceso en
//! una cola corta (`AuQueue`); un hilo dedicado decodifica en cuanto hay
//! una. Si el decodificador se atrasa, se descarta hasta el fotograma clave
//! más reciente en lugar de acumular retardo.

use crate::decoder::{probe_decoders, Codec, DecodeCaps, Decoder, HwPolicy};
use crate::sps::SpsPatcher;
use crate::stats::{VideoState, VideoStats};
use anyhow::{anyhow, bail, Context, Result};
use camdalf_core::{CameraProfile, FrameSlot, VideoFrame};
use futures::StreamExt;
use parking_lot::{Condvar, Mutex};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

/// Avisador para que la interfaz repinte en cuanto hay imagen nueva.
pub type Notify = Arc<dyn Fn() + Send + Sync>;

/// Unidades pendientes de decodificar antes de empezar a descartar.
const MAX_PENDING: usize = 3;
/// Sin datos durante este tiempo = conexión muerta.
const STALL_TIMEOUT: Duration = Duration::from_secs(5);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(8);

#[derive(Clone)]
pub struct VideoConfig {
    /// URL rtsp:// completa. Admite credenciales en la ruta (Xiongmai) o en
    /// la parte de usuario (se separan y se envían como credenciales).
    pub url: String,
    /// Credenciales para autenticación digest/basic (vacío = ninguna).
    pub username: String,
    pub password: String,
    pub udp: bool,
    pub hw: HwPolicy,
    /// Reescribir el SPS para que el decodificador no retenga imágenes.
    pub strip_reorder: bool,
}

impl std::fmt::Debug for VideoConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VideoConfig")
            .field("url", &redact_url(&self.url))
            .field("username", &self.username)
            .field("udp", &self.udp)
            .field("hw", &self.hw)
            .field("strip_reorder", &self.strip_reorder)
            .finish()
    }
}

/// Oculta contraseñas en URLs para los registros.
pub fn redact_url(url: &str) -> String {
    let mut s = url.to_string();
    if let Ok(mut u) = url::Url::parse(url) {
        if u.password().is_some() {
            let _ = u.set_password(Some("***"));
        }
        s = u.to_string();
    }
    // Xiongmai: ...&password=xxx&...
    if let Some(i) = s.find("password=") {
        let start = i + "password=".len();
        let end = s[start..].find(['&', '?', ';']).map_or(s.len(), |e| start + e);
        s.replace_range(start..end, "***");
    }
    s
}

impl VideoConfig {
    pub fn new(url: impl Into<String>) -> Self {
        VideoConfig {
            url: url.into(),
            username: String::new(),
            password: String::new(),
            udp: false,
            hw: HwPolicy::Auto,
            strip_reorder: true,
        }
    }

    /// Construye la configuración a partir del perfil y una URL o ruta.
    /// `url_or_path` puede ser la URL que devuelve ONVIF GetStreamUri, una
    /// URL manual o sólo la ruta ("/1/h264major", "user={user}&password={pass}&...").
    /// Se sustituyen {user} y {pass}.
    pub fn from_profile(p: &CameraProfile, url_or_path: &str) -> Self {
        let filled = url_or_path.replace("{user}", &p.user).replace("{pass}", &p.pass);
        let url = if filled.starts_with("rtsp://") || filled.starts_with("rtsps://") {
            filled
        } else {
            let port = if p.rtsp_port == 0 { 554 } else { p.rtsp_port };
            let path = filled.trim_start_matches('/');
            format!("rtsp://{}:{}/{}", p.host, port, path)
        };
        VideoConfig {
            url,
            username: p.user.clone(),
            password: p.pass.clone(),
            udp: p.rtsp_udp,
            ..VideoConfig::new("")
        }
    }

    /// URL manual del perfil según `use_main_stream` (None = pedirla por ONVIF).
    pub fn manual_path(p: &CameraProfile) -> Option<&str> {
        let s = if p.use_main_stream { &p.rtsp_main } else { &p.rtsp_sub };
        let s = s.trim();
        (!s.is_empty()).then_some(s)
    }
}

/// Separa usuario/contraseña de la URL (retina no las admite ahí).
pub(crate) fn split_credentials(cfg: &VideoConfig) -> Result<(url::Url, Option<retina::client::Credentials>)> {
    let mut url = url::Url::parse(cfg.url.trim()).with_context(|| format!("URL RTSP no válida: {}", redact_url(&cfg.url)))?;
    if url.scheme() != "rtsp" {
        bail!("sólo se admite rtsp:// (no {}://)", url.scheme());
    }
    let mut creds = None;
    if !url.username().is_empty() || url.password().is_some() {
        let dec = |s: &str| {
            url::form_urlencoded::parse(format!("x={s}").as_bytes())
                .next()
                .map(|(_, v)| v.into_owned())
                .unwrap_or_default()
        };
        // form_urlencoded convierte '+' en espacio; en userinfo '+' es literal.
        let user = dec(&url.username().replace('+', "%2B"));
        let pass = dec(&url.password().unwrap_or("").replace('+', "%2B"));
        creds = Some(retina::client::Credentials { username: user, password: pass });
        let _ = url.set_username("");
        let _ = url.set_password(None);
    }
    if creds.is_none() && !cfg.username.is_empty() {
        creds = Some(retina::client::Credentials {
            username: cfg.username.clone(),
            password: cfg.password.clone(),
        });
    }
    Ok((url, creds))
}

pub(crate) struct EncodedAu {
    pub data: Vec<u8>,
    pub codec: Codec,
    pub keyframe: bool,
    pub t_recv: Instant,
    pub session: u64,
    /// Se han visto marcas de tiempo no monótonas (B-frames) en esta sesión.
    pub reordered: bool,
}

#[derive(Default)]
struct QueueInner {
    items: VecDeque<EncodedAu>,
    waiting_key: bool,
    dropped: u64,
}

#[derive(Default)]
pub(crate) struct AuQueue {
    inner: Mutex<QueueInner>,
    cv: Condvar,
}

impl AuQueue {
    pub fn push(&self, au: EncodedAu) {
        let mut q = self.inner.lock();
        if q.waiting_key && !au.keyframe {
            q.dropped += 1;
            return;
        }
        if au.keyframe {
            q.waiting_key = false;
        }
        if q.items.len() >= MAX_PENDING {
            if au.keyframe {
                q.dropped += q.items.len() as u64;
                q.items.clear();
            } else if let Some(k) = q.items.iter().rposition(|a| a.keyframe) {
                q.dropped += k as u64;
                q.items.drain(..k);
            } else {
                q.dropped += q.items.len() as u64 + 1;
                q.items.clear();
                q.waiting_key = true;
                return;
            }
        }
        q.items.push_back(au);
        drop(q);
        self.cv.notify_one();
    }

    pub fn pop(&self, timeout: Duration) -> Option<EncodedAu> {
        let mut q = self.inner.lock();
        if q.items.is_empty() {
            self.cv.wait_for(&mut q, timeout);
        }
        q.items.pop_front()
    }

    /// Tras un error de decodificación: tirar lo pendiente hasta el próximo clave.
    pub fn require_keyframe(&self) {
        let mut q = self.inner.lock();
        let n = q.items.iter().position(|a| a.keyframe).unwrap_or(q.items.len());
        q.dropped += n as u64;
        q.items.drain(..n);
        if q.items.is_empty() {
            q.waiting_key = true;
        }
    }

    pub fn dropped(&self) -> u64 {
        self.inner.lock().dropped
    }

    pub fn wake(&self) {
        self.cv.notify_all();
    }
}

pub(crate) struct Shared {
    pub stats: Mutex<VideoStats>,
    pub stop: AtomicBool,
    pub queue: AuQueue,
}

/// Sondeo de decodificadores, una sola vez por proceso.
pub fn cached_caps() -> &'static DecodeCaps {
    static CAPS: OnceLock<DecodeCaps> = OnceLock::new();
    CAPS.get_or_init(probe_decoders)
}

/// Manejador de una sesión de vídeo. Todos sus métodos vuelven al instante.
pub struct VideoHandle {
    shared: Arc<Shared>,
    stop_tx: tokio::sync::watch::Sender<bool>,
}

impl VideoHandle {
    pub fn start(rt: &tokio::runtime::Handle, cfg: VideoConfig, slot: Arc<FrameSlot>, notify: Option<Notify>) -> VideoHandle {
        let shared = Arc::new(Shared {
            stats: Mutex::new(VideoStats {
                state: VideoState::Connecting,
                state_text: "Conectando…".into(),
                transport: if cfg.udp { "UDP" } else { "TCP" },
                outside_flatpak: !std::path::Path::new("/.flatpak-info").exists(),
                ..Default::default()
            }),
            stop: AtomicBool::new(false),
            queue: AuQueue::default(),
        });
        let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
        tracing::info!("vídeo: iniciando {:?}", cfg);

        let dec_shared = shared.clone();
        let dec_cfg = cfg.clone();
        let spawned = std::thread::Builder::new()
            .name("camdalf-decode".into())
            .spawn(move || decode_thread(dec_cfg, dec_shared, slot, notify));
        if let Err(e) = spawned {
            {
                let mut s = shared.stats.lock();
                s.state = VideoState::Error;
                s.state_text = format!("Error: no se pudo crear el hilo de decodificación: {e}");
            }
            return VideoHandle { shared, stop_tx };
        }
        rt.spawn(rtsp_loop(cfg, shared.clone(), stop_rx));
        VideoHandle { shared, stop_tx }
    }

    pub fn stats(&self) -> VideoStats {
        let mut s = self.shared.stats.lock().clone();
        s.frames_dropped = self.shared.queue.dropped();
        s
    }

    /// Para la sesión. No espera: la conexión se cierra en segundo plano.
    pub fn stop(&self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        let _ = self.stop_tx.send(true);
        self.shared.queue.wake();
    }

    pub fn is_stopped(&self) -> bool {
        self.shared.stop.load(Ordering::SeqCst)
    }
}

impl Drop for VideoHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

fn backoff(attempt: u32) -> Duration {
    // Primer reintento casi inmediato: la mayoría de cortes son puntuales.
    const STEPS: [u64; 6] = [150, 500, 1000, 2000, 3000, 5000];
    Duration::from_millis(STEPS[(attempt as usize).min(STEPS.len() - 1)])
}

async fn rtsp_loop(cfg: VideoConfig, shared: Arc<Shared>, mut stop_rx: tokio::sync::watch::Receiver<bool>) {
    let group = Arc::new(retina::client::SessionGroup::default());
    let mut attempt = 0u32;
    let mut session_id = 0u64;
    loop {
        if shared.stop.load(Ordering::SeqCst) {
            break;
        }
        session_id += 1;
        {
            let mut s = shared.stats.lock();
            if attempt == 0 {
                s.state = VideoState::Connecting;
                s.state_text = "Conectando…".into();
            }
        }
        let started = Instant::now();
        let mut got_frames = false;
        let res = tokio::select! {
            r = run_session(&cfg, &shared, &group, session_id, &mut got_frames) => r,
            _ = stop_rx.wait_for(|v| *v) => Ok(SessionEnd::Stopped),
        };
        if shared.stop.load(Ordering::SeqCst) {
            break;
        }
        let fatal = matches!(res, Ok(SessionEnd::Fatal(_)));
        let err_text = match &res {
            Ok(SessionEnd::Stopped) => break,
            Ok(SessionEnd::Eof) => "la cámara cerró el stream".to_string(),
            Ok(SessionEnd::Fatal(m)) => m.clone(),
            Err(e) => spanish_error(e),
        };
        tracing::warn!("vídeo: sesión terminada: {err_text}");
        if got_frames && started.elapsed() > Duration::from_secs(10) {
            attempt = 0;
        }
        let wait = if fatal { Duration::from_secs(10) } else { backoff(attempt) };
        {
            let mut s = shared.stats.lock();
            s.last_error = Some(err_text.clone());
            s.reconnects += 1;
            if fatal {
                s.state = VideoState::Error;
                s.state_text = format!("Error: {err_text}");
            } else {
                s.state = VideoState::Reconnecting { attempt: attempt + 1, in_ms: wait.as_millis() as u64 };
                s.state_text = format!("Reconectando (intento {}): {err_text}", attempt + 1);
            }
        }
        attempt += 1;
        tokio::select! {
            _ = tokio::time::sleep(wait) => {}
            _ = stop_rx.wait_for(|v| *v) => break,
        }
    }
    let mut s = shared.stats.lock();
    s.state = VideoState::Stopped;
    s.state_text = "Detenido".into();
}

enum SessionEnd {
    Stopped,
    Eof,
    Fatal(String),
}

fn spanish_error(e: &anyhow::Error) -> String {
    // retina añade líneas con detalles de la conexión: para el operador basta la primera.
    let full = format!("{e:#}");
    let t = full.lines().next().unwrap_or("").trim().to_string();
    let l = t.to_lowercase();
    if l.contains("401") || l.contains("unauthorized") {
        format!("usuario o contraseña RTSP incorrectos ({t})")
    } else if l.contains("connection refused") {
        format!("conexión rechazada: ¿puerto RTSP correcto? ({t})")
    } else if l.contains("timed out") || l.contains("tiempo") {
        format!("sin respuesta de la cámara ({t})")
    } else if l.contains("404") || l.contains("not found") {
        format!("ruta RTSP no encontrada ({t})")
    } else {
        t
    }
}

async fn run_session(
    cfg: &VideoConfig,
    shared: &Arc<Shared>,
    group: &Arc<retina::client::SessionGroup>,
    session_id: u64,
    got_frames: &mut bool,
) -> Result<SessionEnd> {
    use retina::client::{PlayOptions, Session, SessionOptions, SetupOptions, Transport};
    use retina::codec::{CodecItem, FrameFormat};

    let (url, creds) = split_credentials(cfg)?;
    // Algunas cámaras (Xiongmai) limitan las sesiones: esperar a que se cierre la anterior.
    let _ = tokio::time::timeout(Duration::from_secs(2), group.await_teardown()).await;
    let opts = SessionOptions::default()
        .creds(creds)
        .session_group(group.clone())
        .user_agent("Camdalf 3".into());
    let mut session = tokio::time::timeout(CONNECT_TIMEOUT, Session::describe(url, opts))
        .await
        .map_err(|_| anyhow!("tiempo agotado en DESCRIBE"))??;

    let mut found = None;
    for (i, s) in session.streams().iter().enumerate() {
        if s.media() != "video" {
            continue;
        }
        match s.encoding_name() {
            "h264" => found = Some((i, Codec::H264)),
            "h265" => found = Some((i, Codec::H265)),
            other => tracing::info!("vídeo: se ignora el stream {other}"),
        }
        if found.is_some() {
            break;
        }
    }
    let Some((idx, codec)) = found else {
        let names: Vec<_> = session.streams().iter().map(|s| format!("{}/{}", s.media(), s.encoding_name())).collect();
        return Ok(SessionEnd::Fatal(format!("la cámara no ofrece H.264 ni H.265 ({})", names.join(", "))));
    };
    {
        let caps = tokio::task::spawn_blocking(cached_caps).await.map_err(|e| anyhow!("sondeo: {e}"))?;
        let mut s = shared.stats.lock();
        s.codec = Some(codec);
        if caps.best(codec).is_none() || (cfg.hw == HwPolicy::Require && caps.best(codec) != Some(crate::DecoderKind::Vaapi)) {
            s.codec_unavailable = true;
            drop(s);
            return Ok(SessionEnd::Fatal(format!("no hay decodificador {} en este sistema", codec.name())));
        }
        s.codec_unavailable = false;
    }
    let transport = if cfg.udp {
        Transport::Udp(Default::default())
    } else {
        Transport::Tcp(Default::default())
    };
    tokio::time::timeout(
        CONNECT_TIMEOUT,
        session.setup(idx, SetupOptions::default().transport(transport).frame_format(FrameFormat::SIMPLE)),
    )
    .await
    .map_err(|_| anyhow!("tiempo agotado en SETUP"))??;
    let mut playing = tokio::time::timeout(CONNECT_TIMEOUT, session.play(PlayOptions::default()))
        .await
        .map_err(|_| anyhow!("tiempo agotado en PLAY"))??
        .demuxed()?;

    let mut net = NetStats::new();
    let mut prev_ts: Option<i64> = None;
    let mut reordered = false;
    let mut last_key: Option<(i64, u64)> = None;
    loop {
        let item = match tokio::time::timeout(STALL_TIMEOUT, playing.next()).await {
            Err(_) => bail!("{} s sin recibir vídeo", STALL_TIMEOUT.as_secs()),
            Ok(None) => return Ok(SessionEnd::Eof),
            Ok(Some(Err(e))) => return Err(e.into()),
            Ok(Some(Ok(i))) => i,
        };
        let CodecItem::VideoFrame(f) = item else { continue };
        let t_recv = f.end_ctx().received();
        let ts = f.timestamp();
        let pts = ts.timestamp();
        if let Some(p) = prev_ts {
            if pts < p && !reordered {
                reordered = true;
                tracing::warn!("vídeo: marcas RTP no monótonas: la cámara usa B-frames");
            }
        }
        prev_ts = Some(pts);
        let keyframe = f.is_random_access_point();
        net.frames += 1;
        net.lost += f.loss() as u64;
        net.bytes += f.data().len() as u64;
        if keyframe {
            if let Some((kts, kframe)) = last_key {
                net.key_frames = Some((net.frames_total() - kframe) as u32);
                net.key_secs = Some((pts - kts) as f32 / ts.clock_rate().get() as f32);
            }
            last_key = Some((pts, net.frames_total()));
        }
        if !*got_frames {
            *got_frames = true;
            let mut s = shared.stats.lock();
            s.state = VideoState::Playing;
            s.state_text = "Reproduciendo".into();
            s.last_error = None;
            if let Some(retina::codec::ParametersRef::Video(v)) = playing.streams()[idx].parameters() {
                let (w, h) = v.pixel_dimensions();
                s.width = w;
                s.height = h;
            }
        }
        shared.queue.push(EncodedAu {
            data: f.into_data(),
            codec,
            keyframe,
            t_recv,
            session: session_id,
            reordered,
        });
        net.maybe_flush(shared, reordered);
    }
}

struct NetStats {
    window_start: Instant,
    frames: u64,
    bytes: u64,
    lost: u64,
    total_before_window: u64,
    lost_total: u64,
    key_frames: Option<u32>,
    key_secs: Option<f32>,
}

impl NetStats {
    fn new() -> Self {
        NetStats {
            window_start: Instant::now(),
            frames: 0,
            bytes: 0,
            lost: 0,
            total_before_window: 0,
            lost_total: 0,
            key_frames: None,
            key_secs: None,
        }
    }
    fn frames_total(&self) -> u64 {
        self.total_before_window + self.frames
    }
    fn maybe_flush(&mut self, shared: &Shared, reordered: bool) {
        let el = self.window_start.elapsed();
        if el < Duration::from_millis(1000) {
            return;
        }
        let secs = el.as_secs_f32();
        self.lost_total += self.lost;
        {
            let mut s = shared.stats.lock();
            s.fps = self.frames as f32 / secs;
            s.bitrate_kbps = self.bytes as f32 * 8.0 / 1000.0 / secs;
            s.frames_received += self.frames;
            s.frames_lost = self.lost_total;
            s.keyframe_interval_frames = self.key_frames;
            s.keyframe_interval_secs = self.key_secs;
            s.b_frames = reordered;
        }
        self.total_before_window += self.frames;
        self.frames = 0;
        self.bytes = 0;
        self.lost = 0;
        self.window_start = Instant::now();
    }
}

struct DecWindow {
    start: Instant,
    n: u32,
    lat_sum: f64,
    lat_max: f64,
    dec_sum: f64,
}

impl DecWindow {
    fn new() -> Self {
        DecWindow { start: Instant::now(), n: 0, lat_sum: 0.0, lat_max: 0.0, dec_sum: 0.0 }
    }
}

fn decode_thread(cfg: VideoConfig, shared: Arc<Shared>, slot: Arc<FrameSlot>, notify: Option<Notify>) {
    let mut dec: Option<Decoder> = None;
    let mut cur_session = 0u64;
    let mut patcher = SpsPatcher::default();
    let mut seq = 0u64;
    let mut tag = 0i64;
    let mut pending: VecDeque<(i64, Instant)> = VecDeque::with_capacity(32);
    let mut recent: VecDeque<Arc<VideoFrame>> = VecDeque::with_capacity(6);
    let mut win = DecWindow::new();
    let mut decoded_total = 0u64;
    let mut patch_enabled = cfg.strip_reorder;

    while !shared.stop.load(Ordering::SeqCst) {
        let Some(au) = shared.queue.pop(Duration::from_millis(200)) else {
            continue;
        };
        let new_session = au.session != cur_session;
        let codec_changed = dec.as_ref().is_some_and(|d| d.codec() != au.codec);
        // Con B-frames reales no se puede quitar la reordenación: decodificador limpio sin parche.
        let unpatch = patch_enabled && au.reordered;
        if unpatch {
            patch_enabled = false;
        }
        if new_session || codec_changed || unpatch || dec.is_none() {
            cur_session = au.session;
            pending.clear();
            if !au.keyframe {
                // Sin clave no hay nada decodificable.
                shared.queue.require_keyframe();
                continue;
            }
            if let (Some(d), false) = (dec.as_mut(), codec_changed || unpatch) {
                d.flush();
            }
            if dec.is_none() || codec_changed || unpatch {
                dec = None;
                match Decoder::new(au.codec, cfg.hw) {
                    Ok(d) => {
                        let mut s = shared.stats.lock();
                        s.decoder_name = d.decoder_name().to_string();
                        tracing::info!("vídeo: decodificador {} (VAAPI intentado: {})", d.decoder_name(), d.hw_attempted());
                        dec = Some(d);
                    }
                    Err(e) => {
                        tracing::error!("vídeo: no se pudo abrir el decodificador: {e:#}");
                        let mut s = shared.stats.lock();
                        s.codec_unavailable = true;
                        s.last_error = Some(format!("{e:#}"));
                        drop(s);
                        shared.queue.require_keyframe();
                        std::thread::sleep(Duration::from_millis(500));
                        continue;
                    }
                }
            }
        }
        let Some(d) = dec.as_mut() else { continue };

        // Recuperar búferes de fotogramas que ya nadie usa.
        while let Some(front) = recent.front() {
            if Arc::strong_count(front) != 1 {
                break;
            }
            if let Some(f) = recent.pop_front().and_then(|a| Arc::try_unwrap(a).ok()) {
                d.recycle(f.y);
                d.recycle(f.uv);
            }
        }
        if recent.len() >= 6 {
            recent.pop_front();
        }

        tag += 1;
        if pending.len() >= 32 {
            pending.pop_front();
        }
        pending.push_back((tag, au.t_recv));
        let patched = if patch_enabled { patcher.patch(au.codec, &au.data) } else { None };
        let data = patched.as_deref().unwrap_or(&au.data);
        let mut out = Vec::with_capacity(1);
        if let Err(e) = d.decode(data, tag, &mut |p| out.push(p)) {
            tracing::debug!("vídeo: error decodificando: {e:#}");
            shared.queue.require_keyframe();
        }
        let timing = d.timing;
        let reorder = d.reorder_delay();
        for p in out {
            let t_recv = pending
                .iter()
                .find(|(t, _)| *t == p.tag)
                .map(|(_, r)| *r)
                .unwrap_or(au.t_recv);
            pending.retain(|(t, _)| *t > p.tag);
            seq += 1;
            let now = Instant::now();
            let frame = Arc::new(VideoFrame {
                width: p.width,
                height: p.height,
                y: p.y,
                y_stride: p.y_stride,
                uv: p.uv,
                uv_stride: p.uv_stride,
                full_range: p.full_range,
                bt709: p.bt709,
                seq,
                t_recv,
                t_decoded: now,
            });
            slot.publish(frame.clone());
            if let Some(n) = &notify {
                n();
            }
            recent.push_back(frame);
            decoded_total += 1;
            let lat = now.duration_since(t_recv).as_secs_f64() * 1e3;
            win.n += 1;
            win.lat_sum += lat;
            win.lat_max = win.lat_max.max(lat);
            win.dec_sum += (timing.decode_us + timing.download_us) as f64 / 1e3;
            if win.start.elapsed() >= Duration::from_millis(1000) || decoded_total == 1 {
                let mut s = shared.stats.lock();
                s.recv_to_decoded_avg_ms = (win.lat_sum / win.n as f64) as f32;
                s.recv_to_decoded_max_ms = win.lat_max as f32;
                s.decode_avg_ms = (win.dec_sum / win.n as f64) as f32;
                s.frames_decoded = decoded_total;
                s.decoder = Some(p.kind);
                s.source_bits = p.src_bits;
                s.width = p.width;
                s.height = p.height;
                s.decoder_reorder_delay = reorder;
                s.declared_reorder = patcher.declared_reorder;
                s.sps_patched = patch_enabled && patcher.declared_reorder.unwrap_or(0) > 0;
                drop(s);
                win = DecWindow::new();
            }
        }
    }
    tracing::debug!("vídeo: hilo de decodificación terminado");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn au(key: bool) -> EncodedAu {
        EncodedAu {
            data: vec![],
            codec: Codec::H264,
            keyframe: key,
            t_recv: Instant::now(),
            session: 1,
            reordered: false,
        }
    }

    #[test]
    fn queue_drops_to_newest_keyframe() {
        let q = AuQueue::default();
        q.push(au(true));
        q.push(au(false));
        q.push(au(true));
        // Lleno (3): llega un P -> se descarta hasta el clave más reciente.
        q.push(au(false));
        let first = q.pop(Duration::ZERO).unwrap();
        assert!(first.keyframe);
        assert_eq!(q.dropped(), 2);
    }

    #[test]
    fn queue_waits_for_keyframe_when_no_key_pending() {
        let q = AuQueue::default();
        for _ in 0..3 {
            q.push(au(false));
        }
        q.push(au(false)); // desborda sin clave: todo fuera
        assert!(q.pop(Duration::ZERO).is_none());
        q.push(au(false));
        assert!(q.pop(Duration::ZERO).is_none());
        q.push(au(true));
        assert!(q.pop(Duration::ZERO).unwrap().keyframe);
        assert_eq!(q.dropped(), 5);
    }

    #[test]
    fn credentials_from_url_and_profile() {
        let mut c = VideoConfig::new("rtsp://adm%40in:p%2Bss+w@10.0.0.2:554/1/h264major");
        let (u, cr) = split_credentials(&c).unwrap();
        assert_eq!(u.as_str(), "rtsp://10.0.0.2:554/1/h264major");
        let cr = cr.unwrap();
        assert_eq!(cr.username, "adm@in");
        assert_eq!(cr.password, "p+ss+w");

        c.url = "rtsp://10.0.0.3:554/user=admin&password=x&channel=1&stream=0.sdp?real_stream".into();
        c.username = "admin".into();
        c.password = "x".into();
        let (u, cr) = split_credentials(&c).unwrap();
        assert_eq!(u.as_str(), c.url);
        assert_eq!(cr.unwrap().username, "admin");
    }

    #[test]
    fn from_profile_builds_urls() {
        let p = CameraProfile {
            host: "10.0.0.3".into(),
            rtsp_port: 554,
            user: "admin".into(),
            pass: "pw".into(),
            ..Default::default()
        };
        let c = VideoConfig::from_profile(&p, "user={user}&password={pass}&channel=1&stream=0.sdp?real_stream");
        assert_eq!(c.url, "rtsp://10.0.0.3:554/user=admin&password=pw&channel=1&stream=0.sdp?real_stream");
        assert!(!format!("{c:?}").contains("pw"));
        let c = VideoConfig::from_profile(&p, "rtsp://10.0.0.3:554/1/h264major");
        assert_eq!(c.url, "rtsp://10.0.0.3:554/1/h264major");
    }

    #[test]
    fn redacts_passwords() {
        assert_eq!(
            redact_url("rtsp://h/user=a&password=secret&channel=1"),
            "rtsp://h/user=a&password=***&channel=1"
        );
        assert!(!redact_url("rtsp://a:secret@h/x").contains("secret"));
    }
}
