//! Backends HTTP de fabricante: Jidtech/Secuplug "/form/setPTZCfg" y Dahua
//! ptz.cgi + devVideoInput.cgi.

use crate::auth::HttpAuth;
use crate::backend::{Backend, BoxFut, FocusStatus, Lane, LANES};
use crate::dvrip::{command_for, step_for};
use crate::http::{HttpConn, Response};
use crate::state::ActiveBackend;
use anyhow::{anyhow, bail, Result};
use camdalf_core::{FocusCaps, Velocity};
use parking_lot::Mutex;
use std::collections::BTreeMap;
use std::time::Duration;

/// Conexiones keep-alive por carril con autenticación HTTP aprendida una vez.
pub struct HttpLanes {
    user: String,
    pass: String,
    lanes: [tokio::sync::Mutex<(HttpConn, HttpAuth)>; LANES],
    pub timeout: Duration,
}

impl HttpLanes {
    pub fn new(host: &str, port: u16, user: &str, pass: &str, preemptive_basic: bool) -> Self {
        let auth = if preemptive_basic { HttpAuth::Basic } else { HttpAuth::Unknown };
        let lane = || tokio::sync::Mutex::new((HttpConn::new(host, port), auth.clone()));
        HttpLanes {
            user: user.into(),
            pass: pass.into(),
            lanes: [lane(), lane(), lane(), lane()],
            timeout: Duration::from_secs(3),
        }
    }

    pub async fn get(&self, lane: Lane, path: &str, timeout: Duration) -> Result<Response> {
        let mut g = self.lanes[lane as usize].lock().await;
        let (conn, auth) = &mut *g;
        for _ in 0..3 {
            let a = auth.header("GET", path, &self.user, &self.pass);
            let mut headers = Vec::new();
            if let Some(a) = a.as_deref() {
                headers.push(("Authorization", a));
            }
            let r = conn.request("GET", path, &headers, &[], timeout).await?;
            if r.status == 401 && auth.learn(r.headers_named("www-authenticate")) {
                continue;
            }
            return Ok(r);
        }
        bail!("autenticación HTTP rechazada")
    }

    pub async fn get_ok(&self, lane: Lane, path: &str) -> Result<String> {
        let r = self.get(lane, path, self.timeout).await?;
        if r.status != 200 {
            bail!("HTTP {} en {}", r.status, path.split('?').next().unwrap_or(path));
        }
        let t = r.text();
        if t.trim_start().starts_with("Error") || t.trim() == "ERROR" {
            bail!("la cámara respondió error en {}", path.split('?').next().unwrap_or(path));
        }
        Ok(t)
    }

    pub async fn warm(&self, lane: Lane) -> Result<()> {
        self.lanes[lane as usize].lock().await.0.ensure_open().await
    }
}

// ---------------------------------------------------------------- /form

/// Numeración de Aokwevision (la única documentada con comentarios). Las
/// fuentes discrepan en diagonales y foco: se puede sobrescribir con
/// `CameraProfile.form_commands`.
pub const FORM_DEFAULTS: [(&str, u32); 16] = [
    ("stop", 0),
    ("up", 1),
    ("down", 2),
    ("left", 3),
    ("right", 4),
    ("up_right", 5),
    ("down_right", 6),
    ("down_left", 7),
    ("up_left", 8),
    ("iris_open", 9),
    ("iris_close", 10),
    ("focus_near", 11),
    ("focus_far", 12),
    ("zoom_in", 13),
    ("zoom_out", 14),
    ("focus_stop", 0),
];

pub struct FormBackend {
    http: HttpLanes,
    map: BTreeMap<String, u32>,
    last: Mutex<Option<(u32, u8)>>,
}

impl FormBackend {
    pub fn new(host: &str, port: u16, user: &str, pass: &str, overrides: &BTreeMap<String, u32>) -> Self {
        let mut map: BTreeMap<String, u32> = FORM_DEFAULTS.iter().map(|(k, v)| (k.to_string(), *v)).collect();
        for (k, v) in overrides {
            map.insert(k.trim().to_ascii_lowercase(), *v);
        }
        FormBackend { http: HttpLanes::new(host, port, user, pass, true), map, last: Mutex::new(None) }
    }

    fn code(&self, name: &str) -> Result<u32> {
        self.map.get(name).copied().ok_or_else(|| anyhow!("orden /form sin número: {name}"))
    }

    async fn send(&self, lane: Lane, code: u32, step: u8) -> Result<()> {
        let path = format!("/form/setPTZCfg?command={code}&ZFSpeed=0&PTSpeed=0&panSpeed={step}&tiltSpeed={step}");
        self.http.get_ok(lane, &path).await.map(|_| ())
    }

    /// Prueba de disponibilidad: una parada es inocua.
    pub async fn probe(&self) -> Result<()> {
        self.send(Lane::Move, self.code("stop")?, 5).await
    }
}

