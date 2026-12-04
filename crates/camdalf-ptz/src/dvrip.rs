//! Xiongmai DVRIP/Sofia (TCP 34567): cabecera de 20 bytes + JSON.
//! En firmware XM es unas 3 veces más rápido que su ONVIF y es el único
//! canal donde la velocidad (Step) se respeta.

use crate::backend::{Backend, BoxFut, Lane, LANES};
use crate::state::ActiveBackend;
use anyhow::{anyhow, bail, Context, Result};
use camdalf_core::{FocusCaps, Velocity};
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tracing::{debug, warn};

pub const MSG_LOGIN: u16 = 1000;
pub const MSG_KEEPALIVE: u16 = 1006;
pub const MSG_PTZ: u16 = 1400;
const OK_CODES: [i64; 2] = [100, 515];

/// Hash "sofia": MD5 plegado a 8 caracteres alfanuméricos.
pub fn sofia_hash(password: &str) -> String {
    const A: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
    let d = md5::compute(password.as_bytes()).0;
    (0..8)
        .map(|i| A[(d[2 * i] as usize + d[2 * i + 1] as usize) % 62] as char)
        .collect()
}

pub fn encode_packet(session: u32, seq: u32, msg: u16, payload: &[u8]) -> Vec<u8> {
    let len = payload.len() as u32 + 2;
    let mut p = Vec::with_capacity(20 + len as usize);
    p.push(0xFF);
    p.push(0x01);
    p.extend_from_slice(&[0, 0]);
    p.extend_from_slice(&session.to_le_bytes());
    p.extend_from_slice(&seq.to_le_bytes());
    p.extend_from_slice(&[0, 0]);
    p.extend_from_slice(&msg.to_le_bytes());
    p.extend_from_slice(&len.to_le_bytes());
    p.extend_from_slice(payload);
    p.extend_from_slice(b"\n\0");
    p
}

pub struct Header {
    pub session: u32,
    pub msg: u16,
    pub len: u32,
}

pub fn decode_header(h: &[u8; 20]) -> Result<Header> {
    if h[0] != 0xFF {
        bail!("cabecera DVRIP no válida");
    }
    Ok(Header {
        session: u32::from_le_bytes([h[4], h[5], h[6], h[7]]),
        msg: u16::from_le_bytes([h[14], h[15]]),
        len: u32::from_le_bytes([h[16], h[17], h[18], h[19]]),
    })
}

/// Lee un paquete completo: (cabecera, JSON).
pub async fn read_packet(s: &mut TcpStream) -> Result<(Header, Value)> {
    let mut h = [0u8; 20];
    s.read_exact(&mut h).await?;
    let hdr = decode_header(&h)?;
    if hdr.len > 4 * 1024 * 1024 {
        bail!("paquete DVRIP demasiado grande");
    }
    let mut payload = vec![0u8; hdr.len as usize];
    s.read_exact(&mut payload).await?;
    while matches!(payload.last(), Some(0) | Some(b'\n')) {
        payload.pop();
    }
    let v = if payload.is_empty() { Value::Null } else { serde_json::from_slice(&payload).context("JSON DVRIP no válido")? };
    Ok((hdr, v))
}

pub struct DvripSession {
    stream: TcpStream,
    session: u32,
    seq: u32,
    pub alive_interval: Duration,
    last_used: Instant,
}

impl DvripSession {
    pub async fn login(host: &str, port: u16, user: &str, pass: &str, timeout: Duration) -> Result<Self> {
        let fut = async {
            let stream = TcpStream::connect((host, port)).await.with_context(|| format!("DVRIP {host}:{port}"))?;
            stream.set_nodelay(true).ok();
            let mut s = DvripSession {
                stream,
                session: 0,
                seq: 0,
                alive_interval: Duration::from_secs(20),
                last_used: Instant::now(),
            };
            let reply = s
                .request_raw(
                    MSG_LOGIN,
                    json!({"EncryptType": "MD5", "LoginType": "DVRIP-Web", "PassWord": sofia_hash(pass), "UserName": user}),
                )
                .await?;
            let ret = reply.get("Ret").and_then(Value::as_i64).unwrap_or(-1);
            if !OK_CODES.contains(&ret) {
                bail!("DVRIP: login rechazado (Ret={ret})");
            }
            if let Some(sid) = reply.get("SessionID").and_then(Value::as_str) {
                s.session = u32::from_str_radix(sid.trim_start_matches("0x").trim_start_matches("0X"), 16).unwrap_or(0);
            }
            if let Some(a) = reply.get("AliveInterval").and_then(Value::as_u64) {
                s.alive_interval = Duration::from_secs(a.clamp(5, 120));
            }
            Ok(s)
        };
        tokio::time::timeout(timeout, fut).await.map_err(|_| anyhow!("DVRIP: tiempo agotado en el login"))?
    }

