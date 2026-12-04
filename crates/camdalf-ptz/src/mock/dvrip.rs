//! Lado servidor DVRIP/Sofia del simulador.

use super::Inner;
use crate::dvrip::{encode_packet, read_packet, sofia_hash, MSG_KEEPALIVE, MSG_LOGIN, MSG_PTZ};
use serde_json::{json, Value};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Instant;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;

pub(super) async fn serve(inner: Arc<Inner>, l: TcpListener) {
    loop {
        let Ok((mut sock, _)) = l.accept().await else { continue };
        sock.set_nodelay(true).ok();
        let inner = inner.clone();
        let conn = inner.conn_ids.fetch_add(1, Ordering::Relaxed) + 1;
        let mut closed = inner.closed.subscribe();
        tokio::spawn(async move {
            let mut session: Option<u32> = None;
            let mut seq = 0u32;
            loop {
                let pkt = tokio::select! {
                    p = read_packet(&mut sock) => p,
                    _ = closed.changed() => break,
                };
                let Ok((h, v)) = pkt else { break };
                let (reply_msg, reply) = handle(&inner, conn, &mut session, h.msg, h.session, &v);
                tokio::time::sleep(inner.cfg.dvrip_latency).await;
                let payload = serde_json::to_vec(&reply).unwrap_or_default();
                let pkt = encode_packet(session.unwrap_or(0), seq, reply_msg, &payload);
                seq = seq.wrapping_add(1);
                if sock.write_all(&pkt).await.is_err() {
                    break;
                }
            }
        });
    }
}

fn sid(s: u32) -> String {
    format!("0x{s:08X}")
}

fn handle(inner: &Arc<Inner>, conn: u64, session: &mut Option<u32>, msg: u16, hdr_session: u32, v: &Value) -> (u16, Value) {
    let s = |k: &str| v.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    match msg {
        MSG_LOGIN => {
            let ok = s("UserName") == inner.cfg.user && s("PassWord") == sofia_hash(&inner.cfg.pass);
            inner.record("dvrip", "Login", format!("user={} ok={ok}", s("UserName")), conn);
            if !ok {
                inner.auth_failures.fetch_add(1, Ordering::Relaxed);
                return (MSG_LOGIN + 1, json!({"Ret": 203, "SessionID": "0x00000000"}));
            }
            let id = inner.sessions.fetch_add(1, Ordering::Relaxed) as u32;
            *session = Some(id);
            (
                MSG_LOGIN + 1,
                json!({"AliveInterval": 20, "ChannelNum": 1, "DeviceType ": "IPC", "ExtraChannel": 0, "Ret": 100, "SessionID": sid(id)}),
            )
        }
        MSG_KEEPALIVE => {
            inner.record("dvrip", "KeepAlive", String::new(), conn);
            (MSG_KEEPALIVE + 1, json!({"Name": "", "Ret": 100, "SessionID": sid(session.unwrap_or(0))}))
        }
        MSG_PTZ => {
            let Some(id) = *session else {
                return (MSG_PTZ + 1, json!({"Name": "OPPTZControl", "Ret": 205}));
            };
            if hdr_session != id || s("SessionID") != sid(id) {
                inner.record("dvrip", "OPPTZControl", "RECHAZADA: sesión".into(), conn);
                return (MSG_PTZ + 1, json!({"Name": "OPPTZControl", "Ret": 205}));
            }
            let c = &v["OPPTZControl"];
            let cmd = c["Command"].as_str().unwrap_or("").to_string();
            let p = &c["Parameter"];
            let preset = p["Preset"].as_i64().unwrap_or(0);
            let step = p["Step"].as_i64().unwrap_or(5);
            inner.record("dvrip", "OPPTZControl", format!("{cmd} preset={preset} step={step}"), conn);
            apply(inner, &cmd, preset, step);
            (MSG_PTZ + 1, json!({"Name": "OPPTZControl", "Ret": 100, "SessionID": sid(id)}))
        }
        other => {
            inner.record("dvrip", "Desconocido", other.to_string(), conn);
            (other + 1, json!({"Ret": 102}))
        }
    }
}

/// Como en XM: una sola orden de motor a la vez; la nueva cancela la anterior.
fn apply(inner: &Arc<Inner>, cmd: &str, preset: i64, step: i64) {
    let now = Instant::now();
    let mut sim = inner.sim.lock();
    sim.advance(now);
    let sp = (step.clamp(1, 8) as f64) / 8.0;
    match cmd {
        "GotoPreset" => {
            if let Some(p) = sim.presets.get(&preset.to_string()).cloned() {
                sim.goto(now, (p.pan, p.tilt, p.zoom));
            }
            return;
        }
        "SetPreset" => {
            let (pan, tilt, zoom) = (sim.pan, sim.tilt, sim.zoom);
            sim.presets.insert(preset.to_string(), super::sim::PresetPos { name: format!("preset{preset}"), pan, tilt, zoom });
            return;
        }
        "ClearPreset" => {
            sim.presets.remove(&preset.to_string());
            return;
        }
        _ => {}
    }
    if preset == -1 {
        if cmd.starts_with("Focus") {
            sim.focus_drive = 0.0;
        } else {
            sim.set_velocity(now, (0.0, 0.0, 0.0), None);
        }
        return;
    }
    if preset != 65535 {
        // Firmware real: Ret=100 y no se mueve.
        return;
    }
    sim.focus_drive = 0.0;
    sim.af_auto = false;
    let v = match cmd {
        "DirectionUp" => (0.0, sp, 0.0),
        "DirectionDown" => (0.0, -sp, 0.0),
        "DirectionLeft" => (-sp, 0.0, 0.0),
        "DirectionRight" => (sp, 0.0, 0.0),
        "DirectionLeftUp" => (-sp, sp, 0.0),
        "DirectionLeftDown" => (-sp, -sp, 0.0),
        "DirectionRightUp" => (sp, sp, 0.0),
        "DirectionRightDown" => (sp, -sp, 0.0),
        "ZoomTile" => (0.0, 0.0, sp),
        "ZoomWide" => (0.0, 0.0, -sp),
        "FocusNear" => {
            sim.set_velocity(now, (0.0, 0.0, 0.0), None);
            sim.focus_drive = -sp;
            return;
        }
        "FocusFar" => {
            sim.set_velocity(now, (0.0, 0.0, 0.0), None);
            sim.focus_drive = sp;
            return;
        }
        _ => return,
    };
    sim.set_velocity(now, v, None);
}