fn form_name(dvrip_cmd: &str) -> &'static str {
    match dvrip_cmd {
        "DirectionUp" => "up",
        "DirectionDown" => "down",
        "DirectionLeft" => "left",
        "DirectionRight" => "right",
        "DirectionRightUp" => "up_right",
        "DirectionRightDown" => "down_right",
        "DirectionLeftDown" => "down_left",
        "DirectionLeftUp" => "up_left",
        "ZoomTile" => "zoom_in",
        _ => "zoom_out",
    }
}

impl Backend for FormBackend {
    fn kind(&self) -> ActiveBackend {
        ActiveBackend::FormCgi
    }

    fn exclusive_motion(&self) -> bool {
        true
    }

    fn focus_caps(&self) -> FocusCaps {
        FocusCaps { continuous: true, absolute: false, camera_af: false, native_one_push: false }
    }

    fn warm(&self, lane: Lane) -> BoxFut<'_, ()> {
        Box::pin(self.http.warm(lane))
    }

    fn continuous(&self, lane: Lane, v: Velocity) -> BoxFut<'_, ()> {
        Box::pin(async move {
            let Some((cmd, step)) = command_for(v) else {
                return self.stop(lane).await;
            };
            let code = self.code(form_name(cmd))?;
            if *self.last.lock() == Some((code, step)) {
                return Ok(());
            }
            self.send(lane, code, step).await?;
            *self.last.lock() = Some((code, step));
            Ok(())
        })
    }

    fn stop(&self, lane: Lane) -> BoxFut<'_, ()> {
        Box::pin(async move {
            self.send(lane, self.code("stop")?, 5).await?;
            *self.last.lock() = None;
            Ok(())
        })
    }

    fn focus_move(&self, lane: Lane, speed: f32) -> BoxFut<'_, ()> {
        Box::pin(async move {
            let code = self.code(if speed > 0.0 { "focus_far" } else { "focus_near" })?;
            self.send(lane, code, step_for(speed.abs())).await?;
            *self.last.lock() = Some((code, 0));
            Ok(())
        })
    }

    fn focus_stop(&self, lane: Lane) -> BoxFut<'_, ()> {
        Box::pin(async move {
            self.send(lane, self.code("focus_stop")?, 5).await?;
            *self.last.lock() = None;
            Ok(())
        })
    }

    fn goto_preset(&self, lane: Lane, token: &str) -> BoxFut<'_, ()> {
        let n = token.trim().parse::<u32>();
        Box::pin(async move {
            let n = n.map_err(|_| anyhow!("el preset debe ser un número"))?;
            let path = format!("/form/presetSet?flag=4&existFlag=1&presetNum={}", n.saturating_sub(1));
            self.http.get_ok(lane, &path).await.map(|_| ())
        })
    }

    fn set_preset(&self, lane: Lane, token: &str, _name: &str) -> BoxFut<'_, String> {
        let t = token.trim().to_string();
        Box::pin(async move {
            let n = t.parse::<u32>().map_err(|_| anyhow!("el preset debe ser un número"))?;
            let path = format!("/form/presetSet?flag=3&existFlag=1&presetNum={}", n.saturating_sub(1));
            self.http.get_ok(lane, &path).await?;
            Ok(t)
        })
    }
}

// ---------------------------------------------------------------- Dahua

pub struct DahuaBackend {
    http: HttpLanes,
    /// Canal PTZ (la documentación v1.40 dice 0..n-1).
    pub channel: u32,
}

fn dahua_speed(v: f32) -> i32 {
    if v == 0.0 {
        return 0;
    }
    let s = (v.abs() * 8.0).round().clamp(1.0, 8.0) as i32;
    if v < 0.0 {
        -s
    } else {
        s
    }
}

/// Lee pares "clave=valor" de la respuesta de texto de Dahua.
pub fn dahua_kv(text: &str) -> BTreeMap<String, String> {
    text.lines()
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
        .collect()
}

impl DahuaBackend {
    pub fn new(host: &str, port: u16, user: &str, pass: &str) -> Self {
        DahuaBackend { http: HttpLanes::new(host, port, user, pass, false), channel: 0 }
    }

    pub async fn probe(&self) -> Result<()> {
        self.http.get_ok(Lane::Move, "/cgi-bin/ptz.cgi?action=getStatus").await.map(|_| ())
    }

    async fn ptz(&self, lane: Lane, action: &str, code: &str, [a1, a2, a3]: [i32; 3], a4: Option<i32>) -> Result<()> {
        let mut p = format!(
            "/cgi-bin/ptz.cgi?action={action}&channel={}&code={code}&arg1={a1}&arg2={a2}&arg3={a3}",
            self.channel
        );
        if let Some(a4) = a4 {
            p.push_str(&format!("&arg4={a4}"));
        }
        self.http.get_ok(lane, &p).await.map(|_| ())
    }
}

impl Backend for DahuaBackend {
    fn kind(&self) -> ActiveBackend {
        ActiveBackend::DahuaCgi
    }

    fn refresh_interval(&self) -> Option<Duration> {
        Some(Duration::from_millis(400))
    }

    fn focus_caps(&self) -> FocusCaps {
        FocusCaps { continuous: true, absolute: true, camera_af: true, native_one_push: true }
    }