    pub fn session_hex(&self) -> String {
        format!("0x{:08X}", self.session)
    }

    async fn request_raw(&mut self, msg: u16, body: Value) -> Result<Value> {
        let payload = serde_json::to_vec(&body)?;
        let pkt = encode_packet(self.session, self.seq, msg, &payload);
        self.seq = self.seq.wrapping_add(1);
        self.stream.write_all(&pkt).await?;
        // Se descartan paquetes no solicitados (alarmas) hasta la respuesta.
        loop {
            let (h, v) = read_packet(&mut self.stream).await?;
            if h.msg == msg + 1 {
                self.last_used = Instant::now();
                return Ok(v);
            }
            debug!(msg = h.msg, "DVRIP: paquete ignorado");
        }
    }

    pub async fn request(&mut self, msg: u16, body: Value, timeout: Duration) -> Result<Value> {
        tokio::time::timeout(timeout, self.request_raw(msg, body))
            .await
            .map_err(|_| anyhow!("DVRIP: tiempo agotado"))?
    }

    pub async fn keepalive(&mut self, timeout: Duration) -> Result<()> {
        let sid = self.session_hex();
        let r = self.request(MSG_KEEPALIVE, json!({"Name": "KeepAlive", "SessionID": sid}), timeout).await?;
        check_ret(&r)
    }

    pub async fn ptz(&mut self, command: &str, preset: i64, step: u8, timeout: Duration) -> Result<()> {
        let sid = self.session_hex();
        let body = json!({
            "Name": "OPPTZControl",
            "SessionID": sid,
            "OPPTZControl": {
                "Command": command,
                "Parameter": {
                    "AUX": {"Number": 0, "Status": "On"},
                    "Channel": 0,
                    "MenuOpts": "Enter",
                    "POINT": {"bottom": 0, "left": 0, "right": 0, "top": 0},
                    "Pattern": "SetBegin",
                    "Preset": preset,
                    "Step": step,
                    "Tour": 0
                }
            }
        });
        let r = self.request(MSG_PTZ, body, timeout).await?;
        check_ret(&r)
    }

    pub fn idle_for(&self) -> Duration {
        self.last_used.elapsed()
    }
}

fn check_ret(v: &Value) -> Result<()> {
    match v.get("Ret").and_then(Value::as_i64) {
        Some(r) if OK_CODES.contains(&r) => Ok(()),
        Some(r) => bail!("DVRIP: la cámara respondió Ret={r}"),
        None => Ok(()),
    }
}

/// Paso de velocidad 1..8 a partir de 0..1.
pub fn step_for(mag: f32) -> u8 {
    (1.0 + (mag.clamp(0.0, 1.0) * 7.0).round()) as u8
}

/// Orden DVRIP para una velocidad. El firmware solo ejecuta una a la vez:
/// gana el grupo de ejes dominante.
pub fn command_for(v: Velocity) -> Option<(&'static str, u8)> {
    let pt = v.pan.abs().max(v.tilt.abs());
    if v.zoom.abs() > pt {
        let cmd = if v.zoom > 0.0 { "ZoomTile" } else { "ZoomWide" };
        return Some((cmd, step_for(v.zoom.abs())));
    }
    if pt == 0.0 {
        return None;
    }
    // Diagonal si el eje menor supera tan(22.5°) del mayor.
    let diag = v.pan.abs().min(v.tilt.abs()) > 0.414 * pt;
    let cmd = match (v.pan.signum() as i8, v.tilt.signum() as i8, diag) {
        (1, 1, true) => "DirectionRightUp",
        (1, -1, true) => "DirectionRightDown",
        (-1, 1, true) => "DirectionLeftUp",
        (-1, -1, true) => "DirectionLeftDown",
        _ if v.pan.abs() >= v.tilt.abs() => {
            if v.pan > 0.0 {
                "DirectionRight"
            } else {
                "DirectionLeft"
            }
        }
        _ => {
            if v.tilt > 0.0 {
                "DirectionUp"
            } else {
                "DirectionDown"
            }
        }
    };
    Some((cmd, step_for(pt)))
}

