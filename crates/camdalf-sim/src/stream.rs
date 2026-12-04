//! Fotogramas renderizados → tubería rawvideo → ffmpeg (H.264 de baja latencia)
//! → RTSP en un mediamtx local. Un hilo supervisor relanza ffmpeg/mediamtx si
//! mueren y permite "cortar" el stream un rato para probar la reconexión.

use crate::barcode;
use crate::scene::{LensState, Renderer, SceneParams, Texture};
use crate::source::StateSource;
use anyhow::{bail, Context, Result};
use parking_lot::Mutex;
use serde::Serialize;
use std::collections::VecDeque;
use std::io::Write;
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use tracing::{info, warn};

#[derive(Debug, Clone)]
pub struct StreamConfig {
    pub width: usize,
    pub height: usize,
    pub fps: u32,
    /// libopenh264 (Fedora), libx264 (runtime Flatpak), h264_vaapi.
    pub encoder: String,
    pub bitrate_kbps: u32,
    pub ffmpeg: String,
    /// None = publicar en un servidor RTSP que ya está escuchando.
    pub mediamtx: Option<PathBuf>,
    pub bind: String,
    pub rtsp_port: u16,
    pub path: String,
    /// Segunda ruta servida como reenvío de la principal (la GUI pide "sub" por defecto).
    pub sub_path: Option<String>,
    pub work_dir: PathBuf,
}

impl Default for StreamConfig {
    fn default() -> Self {
        let base = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
        StreamConfig {
            width: 1280,
            height: 720,
            fps: 30,
            encoder: "libopenh264".into(),
            bitrate_kbps: 6000,
            ffmpeg: "ffmpeg".into(),
            mediamtx: default_mediamtx(),
            bind: "127.0.0.1".into(),
            rtsp_port: 8554,
            path: "main".into(),
            sub_path: Some("sub".into()),
            work_dir: base.join(format!("camdalf-sim-{}", std::process::id())),
        }
    }
}

/// $CAMDALF_MEDIAMTX o `mediamtx` en el PATH.
pub fn default_mediamtx() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("CAMDALF_MEDIAMTX") {
        return Some(PathBuf::from(p));
    }
    if let Some(path) = std::env::var_os("PATH") {
        for d in std::env::split_paths(&path) {
            let c = d.join("mediamtx");
            if c.is_file() {
                return Some(c);
            }
        }
    }
    None
}

impl StreamConfig {
    pub fn url(&self) -> String {
        format!("rtsp://{}:{}/{}", self.bind, self.rtsp_port, self.path)
    }
    pub fn sub_url(&self) -> Option<String> {
        self.sub_path.as_ref().map(|s| format!("rtsp://{}:{}/{}", self.bind, self.rtsp_port, s))
    }
}

#[derive(Debug, Clone, Copy, Serialize)]
pub struct RenderRecord {
    pub frame: u64,
    #[serde(skip)]
    pub at: Instant,
    /// Valor del código de barras (µs desde la época Unix).
    pub ts_us: u64,
    pub lens: LensState,
    pub render_ms: f32,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct StreamStats {
    pub frames: u64,
    /// Fotogramas que salieron tarde (render o tubería más lentos que el periodo).
    pub late_frames: u64,
    pub ffmpeg_starts: u64,
    pub mediamtx_starts: u64,
    pub render_ms_avg: f32,
    pub write_ms_avg: f32,
    pub publishing: bool,
    pub last_error: Option<String>,
}

struct Shared {
    cfg: StreamConfig,
    stop: AtomicBool,
    kill: Mutex<Option<Duration>>,
    stats: Mutex<StreamStats>,
    log: Mutex<VecDeque<RenderRecord>>,
}

pub struct Stream {
    sh: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

const LOG_CAP: usize = 4096;

impl Stream {
    pub fn start(cfg: StreamConfig, scene: SceneParams, tex: Arc<Texture>, source: Arc<StateSource>) -> Result<Stream> {
        if !cfg.width.is_multiple_of(64) || !cfg.height.is_multiple_of(2) {
            bail!("el ancho debe ser múltiplo de 64 (código de tiempo) y el alto par: {}x{}", cfg.width, cfg.height);
        }
        std::fs::create_dir_all(&cfg.work_dir).with_context(|| format!("creando {}", cfg.work_dir.display()))?;
        let sh = Arc::new(Shared {
            cfg,
            stop: AtomicBool::new(false),
            kill: Mutex::new(None),
            stats: Mutex::new(StreamStats::default()),
            log: Mutex::new(VecDeque::with_capacity(LOG_CAP)),
        });
        let s2 = sh.clone();
        let thread = std::thread::Builder::new()
            .name("camdalf-sim-stream".into())
            .spawn(move || supervisor(s2, scene, tex, source))?;
        Ok(Stream { sh, thread: Some(thread) })
    }

