//! La cámara simulada completa: simulador PTZ/foco (ONVIF + DVRIP + /form)
//! en este proceso y vídeo real renderizado a partir de su estado.

use crate::scene::{LensState, SceneParams, Texture};
use crate::source::{copy_physics, HttpPoll, Src, StateSource};
use crate::stream::{RenderRecord, Stream, StreamConfig, StreamStats};
use anyhow::{bail, Result};
use camdalf_ptz::mock::sim::Sim;
use camdalf_ptz::mock::{LogEntry, MockCamera, MockConfig};
use parking_lot::Mutex;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::info;

#[derive(Debug, Clone)]
pub struct SimConfig {
    pub mock: MockConfig,
    /// None = simulador en este proceso; Some("127.0.0.1:8899") = sondear GET /state de un camdalf-mock externo.
    pub attach: Option<String>,
    pub stream: StreamConfig,
    pub scene: SceneParams,
    /// Retardo extra de la "cámara" (ISP/codificador interno/arranque del motor):
    /// el vídeo muestra el estado de hace este tiempo.
    pub camera_delay: Duration,
    pub seed: u64,
}

impl Default for SimConfig {
    fn default() -> Self {
        SimConfig {
            mock: MockConfig { stale_xaddr: false, ..MockConfig::default() },
            attach: None,
            stream: StreamConfig::default(),
            scene: SceneParams::default(),
            camera_delay: Duration::ZERO,
            seed: 0xCA3DA1F,
        }
    }
}

struct Ports {
    onvif: Option<SocketAddr>,
    dvrip: Option<SocketAddr>,
    /// Instant correspondiente a t_ms = 0 del registro del simulador actual.
    epoch: Option<Instant>,
}

pub struct SimCamera {
    source: Arc<StateSource>,
    stream: Stream,
    mock_cfg: Mutex<MockConfig>,
    ports: Mutex<Ports>,
}

fn epoch_of(m: &MockCamera) -> Option<Instant> {
    let ms = m.now_ms();
    Instant::now().checked_sub(Duration::from_secs_f64(ms / 1000.0))
}

impl SimCamera {
    pub async fn start(cfg: SimConfig) -> Result<SimCamera> {
        let (src, ports) = match &cfg.attach {
            Some(base) => (Src::Http(HttpPoll::start(base, Duration::from_millis(4))), Ports { onvif: None, dvrip: None, epoch: None }),
            None => {
                let m = MockCamera::start(cfg.mock.clone()).await?;
                let ports = Ports { onvif: Some(m.onvif_addr), dvrip: m.dvrip_addr, epoch: epoch_of(&m) };
                (Src::Mock(Arc::new(m)), ports)
            }
        };
        let source = StateSource::new(src, cfg.camera_delay);
        let seed = cfg.seed;
        let tex = tokio::task::spawn_blocking(move || Texture::generate(seed)).await?;
        let stream = Stream::start(cfg.stream.clone(), cfg.scene.clone(), tex, source.clone())?;
        Ok(SimCamera { source, stream, mock_cfg: Mutex::new(cfg.mock), ports: Mutex::new(ports) })
    }

    pub fn onvif_addr(&self) -> Option<SocketAddr> {
        self.ports.lock().onvif
    }

    pub fn dvrip_addr(&self) -> Option<SocketAddr> {
        self.ports.lock().dvrip
    }

    pub fn rtsp_url(&self) -> String {
        self.stream.config().url()
    }

    pub fn rtsp_sub_url(&self) -> Option<String> {
        self.stream.config().sub_url()
    }

    pub fn stream_config(&self) -> &StreamConfig {
        self.stream.config()
    }

    /// Estado actual (sin el retardo de cámara).
    pub fn lens(&self) -> LensState {
        self.source.read(Instant::now())
    }

    /// Acceso directo a la física simulada (avanzada hasta ahora). None si se sondea un mock externo.
    pub fn with_sim<T>(&self, f: impl FnOnce(&mut Sim) -> T) -> Option<T> {
        let mut g = self.source.src.lock();
        match &mut *g {
            Src::Mock(m) => Some(m.with_sim(f)),
            Src::Detached(s) => {
                s.advance(Instant::now());
                Some(f(s))
            }
            _ => None,
        }
    }