pub struct DvripBackend {
    host: String,
    port: u16,
    user: String,
    pass: String,
    lanes: [tokio::sync::Mutex<Option<DvripSession>>; LANES],
    /// Última orden de arranque (para repetirla con Preset=-1 al parar).
    last_motion: Mutex<Option<(&'static str, u8)>>,
    last_focus: Mutex<Option<(&'static str, u8)>>,
    /// Última orden parada: la segunda parada repite la misma.
    stopped_motion: Mutex<Option<(&'static str, u8)>>,
    stopped_focus: Mutex<Option<(&'static str, u8)>>,
    pub timeout: Duration,
    pub invert_focus: bool,
}

impl DvripBackend {
    pub fn new(host: &str, port: u16, user: &str, pass: &str) -> Self {
        DvripBackend {
            host: host.into(),
            port,
            user: user.into(),
            pass: pass.into(),
            lanes: Default::default(),
            last_motion: Mutex::new(None),
            last_focus: Mutex::new(None),
            stopped_motion: Mutex::new(None),
            stopped_focus: Mutex::new(None),
            timeout: Duration::from_secs(3),
            invert_focus: false,
        }
    }

    /// Abre y autentica el carril de movimiento (prueba de disponibilidad).
    pub async fn probe(&self) -> Result<()> {
        self.with_lane(Lane::Move, |_| Box::pin(async { Ok(()) })).await
    }

    async fn with_lane<T>(
        &self,
        lane: Lane,
        f: impl for<'s> FnOnce(&'s mut DvripSession) -> BoxFut<'s, T>,
    ) -> Result<T> {
        let mut g = self.lanes[lane as usize].lock().await;
        if g.is_none() {
            let s = DvripSession::login(&self.host, self.port, &self.user, &self.pass, self.timeout).await?;
            debug!(?lane, "DVRIP: sesión abierta");
            *g = Some(s);
        }
        let s = g.as_mut().ok_or_else(|| anyhow!("sin sesión DVRIP"))?;
        let r = f(s).await;
        if let Err(e) = &r {
            // La sesión queda en estado desconocido: se rehace en la próxima orden.
            warn!(?lane, "DVRIP: {e:#}");
            *g = None;
        }
        r
    }

    async fn ptz(&self, lane: Lane, cmd: &'static str, preset: i64, step: u8) -> Result<()> {
        let t = self.timeout;
        self.with_lane(lane, move |s| Box::pin(s.ptz(cmd, preset, step, t))).await
    }
}

const START: i64 = 65535;
const STOP: i64 = -1;

impl Backend for DvripBackend {
    fn kind(&self) -> ActiveBackend {
        ActiveBackend::Dvrip
    }

    fn exclusive_motion(&self) -> bool {
        true
    }

    fn focus_caps(&self) -> FocusCaps {
        FocusCaps { continuous: true, absolute: false, camera_af: false, native_one_push: false }
    }

    fn warm(&self, lane: Lane) -> BoxFut<'_, ()> {
        Box::pin(async move {
            let t = self.timeout;
            self.with_lane(lane, move |s| {
                Box::pin(async move {
                    if s.idle_for() >= s.alive_interval / 2 {
                        s.keepalive(t).await?;
                    }
                    Ok(())
                })
            })
            .await
        })
    }

    fn continuous(&self, lane: Lane, v: Velocity) -> BoxFut<'_, ()> {
        Box::pin(async move {
            let Some((cmd, step)) = command_for(v) else {
                return self.stop(lane).await;
            };
            {
                let mut last = self.last_motion.lock();
                if *last == Some((cmd, step)) {
                    // Misma orden y paso: el firmware ya la está ejecutando.
                    return Ok(());
                }
                // Se anota antes de enviar: una parada que adelante a esta
                // respuesta debe repetir esta misma orden.
                *last = Some((cmd, step));
            }
            let r = self.ptz(lane, cmd, START, step).await;
            if r.is_err() {
                *self.last_motion.lock() = None;
                *self.stopped_motion.lock() = Some((cmd, step));
            }
            r
        })
    }

    fn stop(&self, lane: Lane) -> BoxFut<'_, ()> {
        Box::pin(async move {
            // Se repite la orden de arranque con Preset=-1 (como FunSDK).
            let last = (*self.last_motion.lock()).or(*self.stopped_motion.lock());
            let (cmd, step) = last.unwrap_or(("DirectionUp", 5));
            self.ptz(lane, cmd, STOP, step).await?;
            *self.last_motion.lock() = None;
            *self.stopped_motion.lock() = Some((cmd, step));
            Ok(())
        })
    }