    pub fn config(&self) -> &StreamConfig {
        &self.sh.cfg
    }

    /// Mata ffmpeg y mediamtx y no los relanza hasta pasado `downtime`.
    pub fn kill(&self, downtime: Duration) {
        *self.sh.kill.lock() = Some(downtime);
    }

    pub fn stats(&self) -> StreamStats {
        self.sh.stats.lock().clone()
    }

    /// Registros de render posteriores a `since`.
    pub fn render_log(&self, since: Instant) -> Vec<RenderRecord> {
        self.sh.log.lock().iter().filter(|r| r.at >= since).copied().collect()
    }

    pub fn find_render(&self, ts_us: u64) -> Option<RenderRecord> {
        self.sh.log.lock().iter().rev().find(|r| r.ts_us == ts_us).copied()
    }

    /// Espera a que ffmpeg esté publicando (o falla con el último error).
    pub fn wait_publishing(&self, timeout: Duration) -> Result<()> {
        let end = Instant::now() + timeout;
        while Instant::now() < end {
            if self.sh.stats.lock().publishing {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        bail!("el stream no arrancó: {}", self.sh.stats.lock().last_error.clone().unwrap_or_else(|| "sin error".into()))
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        self.sh.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

struct Proc(Child);

impl Proc {
    fn alive(&mut self) -> bool {
        matches!(self.0.try_wait(), Ok(None))
    }
}

impl Drop for Proc {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Si este hilo muere (o el proceso cae), el hijo recibe SIGKILL.
fn die_with_parent(cmd: &mut Command) {
    use std::os::unix::process::CommandExt;
    // SAFETY: prctl es async-signal-safe y no toca memoria del proceso padre.
    unsafe {
        cmd.pre_exec(|| {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
            Ok(())
        });
    }
}

fn log_file(sh: &Shared, name: &str) -> Stdio {
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(sh.cfg.work_dir.join(name))
        .map(Stdio::from)
        .unwrap_or_else(|_| Stdio::null())
}

fn rtsp_addr(cfg: &StreamConfig) -> Option<SocketAddr> {
    (cfg.bind.as_str(), cfg.rtsp_port).to_socket_addrs().ok()?.next()
}

fn port_open(addr: SocketAddr) -> bool {
    TcpStream::connect_timeout(&addr, Duration::from_millis(100)).is_ok()
}

fn spawn_mediamtx(sh: &Shared, bin: &PathBuf) -> Result<Proc> {
    let c = &sh.cfg;
    let addr = rtsp_addr(c).context("dirección RTSP no válida")?;
    if port_open(addr) {
        bail!("el puerto RTSP {} ya está ocupado (¿otro camdalf-sim o mediamtx?)", c.rtsp_port);
    }
    let mut paths = format!("  {}:\n", c.path);
    if let Some(sub) = &c.sub_path {
        paths += &format!("  {sub}:\n    source: rtsp://{}:{}/{}\n    sourceOnDemand: yes\n", c.bind, c.rtsp_port, c.path);
    }
    let conf = c.work_dir.join("mediamtx.yml");
    std::fs::write(
        &conf,
        format!(
            "logLevel: warn\nrtsp: yes\nrtspAddress: {bind}:{p}\nrtspTransports: [tcp, udp]\nrtpAddress: {bind}:{rtp}\nrtcpAddress: {bind}:{rtcp}\n\
             rtmp: no\nhls: no\nwebrtc: no\nsrt: no\nmoq: no\napi: no\nmetrics: no\npprof: no\nplayback: no\n\
             paths:\n{paths}",
            bind = c.bind,
            p = c.rtsp_port,
            // RTP en puerto par y RTCP en el siguiente (lo exige mediamtx).
            rtp = c.rtsp_port.wrapping_add(1000) & !1,
            rtcp = (c.rtsp_port.wrapping_add(1000) & !1) + 1,
        ),
    )?;
    let mut cmd = Command::new(bin);
    cmd.arg(&conf).current_dir(&c.work_dir).stdin(Stdio::null()).stdout(log_file(sh, "mediamtx.log")).stderr(log_file(sh, "mediamtx.log"));
    die_with_parent(&mut cmd);
    let mut p = Proc(cmd.spawn().with_context(|| format!("lanzando {}", bin.display()))?);
    let end = Instant::now() + Duration::from_secs(5);
    while Instant::now() < end {
        if !p.alive() {
            bail!("mediamtx terminó al arrancar (ver {})", c.work_dir.join("mediamtx.log").display());
        }
        if port_open(addr) {
            sh.stats.lock().mediamtx_starts += 1;
            return Ok(p);
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    bail!("mediamtx no abrió el puerto {}", c.rtsp_port)
}

fn spawn_ffmpeg(sh: &Shared) -> Result<Proc> {
    let c = &sh.cfg;
    let gop = c.fps.to_string();
    let br = format!("{}k", c.bitrate_kbps);
    let mut pre: Vec<String> = vec![];
    let mut post: Vec<String> = vec!["-c:v".into(), c.encoder.clone()];
    let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
    match c.encoder.as_str() {
        "libx264" => post.extend(s(&["-preset", "ultrafast", "-tune", "zerolatency", "-bf", "0", "-g", &gop, "-b:v", &br])),
        "libopenh264" => post.extend(s(&["-g", &gop, "-b:v", &br])),
        "h264_vaapi" => {
            pre.extend(s(&["-vaapi_device", "/dev/dri/renderD128"]));
            post.extend(s(&["-vf", "format=nv12,hwupload", "-bf", "0", "-g", &gop, "-b:v", &br, "-async_depth", "1"]));
        }
        _ => post.extend(s(&["-bf", "0", "-g", &gop, "-b:v", &br])),
    }
    let size = format!("{}x{}", c.width, c.height);
    let mut cmd = Command::new(&c.ffmpeg);
    cmd.args(["-hide_banner", "-loglevel", "error", "-fflags", "nobuffer", "-flags", "low_delay"])
        .args(&pre)
        .args(["-f", "rawvideo", "-pix_fmt", "yuv420p", "-s", &size, "-r", &c.fps.to_string(), "-i", "-"])
        .args(&post)
        .args(["-f", "rtsp", "-rtsp_transport", "tcp", &c.url()])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(log_file(sh, "ffmpeg.log"));
    die_with_parent(&mut cmd);
    let p = cmd.spawn().with_context(|| format!("lanzando {}", c.ffmpeg))?;
    sh.stats.lock().ffmpeg_starts += 1;
    Ok(Proc(p))
}

fn supervisor(sh: Arc<Shared>, scene: SceneParams, tex: Arc<Texture>, source: Arc<StateSource>) {
    let c = sh.cfg.clone();
    let mut renderer = Renderer::new(tex, scene, c.width, c.height);
    let mut buf = vec![0u8; renderer.frame_len()];
    let mut mtx: Option<Proc> = None;
    let mut down_until: Option<Instant> = None;
    let mut frame_no = 0u64;
    let set_err = |e: String| {
        warn!("stream simulado: {e}");
        let mut st = sh.stats.lock();
        st.last_error = Some(e);
        st.publishing = false;
    };
    while !sh.stop.load(Ordering::SeqCst) {
        if let Some(t) = down_until {
            if Instant::now() < t {
                std::thread::sleep(Duration::from_millis(20));
                continue;
            }
            down_until = None;
            info!("stream simulado: vuelve a publicar");
        }
        if let Some(bin) = &c.mediamtx {
            if !mtx.as_mut().is_some_and(|p| p.alive()) {
                mtx = None;
                match spawn_mediamtx(&sh, bin) {
                    Ok(p) => mtx = Some(p),
                    Err(e) => {
                        set_err(format!("{e:#}"));
                        std::thread::sleep(Duration::from_millis(500));
                        continue;
                    }
                }
            }
        }
        let mut ff = match spawn_ffmpeg(&sh) {
            Ok(p) => p,
            Err(e) => {
                set_err(format!("{e:#}"));
                std::thread::sleep(Duration::from_millis(500));
                continue;
            }
        };
        let Some(mut stdin) = ff.0.stdin.take() else {
            set_err("ffmpeg sin stdin".into());
            continue;
        };
        let period = Duration::from_secs_f64(1.0 / c.fps.max(1) as f64);
        let mut next = Instant::now();
        let started = Instant::now();
        let reason: String = loop {
            if sh.stop.load(Ordering::SeqCst) {
                break "parada".into();
            }
            if let Some(d) = sh.kill.lock().take() {
                down_until = Some(Instant::now() + d);
                drop(mtx.take());
                break format!("corte simulado de {} ms", d.as_millis());
            }
            let now = Instant::now();
            if now < next {
                std::thread::sleep(next - now);
            } else if now > next + period {
                // Ir atrasado: saltar, nunca recuperar a ráfagas (eso sería cola).
                sh.stats.lock().late_frames += 1;
                next = now;
            }
            let at = Instant::now();
            let ts = barcode::now_us();
            let lens = source.read(at);
            renderer.render(&lens, &mut buf);
            barcode::draw(&mut buf[..c.width * c.height], c.width, ts);
            let render_ms = at.elapsed().as_secs_f32() * 1e3;
            let tw = Instant::now();
            if let Err(e) = stdin.write_all(&buf) {
                break format!("ffmpeg dejó de leer: {e}");
            }
            let write_ms = tw.elapsed().as_secs_f32() * 1e3;
            frame_no += 1;
            {
                let mut lg = sh.log.lock();
                if lg.len() >= LOG_CAP {
                    lg.pop_front();
                }
                lg.push_back(RenderRecord { frame: frame_no, at, ts_us: ts, lens, render_ms });
            }
            {
                let mut st = sh.stats.lock();
                st.frames += 1;
                st.render_ms_avg = if st.frames == 1 { render_ms } else { st.render_ms_avg * 0.95 + render_ms * 0.05 };
                st.write_ms_avg = if st.frames == 1 { write_ms } else { st.write_ms_avg * 0.95 + write_ms * 0.05 };
                // ffmpeg tarda un poco en conectar con el servidor; antes no hay nada que ver.
                if !st.publishing && started.elapsed() > Duration::from_millis(300) && ff.alive() {
                    st.publishing = true;
                }
            }
            next += period;
        };
        drop(stdin);
        drop(ff);
        sh.stats.lock().publishing = false;
        if !sh.stop.load(Ordering::SeqCst) && down_until.is_none() {
            set_err(reason);
            std::thread::sleep(Duration::from_millis(300));
        } else {
            info!("stream simulado: {reason}");
        }
    }
}