    pub fn mock_running(&self) -> bool {
        matches!(&*self.source.src.lock(), Src::Mock(_))
    }

    /// Registro del simulador con instantes absolutos.
    pub fn mock_log(&self) -> Vec<(Instant, LogEntry)> {
        let (log, epoch) = {
            let g = self.source.src.lock();
            match &*g {
                Src::Mock(m) => (m.log(), self.ports.lock().epoch),
                _ => return Vec::new(),
            }
        };
        let Some(epoch) = epoch else { return Vec::new() };
        log.into_iter().map(|e| (epoch + Duration::from_secs_f64(e.t_ms.max(0.0) / 1000.0), e)).collect()
    }

    pub fn clear_mock_log(&self) {
        if let Src::Mock(m) = &*self.source.src.lock() {
            m.clear_log();
        }
    }

    pub fn mock_config(&self) -> MockConfig {
        self.mock_cfg.lock().clone()
    }

    /// Corta el servicio de red de la cámara (ONVIF/DVRIP cierran sus conexiones);
    /// la mecánica sigue como estaba, hombre muerto incluido.
    pub fn kill_mock(&self) {
        let mut g = self.source.src.lock();
        let old = std::mem::replace(&mut *g, Src::None);
        *g = match old {
            Src::Mock(m) => {
                let det = m.with_sim(|s| {
                    let mut d = Sim::new(s.cfg.clone());
                    copy_physics(s, &mut d);
                    d
                });
                drop(m);
                info!("simulador PTZ: servicio de red cortado");
                Src::Detached(Box::new(det))
            }
            other => other,
        };
    }

    /// Vuelve a levantar el servicio en los mismos puertos (opcionalmente con
    /// otra configuración) conservando la posición, el foco y el movimiento en curso.
    pub async fn restart_mock(&self, cfg: Option<MockConfig>) -> Result<()> {
        self.kill_mock();
        let mut cfg = cfg.unwrap_or_else(|| self.mock_cfg.lock().clone());
        {
            let p = self.ports.lock();
            let Some(onvif) = p.onvif else { bail!("no hay simulador en este proceso") };
            cfg.onvif_port = onvif.port();
            if cfg.dvrip_port.is_some() {
                cfg.dvrip_port = Some(p.dvrip.map(|a| a.port()).unwrap_or(0));
            }
        }
        // El puerto puede tardar un instante en quedar libre tras cerrar el anterior.
        let mut last_err = None;
        let mut m = None;
        for _ in 0..50 {
            match MockCamera::start(cfg.clone()).await {
                Ok(x) => {
                    m = Some(x);
                    break;
                }
                Err(e) => {
                    last_err = Some(e);
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            }
        }
        let Some(m) = m else {
            return Err(last_err.unwrap_or_else(|| anyhow::anyhow!("no se pudo relanzar el simulador")));
        };
        {
            let mut g = self.source.src.lock();
            if let Src::Detached(d) = &mut *g {
                d.advance(Instant::now());
                m.with_sim(|s| copy_physics(d, s));
            }
            let mut p = self.ports.lock();
            p.onvif = Some(m.onvif_addr);
            p.dvrip = m.dvrip_addr;
            p.epoch = epoch_of(&m);
            *g = Src::Mock(Arc::new(m));
        }
        *self.mock_cfg.lock() = cfg;
        info!("simulador PTZ: servicio de red levantado de nuevo");
        Ok(())
    }

    /// Corta el vídeo (ffmpeg y mediamtx mueren) durante `downtime`; luego vuelve solo.
    pub fn kill_stream(&self, downtime: Duration) {
        self.stream.kill(downtime);
    }

    pub fn wait_publishing(&self, timeout: Duration) -> Result<()> {
        self.stream.wait_publishing(timeout)
    }

    pub fn stream_stats(&self) -> StreamStats {
        self.stream.stats()
    }

    pub fn render_log(&self, since: Instant) -> Vec<RenderRecord> {
        self.stream.render_log(since)
    }

    pub fn find_render(&self, ts_us: u64) -> Option<RenderRecord> {
        self.stream.find_render(ts_us)
    }
}
