//! De dónde sale el estado de la cámara que se pinta: el simulador de
//! `camdalf_ptz::mock` en este proceso (sin retardo), una copia "desconectada"
//! que sigue la física mientras el servicio de red está caído, o el GET /state
//! de un `camdalf-mock` externo sondeado cada pocos milisegundos.

use crate::scene::LensState;
use camdalf_ptz::mock::sim::Sim;
use camdalf_ptz::mock::MockCamera;
use parking_lot::Mutex;
use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::{debug, warn};

pub fn lens_of(s: &Sim) -> LensState {
    LensState {
        pan: s.pan,
        tilt: s.tilt,
        zoom: s.zoom,
        focus: s.focus_pos,
        sharp: s.sharp_pos(),
        moving: s.moving(),
        focus_moving: s.focus_drive != 0.0 || s.focus_target.is_some() || (s.af_auto && (s.focus_pos - s.sharp_pos()).abs() > 1e-3),
    }
}

/// Copia el estado físico (no la configuración) de un simulador a otro.
/// `from` debe estar avanzado hasta "ahora".
pub fn copy_physics(from: &Sim, to: &mut Sim) {
    to.pan = from.pan;
    to.tilt = from.tilt;
    to.zoom = from.zoom;
    to.vel = from.vel;
    to.deadline = from.deadline;
    to.target = from.target;
    to.presets = from.presets.clone();
    to.focus_pos = from.focus_pos;
    to.focus_drive = from.focus_drive;
    to.focus_target = from.focus_target;
    to.backlash_left = from.backlash_left;
    to.last_dir = from.last_dir;
    to.af_auto = from.af_auto;
}

pub(crate) enum Src {
    None,
    Mock(Arc<MockCamera>),
    /// Servicio de red caído: la mecánica sigue (con su hombre muerto, si lo tenía).
    Detached(Box<Sim>),
    Http(Arc<HttpPoll>),
}

pub struct StateSource {
    pub(crate) src: Mutex<Src>,
    delay: Duration,
    hist: Mutex<VecDeque<(Instant, LensState)>>,
    last: Mutex<LensState>,
    stop: AtomicBool,
}

impl StateSource {
    pub(crate) fn new(src: Src, delay: Duration) -> Arc<StateSource> {
        let s = Arc::new(StateSource {
            src: Mutex::new(src),
            delay,
            hist: Mutex::new(VecDeque::new()),
            last: Mutex::new(LensState { focus: 0.5, sharp: 0.3, ..Default::default() }),
            stop: AtomicBool::new(false),
        });
        if !delay.is_zero() {
            // Muestreo fino para que el retardo simulado no se cuantice al periodo de fotograma.
            let w = Arc::downgrade(&s);
            let spawned = std::thread::Builder::new().name("camdalf-sim-delay".into()).spawn(move || {
                while let Some(s) = w.upgrade() {
                    if s.stop.load(Ordering::Relaxed) {
                        break;
                    }
                    let now = Instant::now();
                    if let Some(l) = s.read_now(now) {
                        let mut h = s.hist.lock();
                        h.push_back((now, l));
                        let keep = now.checked_sub(s.delay + Duration::from_millis(500));
                        while h.front().is_some_and(|(t, _)| keep.is_some_and(|k| *t < k)) {
                            h.pop_front();
                        }
                    }
                    drop(s);
                    std::thread::sleep(Duration::from_millis(2));
                }
            });
            if let Err(e) = spawned {
                warn!("sin hilo de retardo de cámara: {e}");
            }
        }
        s
    }

    fn read_now(&self, now: Instant) -> Option<LensState> {
        let mut g = self.src.lock();
        let l = match &mut *g {
            Src::None => None,
            Src::Mock(m) => Some(m.with_sim(|s| lens_of(s))),
            Src::Detached(s) => {
                s.advance(now);
                Some(lens_of(s))
            }
            Src::Http(p) => p.latest(),
        };
        drop(g);
        if let Some(l) = l {
            *self.last.lock() = l;
        }
        l
    }

    /// Estado que debe verse en un fotograma capturado en `now`.
    pub fn read(&self, now: Instant) -> LensState {
        if self.delay.is_zero() {
            return self.read_now(now).unwrap_or_else(|| *self.last.lock());
        }
        let Some(cut) = now.checked_sub(self.delay) else { return *self.last.lock() };
        let h = self.hist.lock();
        h.iter().rev().find(|(t, _)| *t <= cut).or(h.front()).map(|(_, l)| *l).unwrap_or_else(|| *self.last.lock())
    }
}