    fn focus_move(&self, lane: Lane, speed: f32) -> BoxFut<'_, ()> {
        Box::pin(async move {
            let far = (speed > 0.0) != self.invert_focus;
            let cmd = if far { "FocusFar" } else { "FocusNear" };
            let step = step_for(speed.abs());
            {
                let mut last = self.last_focus.lock();
                if *last == Some((cmd, step)) {
                    return Ok(());
                }
                *last = Some((cmd, step));
            }
            let r = self.ptz(lane, cmd, START, step).await;
            if r.is_err() {
                *self.last_focus.lock() = None;
                *self.stopped_focus.lock() = Some((cmd, step));
            }
            r
        })
    }

    fn focus_stop(&self, lane: Lane) -> BoxFut<'_, ()> {
        Box::pin(async move {
            let last = (*self.last_focus.lock()).or(*self.stopped_focus.lock());
            let (cmd, step) = last.unwrap_or(("FocusNear", 5));
            self.ptz(lane, cmd, STOP, step).await?;
            *self.last_focus.lock() = None;
            *self.stopped_focus.lock() = Some((cmd, step));
            Ok(())
        })
    }

    fn goto_preset(&self, lane: Lane, token: &str) -> BoxFut<'_, ()> {
        let n = token.trim().parse::<i64>();
        Box::pin(async move {
            let n = n.map_err(|_| anyhow!("DVRIP: el preset debe ser un número"))?;
            self.ptz(lane, "GotoPreset", n, 5).await
        })
    }

    fn set_preset(&self, lane: Lane, token: &str, _name: &str) -> BoxFut<'_, String> {
        let t = token.trim().to_string();
        Box::pin(async move {
            let n = t.parse::<i64>().map_err(|_| anyhow!("DVRIP: el preset debe ser un número"))?;
            self.ptz(lane, "SetPreset", n, 5).await?;
            Ok(t)
        })
    }

    fn remove_preset(&self, lane: Lane, token: &str) -> BoxFut<'_, ()> {
        let n = token.trim().parse::<i64>();
        Box::pin(async move {
            let n = n.map_err(|_| anyhow!("DVRIP: el preset debe ser un número"))?;
            self.ptz(lane, "ClearPreset", n, 5).await
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sofia_known_vectors() {
        // Vectores de alexshpilkin/dvrip test_dvrip.py.
        assert_eq!(sofia_hash(""), "tlJwpbo6");
        assert_eq!(sofia_hash("tluafed"), "OxhlwSG8");
    }

    #[test]
    fn packet_layout() {
        let p = encode_packet(0x0B, 3, MSG_PTZ, b"{}");
        assert_eq!(p.len(), 20 + 4);
        assert_eq!(&p[0..2], &[0xFF, 0x01]);
        let mut h = [0u8; 20];
        h.copy_from_slice(&p[..20]);
        let d = decode_header(&h).unwrap();
        assert_eq!((d.session, d.msg, d.len), (0x0B, 1400, 4));
        assert_eq!(&p[8..12], &3u32.to_le_bytes());
        assert_eq!(&p[22..], b"\n\0");
    }

    #[test]
    fn velocity_commands() {
        assert_eq!(command_for(Velocity::new(1.0, 0.0, 0.0)), Some(("DirectionRight", 8)));
        assert_eq!(command_for(Velocity::new(-0.5, 0.1, 0.0)), Some(("DirectionLeft", 5)));
        assert_eq!(command_for(Velocity::new(0.5, 0.5, 0.0)), Some(("DirectionRightUp", 5)));
        assert_eq!(command_for(Velocity::new(0.0, -0.2, 0.0)), Some(("DirectionDown", 2)));
        assert_eq!(command_for(Velocity::new(0.1, 0.0, 0.9)), Some(("ZoomTile", 7)));
        assert_eq!(command_for(Velocity::new(0.0, 0.0, -1.0)), Some(("ZoomWide", 8)));
        assert_eq!(command_for(Velocity::ZERO), None);
    }
}