    fn warm(&self, lane: Lane) -> BoxFut<'_, ()> {
        Box::pin(self.http.warm(lane))
    }

    fn continuous(&self, lane: Lane, v: Velocity) -> BoxFut<'_, ()> {
        Box::pin(async move {
            // arg4 = tiempo máximo en segundos: hombre muerto en la cámara.
            self.ptz(lane, "start", "Continuously", [dahua_speed(v.pan), dahua_speed(v.tilt), dahua_speed(v.zoom)], Some(1))
                .await
        })
    }

    fn stop(&self, lane: Lane) -> BoxFut<'_, ()> {
        Box::pin(async move { self.ptz(lane, "stop", "Continuously", [0, 0, 0], Some(0)).await })
    }

    fn focus_move(&self, lane: Lane, speed: f32) -> BoxFut<'_, ()> {
        Box::pin(async move {
            let p = format!(
                "/cgi-bin/devVideoInput.cgi?action=adjustFocusContinuously&focus={}&zoom=-1",
                crate::util::fnum(speed.clamp(-1.0, 1.0))
            );
            self.http.get_ok(lane, &p).await.map(|_| ())
        })
    }

    fn focus_stop(&self, lane: Lane) -> BoxFut<'_, ()> {
        Box::pin(async move {
            self.http
                .get_ok(lane, "/cgi-bin/devVideoInput.cgi?action=adjustFocusContinuously&focus=0&zoom=-1")
                .await
                .map(|_| ())
        })
    }

    fn focus_absolute(&self, lane: Lane, pos: f32) -> BoxFut<'_, ()> {
        Box::pin(async move {
            // adjustFocus pide también el zoom: se reenvía el actual.
            let st = self.http.get_ok(lane, "/cgi-bin/devVideoInput.cgi?action=getFocusStatus").await?;
            let kv = dahua_kv(&st);
            let zoom = kv.get("status.Zoom").cloned().unwrap_or_else(|| "-1".into());
            let p = format!(
                "/cgi-bin/devVideoInput.cgi?action=adjustFocus&focus={}&zoom={zoom}",
                crate::util::fnum(pos.clamp(0.0, 1.0))
            );
            self.http.get_ok(lane, &p).await.map(|_| ())
        })
    }

    fn focus_status(&self, lane: Lane) -> BoxFut<'_, FocusStatus> {
        Box::pin(async move {
            let st = self.http.get_ok(lane, "/cgi-bin/devVideoInput.cgi?action=getFocusStatus").await?;
            let kv = dahua_kv(&st);
            Ok(FocusStatus {
                position: kv.get("status.Focus").and_then(|v| v.parse().ok()),
                moving: kv.get("status.Status").map(|s| s != "Normal"),
            })
        })
    }

    fn set_camera_af(&self, lane: Lane, on: bool) -> BoxFut<'_, ()> {
        Box::pin(async move {
            let mode = if on { 2 } else { 4 };
            let p = format!("/cgi-bin/configManager.cgi?action=setConfig&VideoInFocus[0][0].Mode={mode}");
            self.http.get_ok(lane, &p).await.map(|_| ())
        })
    }

    fn one_push(&self, lane: Lane) -> BoxFut<'_, ()> {
        Box::pin(async move {
            self.http.get_ok(lane, "/cgi-bin/devVideoInput.cgi?action=autoFocus").await.map(|_| ())
        })
    }

    fn goto_preset(&self, lane: Lane, token: &str) -> BoxFut<'_, ()> {
        let n = token.trim().parse::<i32>();
        Box::pin(async move {
            let n = n.map_err(|_| anyhow!("el preset debe ser un número"))?;
            self.ptz(lane, "start", "GotoPreset", [0, n, 0], None).await
        })
    }

    fn set_preset(&self, lane: Lane, token: &str, _name: &str) -> BoxFut<'_, String> {
        let t = token.trim().to_string();
        Box::pin(async move {
            let n = t.parse::<i32>().map_err(|_| anyhow!("el preset debe ser un número"))?;
            self.ptz(lane, "start", "SetPreset", [0, n, 0], None).await?;
            Ok(t)
        })
    }

    fn remove_preset(&self, lane: Lane, token: &str) -> BoxFut<'_, ()> {
        let n = token.trim().parse::<i32>();
        Box::pin(async move {
            let n = n.map_err(|_| anyhow!("el preset debe ser un número"))?;
            self.ptz(lane, "start", "ClearPreset", [0, n, 0], None).await
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn speeds_and_kv() {
        assert_eq!(dahua_speed(0.0), 0);
        assert_eq!(dahua_speed(0.01), 1);
        assert_eq!(dahua_speed(-1.0), -8);
        let kv = dahua_kv("status.Focus=0.25\r\nstatus.Zoom=0.5\r\nstatus.Status=Normal\r\n");
        assert_eq!(kv.get("status.Zoom").map(String::as_str), Some("0.5"));
    }

    #[test]
    fn form_overrides() {
        let mut o = BTreeMap::new();
        o.insert("Focus_Near".to_string(), 12);
        let f = FormBackend::new("h", 80, "u", "p", &o);
        assert_eq!(f.code("focus_near").unwrap(), 12);
        assert_eq!(f.code("zoom_in").unwrap(), 13);
    }
}