impl Drop for StateSource {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// Sondeo de GET /state por una conexión keep-alive.
pub struct HttpPoll {
    latest: Mutex<Option<(Instant, LensState)>>,
    stop: AtomicBool,
}

impl HttpPoll {
    /// `base`: "127.0.0.1:8899" o "http://127.0.0.1:8899".
    pub fn start(base: &str, every: Duration) -> Arc<HttpPoll> {
        let addr = base.trim_start_matches("http://").trim_end_matches('/').to_string();
        let p = Arc::new(HttpPoll { latest: Mutex::new(None), stop: AtomicBool::new(false) });
        let w = Arc::downgrade(&p);
        let r = std::thread::Builder::new().name("camdalf-sim-poll".into()).spawn(move || {
            let mut conn: Option<BufReader<TcpStream>> = None;
            while let Some(p) = w.upgrade() {
                if p.stop.load(Ordering::Relaxed) {
                    break;
                }
                if conn.is_none() {
                    match TcpStream::connect(&addr) {
                        Ok(s) => {
                            s.set_nodelay(true).ok();
                            s.set_read_timeout(Some(Duration::from_secs(1))).ok();
                            conn = Some(BufReader::new(s));
                        }
                        Err(e) => {
                            debug!("GET /state: {e}");
                            drop(p);
                            std::thread::sleep(Duration::from_millis(200));
                            continue;
                        }
                    }
                }
                let res = conn.as_mut().map(|c| get_state(c, &addr));
                match res {
                    Some(Ok(l)) => *p.latest.lock() = Some((Instant::now(), l)),
                    Some(Err(e)) => {
                        debug!("GET /state: {e:#}");
                        conn = None;
                    }
                    None => {}
                }
                drop(p);
                std::thread::sleep(every);
            }
        });
        if let Err(e) = r {
            warn!("sin hilo de sondeo: {e}");
        }
        p
    }

    /// Último estado (None si hace más de 1 s que no responde).
    pub fn latest(&self) -> Option<LensState> {
        self.latest.lock().filter(|(t, _)| t.elapsed() < Duration::from_secs(1)).map(|(_, l)| l)
    }
}

impl Drop for HttpPoll {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

fn get_state(c: &mut BufReader<TcpStream>, host: &str) -> anyhow::Result<LensState> {
    c.get_mut().write_all(format!("GET /state HTTP/1.1\r\nHost: {host}\r\n\r\n").as_bytes())?;
    let mut len = 0usize;
    let mut line = String::new();
    loop {
        line.clear();
        if c.read_line(&mut line)? == 0 {
            anyhow::bail!("conexión cerrada");
        }
        let l = line.trim_end();
        if l.is_empty() {
            break;
        }
        if let Some((k, v)) = l.split_once(':') {
            if k.eq_ignore_ascii_case("content-length") {
                len = v.trim().parse()?;
            }
        }
    }
    let mut body = vec![0u8; len.min(4 << 20)];
    c.read_exact(&mut body)?;
    let v: serde_json::Value = serde_json::from_slice(&body)?;
    lens_from_json(&v).ok_or_else(|| anyhow::anyhow!("JSON de /state sin los campos esperados"))
}

pub fn lens_from_json(v: &serde_json::Value) -> Option<LensState> {
    let f = |p: &[&str]| p.iter().try_fold(v, |a, k| a.get(*k)).and_then(|x| x.as_f64());
    Some(LensState {
        pan: f(&["pan"])?,
        tilt: f(&["tilt"])?,
        zoom: f(&["zoom"])?,
        focus: f(&["focus", "position"])?,
        sharp: f(&["focus", "sharp_position"])?,
        moving: v.get("moving").and_then(|m| m.as_bool()).unwrap_or(false),
        focus_moving: f(&["focus", "drive"]).is_some_and(|d| d != 0.0),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use camdalf_ptz::mock::MockFocus;

    #[test]
    fn copy_keeps_motion_and_deadline() {
        let mut a = Sim::new(MockFocus::default());
        let now = Instant::now();
        a.set_velocity(now, (0.5, 0.0, 0.0), Some(Duration::from_secs(1)));
        a.focus_pos = 0.77;
        let mut b = Sim::new(MockFocus::default());
        copy_physics(&a, &mut b);
        assert_eq!(b.vel, (0.5, 0.0, 0.0));
        assert_eq!(b.deadline, a.deadline);
        assert_eq!(b.focus_pos, 0.77);
        b.advance(now + Duration::from_secs(3));
        assert!(!b.moving());
    }

    #[test]
    fn http_poll_follows_external_mock() {
        let rt = tokio::runtime::Builder::new_multi_thread().enable_all().worker_threads(1).build().expect("runtime");
        let cam = rt
            .block_on(camdalf_ptz::mock::MockCamera::start(camdalf_ptz::mock::MockConfig {
                latency: Duration::ZERO,
                dvrip_port: None,
                ..Default::default()
            }))
            .expect("simulador");
        let poll = HttpPoll::start(&cam.onvif_addr.to_string(), Duration::from_millis(2));
        cam.with_sim(|s| {
            s.pan = 0.42;
            s.focus_pos = 0.11;
        });
        let end = Instant::now() + Duration::from_secs(3);
        let mut seen = None;
        while Instant::now() < end {
            seen = poll.latest().filter(|l| l.pan == 0.42);
            if seen.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let l = seen.expect("el sondeo no vio el estado del simulador");
        assert_eq!(l.focus, 0.11);
    }

    #[test]
    fn parses_mock_state_json() {
        let mut s = Sim::new(MockFocus::default());
        let j = s.snapshot(Instant::now());
        let l = lens_from_json(&j).expect("campos");
        assert_eq!(l.focus, s.focus_pos);
        assert_eq!(l.sharp, s.sharp_pos());
    }
}
