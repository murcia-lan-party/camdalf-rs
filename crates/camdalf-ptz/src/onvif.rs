//! Cliente ONVIF SOAP mínimo: plantillas de texto en el camino crítico,
//! roxmltree solo para leer respuestas.

use crate::auth::{wsse_header, HttpAuth};
use crate::backend::{Backend, BoxFut, FocusStatus, Lane, LANES};
use crate::http::{split_http_url, HttpConn, Response};
use crate::state::{ActiveBackend, DeviceInfo, EncoderInfo, Preset, PtzCaps};
use crate::util::{fnum, format_utc, unix_now_offset, xml_escape};
use crate::xml::{self, Edits, SoapFault};
use anyhow::{anyhow, bail, Context, Result};
use camdalf_core::{FocusCaps, Velocity};
use parking_lot::{Mutex, RwLock};
use roxmltree::Document;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::time::{Duration, Instant};
use tracing::{debug, info, warn};

pub const DEVICE_PATH: &str = "/onvif/device_service";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Service {
    Device,
    Media,
    Ptz,
    Imaging,
}

#[derive(Debug, Clone)]
struct Paths {
    device: String,
    media: String,
    ptz: String,
    imaging: Option<String>,
}

impl Default for Paths {
    fn default() -> Self {
        Paths {
            device: DEVICE_PATH.into(),
            media: DEVICE_PATH.into(),
            ptz: DEVICE_PATH.into(),
            imaging: None,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct ProfileInfo {
    pub token: String,
    pub name: String,
    pub video_source_token: Option<String>,
    pub has_ptz: bool,
}

/// Lo que ofrece el servicio Imaging para el foco.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ImagingFocus {
    pub continuous: bool,
    /// Rango de velocidad continua (máximo absoluto).
    pub continuous_speed_max: f32,
    pub absolute: Option<(f32, f32)>,
    pub absolute_speed: Option<f32>,
    pub af_modes: Vec<String>,
    pub once_after_move: bool,
}

pub struct OnvifClient {
    pub host: String,
    pub port: u16,
    user: String,
    pass: String,
    clock_offset: AtomicI64,
    paths: RwLock<Paths>,
    lanes: [tokio::sync::Mutex<(HttpConn, HttpAuth)>; LANES],
    pub fast_timeout: Duration,
    pub slow_timeout: Duration,
    /// Tokens elegidos tras GetProfiles.
    pub ptz_token: RwLock<Option<String>>,
    pub video_source: RwLock<Option<String>>,
    pub imaging_focus: RwLock<ImagingFocus>,
    /// tptz:Stop falló con un fallo SOAP: usar velocidad cero directamente.
    stop_faulted: AtomicBool,
    last_sent: Mutex<Velocity>,
    focus_moving: AtomicBool,
}

impl OnvifClient {
    pub fn new(host: &str, port: u16, user: &str, pass: &str) -> Self {
        let lane = || tokio::sync::Mutex::new((HttpConn::new(host, port), HttpAuth::Unknown));
        OnvifClient {
            host: host.to_string(),
            port,
            user: user.to_string(),
            pass: pass.to_string(),
            clock_offset: AtomicI64::new(0),
            paths: RwLock::new(Paths::default()),
            lanes: [lane(), lane(), lane(), lane()],
            fast_timeout: Duration::from_secs(3),
            slow_timeout: Duration::from_secs(15),
            ptz_token: RwLock::new(None),
            video_source: RwLock::new(None),
            imaging_focus: RwLock::new(ImagingFocus::default()),
            stop_faulted: AtomicBool::new(false),
            last_sent: Mutex::new(Velocity::ZERO),
            focus_moving: AtomicBool::new(false),
        }
    }

    pub fn clock_offset(&self) -> i64 {
        self.clock_offset.load(Ordering::Relaxed)
    }

    fn path(&self, s: Service) -> Result<String> {
        let p = self.paths.read();
        Ok(match s {
            Service::Device => p.device.clone(),
            Service::Media => p.media.clone(),
            Service::Ptz => p.ptz.clone(),
            Service::Imaging => p.imaging.clone().ok_or_else(|| anyhow!("la cámara no anuncia servicio Imaging"))?,
        })
    }

    pub fn has_imaging(&self) -> bool {
        self.paths.read().imaging.is_some()
    }

    fn envelope(&self, body: &str, auth: bool) -> String {
        let header = if auth && !self.user.is_empty() {
            let (secs, ms) = unix_now_offset(self.clock_offset());
            wsse_header(&self.user, &self.pass, &format_utc(secs, ms))
        } else {
            String::new()
        };
        format!(
            concat!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>",
                "<s:Envelope xmlns:s=\"http://www.w3.org/2003/05/soap-envelope\" ",
                "xmlns:tt=\"http://www.onvif.org/ver10/schema\" ",
                "xmlns:tds=\"http://www.onvif.org/ver10/device/wsdl\" ",
                "xmlns:trt=\"http://www.onvif.org/ver10/media/wsdl\" ",
                "xmlns:tptz=\"http://www.onvif.org/ver20/ptz/wsdl\" ",
                "xmlns:timg=\"http://www.onvif.org/ver20/imaging/wsdl\">",
                "{}<s:Body>{}</s:Body></s:Envelope>"
            ),
            header, body
        )
    }

    /// Llamada SOAP. Devuelve el texto de la respuesta 200 o un error
    /// (`SoapFault` si la cámara contestó con un fallo).
    pub async fn call(&self, lane: Lane, svc: Service, body: &str, timeout: Duration) -> Result<String> {
        self.call_inner(lane, svc, body, timeout, true).await
    }

    async fn call_inner(&self, lane: Lane, svc: Service, body: &str, timeout: Duration, auth: bool) -> Result<String> {
        let path = self.path(svc)?;
        let content_type = format!("application/soap+xml; charset=utf-8; action=\"{}\"", soap_action(body));
        let started = Instant::now();
        let mut guard = self.lanes[lane as usize].lock().await;
        let (conn, http_auth) = &mut *guard;
        let mut resp: Response;
        let mut tries = 0;
        loop {
            tries += 1;
            let env = self.envelope(body, auth);
            let mut headers: Vec<(&str, &str)> = vec![("Content-Type", content_type.as_str())];
            let authz = http_auth.header("POST", &path, &self.user, &self.pass);
            if let Some(a) = authz.as_deref() {
                headers.push(("Authorization", a));
            }
            resp = conn.request("POST", &path, &headers, env.as_bytes(), timeout).await?;
            // Algunos firmwares exigen además autenticación HTTP: se aprende
            // una vez por conexión y luego se envía de forma preventiva.
            if resp.status == 401 && tries < 3 && http_auth.learn(resp.headers_named("www-authenticate")) {
                continue;
            }
            break;
        }
        drop(guard);
        debug!(op = soap_action(body), ms = started.elapsed().as_millis() as u64, status = resp.status, "ONVIF");
        if resp.status == 200 {
            return Ok(resp.text());
        }
        let text = resp.text();
        if let Ok(doc) = Document::parse(&text) {
            if let Some(f) = xml::fault(&doc, resp.status) {
                return Err(f.into());
            }
        }
        if resp.status == 404 && svc != Service::Device && path != DEVICE_PATH {
            // XAddr anunciada pero inexistente: probar el servicio de dispositivo.
            warn!("{path} devuelve 404; uso {DEVICE_PATH}");
            {
                let mut p = self.paths.write();
                match svc {
                    Service::Media => p.media = DEVICE_PATH.into(),
                    Service::Ptz => p.ptz = DEVICE_PATH.into(),
                    Service::Imaging => p.imaging = Some(DEVICE_PATH.into()),
                    Service::Device => {}
                }
            }
            return Box::pin(self.call_inner(lane, svc, body, timeout, auth)).await;
        }
        Err(SoapFault {
            code: format!("HTTP {}", resp.status),
            reason: text.chars().take(200).collect(),
            http_status: resp.status,
        }
        .into())
    }

    pub async fn warm(&self, lane: Lane) -> Result<()> {
        let mut g = self.lanes[lane as usize].lock().await;
        if g.0.idle_for() > Duration::from_secs(10) || !g.0.is_open() {
            drop(g);
            // Petición sin autenticación y barata: mantiene viva la conexión.
            self.call_inner(lane, Service::Device, "<tds:GetSystemDateAndTime/>", self.fast_timeout, false)
                .await?;
        } else {
            g.0.ensure_open().await?;
        }
        Ok(())
    }

    // ------------------------------------------------------------ dispositivo

    /// Lee la hora de la cámara y guarda el desfase para el UsernameToken.
    pub async fn sync_clock(&self, lane: Lane) -> Result<i64> {
        let t0 = std::time::SystemTime::now();
        let text = self
            .call_inner(lane, Service::Device, "<tds:GetSystemDateAndTime/>", self.fast_timeout, false)
            .await?;
        let doc = Document::parse(&text)?;
        let root = doc.root();
        let utc = xml::first(root, "UTCDateTime").ok_or_else(|| anyhow!("GetSystemDateAndTime sin UTCDateTime"))?;
        let n = |names: &[&str]| -> Option<u32> { xml::path_text(utc, names)?.parse().ok() };
        let c = crate::util::Civil {
            year: n(&["Date", "Year"]).ok_or_else(|| anyhow!("fecha incompleta"))? as i64,
            month: n(&["Date", "Month"]).unwrap_or(1),
            day: n(&["Date", "Day"]).unwrap_or(1),
            hour: n(&["Time", "Hour"]).unwrap_or(0),
            minute: n(&["Time", "Minute"]).unwrap_or(0),
            second: n(&["Time", "Second"]).unwrap_or(0),
        };
        let cam = crate::util::unix_from_civil(&c);
        let local = t0.duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs() as i64;
        let off = cam - local;
        self.clock_offset.store(off, Ordering::Relaxed);
        if off.abs() > 5 {
            info!("reloj de la cámara desfasado {off} s; se compensa en WS-Security");
        }
        Ok(off)
    }

    /// GetCapabilities (y GetServices como respaldo). Las XAddr se usan solo
    /// por su ruta: el host y puerto son siempre los configurados.
    pub async fn discover_services(&self, lane: Lane) -> Result<()> {
        let mut found = Paths::default();
        let mut any = false;
        let caps = self
            .call(lane, Service::Device, "<tds:GetCapabilities><tds:Category>All</tds:Category></tds:GetCapabilities>", self.fast_timeout)
            .await;
        match caps {
            Ok(text) => {
                let doc = Document::parse(&text)?;
                let c = xml::first(doc.root(), "Capabilities").ok_or_else(|| anyhow!("respuesta sin Capabilities"))?;
                for (name, slot) in [("Device", 0), ("Media", 1), ("PTZ", 2), ("Imaging", 3)] {
                    if let Some(x) = xml::child(c, name).and_then(|n| xml::child(n, "XAddr")).map(xml::text_of) {
                        if let Some(p) = self.rewrite(&x) {
                            any = true;
                            set_slot(&mut found, slot, p);
                        }
                    }
                }
            }
            Err(e) => debug!("GetCapabilities falló: {e:#}"),
        }
        if !any {
            let text = self
                .call(lane, Service::Device, "<tds:GetServices><tds:IncludeCapability>false</tds:IncludeCapability></tds:GetServices>", self.fast_timeout)
                .await?;
            let doc = Document::parse(&text)?;
            for s in xml::all(doc.root(), "Service") {
                let ns = xml::first_text(s, "Namespace").unwrap_or_default();
                let x = xml::first_text(s, "XAddr").unwrap_or_default();
                let slot = match ns.as_str() {
                    xml::NS_TDS => 0,
                    xml::NS_TRT => 1,
                    xml::NS_TPTZ => 2,
                    xml::NS_TIMG => 3,
                    _ => continue,
                };
                if let Some(p) = self.rewrite(&x) {
                    set_slot(&mut found, slot, p);
                }
            }
        }
        debug!(?found, "servicios ONVIF");
        *self.paths.write() = found;
        Ok(())
    }

    fn rewrite(&self, xaddr: &str) -> Option<String> {
        let first = xaddr.split_whitespace().next()?;
        let (h, p, path) = split_http_url(first)?;
        if h != self.host || p != self.port {
            debug!("XAddr {first} apunta a {h}:{p}; uso {}:{}", self.host, self.port);
        }
        Some(path)
    }

    pub async fn device_info(&self, lane: Lane) -> Result<DeviceInfo> {
        let text = self.call(lane, Service::Device, "<tds:GetDeviceInformation/>", self.fast_timeout).await?;
        let doc = Document::parse(&text)?;
        let r = doc.root();
        let t = |k: &str| xml::first_text(r, k).unwrap_or_default();
        Ok(DeviceInfo {
            manufacturer: t("Manufacturer"),
            model: t("Model"),
            firmware: t("FirmwareVersion"),
            serial: t("SerialNumber"),
            hardware_id: t("HardwareId"),
        })
    }

    // ------------------------------------------------------------ media

    pub async fn profiles(&self, lane: Lane) -> Result<Vec<ProfileInfo>> {
        let text = self.call(lane, Service::Media, "<trt:GetProfiles/>", self.fast_timeout).await?;
        let doc = Document::parse(&text)?;
        let mut out = Vec::new();
        for p in xml::all(doc.root(), "Profiles") {
            out.push(ProfileInfo {
                token: p.attribute("token").unwrap_or_default().to_string(),
                name: xml::child(p, "Name").map(xml::text_of).unwrap_or_default(),
                video_source_token: xml::child(p, "VideoSourceConfiguration")
                    .and_then(|v| xml::child(v, "SourceToken"))
                    .map(xml::text_of)
                    .filter(|s| !s.is_empty()),
                has_ptz: xml::child(p, "PTZConfiguration").is_some(),
            });
        }
        if out.is_empty() {
            bail!("la cámara no devuelve perfiles de medios");
        }
        Ok(out)
    }

    pub async fn video_sources(&self, lane: Lane) -> Result<Vec<String>> {
        let text = self.call(lane, Service::Media, "<trt:GetVideoSources/>", self.fast_timeout).await?;
        let doc = Document::parse(&text)?;
        Ok(xml::all(doc.root(), "VideoSources")
            .filter_map(|n| n.attribute("token").map(str::to_string))
            .collect())
    }

    pub async fn stream_uri(&self, lane: Lane, token: &str) -> Result<String> {
        let body = format!(
            concat!(
                "<trt:GetStreamUri><trt:StreamSetup><tt:Stream>RTP-Unicast</tt:Stream>",
                "<tt:Transport><tt:Protocol>RTSP</tt:Protocol></tt:Transport></trt:StreamSetup>",
                "<trt:ProfileToken>{}</trt:ProfileToken></trt:GetStreamUri>"
            ),
            xml_escape(token)
        );
        let text = self.call(lane, Service::Media, &body, self.fast_timeout).await?;
        let doc = Document::parse(&text)?;
        xml::first_text(doc.root(), "Uri").ok_or_else(|| anyhow!("GetStreamUri sin URI"))
    }

    pub async fn snapshot_uri(&self, lane: Lane, token: &str) -> Result<String> {
        let body = format!("<trt:GetSnapshotUri><trt:ProfileToken>{}</trt:ProfileToken></trt:GetSnapshotUri>", xml_escape(token));
        let text = self.call(lane, Service::Media, &body, self.fast_timeout).await?;
        let doc = Document::parse(&text)?;
        xml::first_text(doc.root(), "Uri").ok_or_else(|| anyhow!("GetSnapshotUri sin URI"))
    }

    pub async fn encoders(&self, lane: Lane) -> Result<Vec<EncoderInfo>> {
        let text = self.call(lane, Service::Media, "<trt:GetVideoEncoderConfigurations/>", self.fast_timeout).await?;
        let doc = Document::parse(&text)?;
        Ok(xml::all(doc.root(), "Configurations").map(parse_encoder).collect())
    }

    async fn encoder_raw(&self, lane: Lane, token: &str) -> Result<String> {
        let body = format!(
            "<trt:GetVideoEncoderConfiguration><trt:ConfigurationToken>{}</trt:ConfigurationToken></trt:GetVideoEncoderConfiguration>",
            xml_escape(token)
        );
        self.call(lane, Service::Media, &body, self.fast_timeout).await
    }

    /// Cambia GovLength y/o FPS (leer-modificar-escribir) y devuelve lo que
    /// la cámara dice tener después.
    pub async fn set_encoder(&self, lane: Lane, token: &str, gov: Option<u32>, fps: Option<u32>) -> Result<EncoderInfo> {
        let text = self.encoder_raw(lane, token).await?;
        let doc = Document::parse(&text)?;
        let cfg = xml::first(doc.root(), "Configuration").ok_or_else(|| anyhow!("configuración {token} no encontrada"))?;
        let mut edits = Edits::default();
        let mut gov_path = None;
        if let Some(g) = gov {
            let n = xml::first(cfg, "GovLength").ok_or_else(|| anyhow!("la configuración no tiene GovLength"))?;
            let p = rel_path(cfg, n);
            edits = edits.text(&p, g.to_string());
            gov_path = Some(p);
        }
        if let Some(f) = fps {
            let n = xml::first(cfg, "FrameRateLimit").ok_or_else(|| anyhow!("la configuración no tiene FrameRateLimit"))?;
            edits = edits.text(&rel_path(cfg, n), f.to_string());
        }
        let ser = xml::serialize(cfg, &edits);
        if let Some(p) = gov_path {
            if !edits.was_applied(&p) {
                bail!("no se pudo editar GovLength");
            }
        }
        let body = format!(
            "<trt:SetVideoEncoderConfiguration>{ser}<trt:ForcePersistence>true</trt:ForcePersistence></trt:SetVideoEncoderConfiguration>"
        );
        self.call(lane, Service::Media, &body, self.slow_timeout).await?;
        let back = self.encoder_raw(lane, token).await?;
        let doc = Document::parse(&back)?;
        let cfg = xml::first(doc.root(), "Configuration").ok_or_else(|| anyhow!("relectura sin configuración"))?;
        Ok(parse_encoder(cfg))
    }

    // ------------------------------------------------------------ PTZ

    fn token(&self) -> Result<String> {
        self.ptz_token.read().clone().ok_or_else(|| anyhow!("sin perfil PTZ"))
    }

    pub async fn continuous_move(&self, lane: Lane, v: Velocity, timeout_s: u32) -> Result<()> {
        let token = self.token()?;
        let prev = *self.last_sent.lock();
        let mut vel = String::new();
        // Un eje que estaba y sigue a cero se omite: en firmware XM mandar
        // pan y zoom a la vez hace que solo se mueva el zoom.
        if !v.pan_tilt_zero() || !prev.pan_tilt_zero() {
            vel.push_str(&format!("<tt:PanTilt x=\"{}\" y=\"{}\"/>", fnum(v.pan), fnum(v.tilt)));
        }
        if v.zoom != 0.0 || prev.zoom != 0.0 || vel.is_empty() {
            vel.push_str(&format!("<tt:Zoom x=\"{}\"/>", fnum(v.zoom)));
        }
        let body = format!(
            "<tptz:ContinuousMove><tptz:ProfileToken>{}</tptz:ProfileToken><tptz:Velocity>{vel}</tptz:Velocity><tptz:Timeout>PT{timeout_s}S</tptz:Timeout></tptz:ContinuousMove>",
            xml_escape(&token)
        );
        self.call(lane, Service::Ptz, &body, self.fast_timeout).await?;
        *self.last_sent.lock() = v;
        Ok(())
    }

    /// Stop explícito; si la cámara lo rechaza, velocidad cero.
    pub async fn ptz_stop(&self, lane: Lane) -> Result<()> {
        let token = self.token()?;
        if !self.stop_faulted.load(Ordering::Relaxed) {
            let body = format!(
                "<tptz:Stop><tptz:ProfileToken>{}</tptz:ProfileToken><tptz:PanTilt>true</tptz:PanTilt><tptz:Zoom>true</tptz:Zoom></tptz:Stop>",
                xml_escape(&token)
            );
            match self.call(lane, Service::Ptz, &body, self.fast_timeout).await {
                Ok(_) => {
                    *self.last_sent.lock() = Velocity::ZERO;
                    return Ok(());
                }
                Err(e) if e.downcast_ref::<SoapFault>().is_some() => {
                    warn!("tptz:Stop rechazado ({e}); se usará velocidad cero");
                    self.stop_faulted.store(true, Ordering::Relaxed);
                }
                Err(e) => return Err(e),
            }
        }
        let body = format!(
            "<tptz:ContinuousMove><tptz:ProfileToken>{}</tptz:ProfileToken><tptz:Velocity><tt:PanTilt x=\"0\" y=\"0\"/><tt:Zoom x=\"0\"/></tptz:Velocity></tptz:ContinuousMove>",
            xml_escape(&token)
        );
        self.call(lane, Service::Ptz, &body, self.fast_timeout).await?;
        *self.last_sent.lock() = Velocity::ZERO;
        Ok(())
    }

    pub async fn absolute_move(&self, lane: Lane, pan: f32, tilt: f32, zoom: f32) -> Result<()> {
        let body = format!(
            "<tptz:AbsoluteMove><tptz:ProfileToken>{}</tptz:ProfileToken><tptz:Position><tt:PanTilt x=\"{}\" y=\"{}\"/><tt:Zoom x=\"{}\"/></tptz:Position></tptz:AbsoluteMove>",
            xml_escape(&self.token()?),
            fnum(pan),
            fnum(tilt),
            fnum(zoom)
        );
        self.call(lane, Service::Ptz, &body, self.slow_timeout).await.map(|_| ())
    }

    pub async fn goto_home(&self, lane: Lane) -> Result<()> {
        let body = format!(
            "<tptz:GotoHomePosition><tptz:ProfileToken>{}</tptz:ProfileToken></tptz:GotoHomePosition>",
            xml_escape(&self.token()?)
        );
        self.call(lane, Service::Ptz, &body, self.slow_timeout).await.map(|_| ())
    }

    pub async fn presets(&self, lane: Lane) -> Result<Vec<Preset>> {
        let body = format!("<tptz:GetPresets><tptz:ProfileToken>{}</tptz:ProfileToken></tptz:GetPresets>", xml_escape(&self.token()?));
        let text = self.call(lane, Service::Ptz, &body, self.slow_timeout).await?;
        let doc = Document::parse(&text)?;
        Ok(xml::all(doc.root(), "Preset")
            .map(|p| {
                let token = p.attribute("token").unwrap_or_default().to_string();
                let name = xml::child(p, "Name").map(xml::text_of).filter(|s| !s.is_empty()).unwrap_or_else(|| token.clone());
                Preset { token, name }
            })
            .collect())
    }

    pub async fn goto_preset(&self, lane: Lane, token: &str) -> Result<()> {
        let body = format!(
            "<tptz:GotoPreset><tptz:ProfileToken>{}</tptz:ProfileToken><tptz:PresetToken>{}</tptz:PresetToken></tptz:GotoPreset>",
            xml_escape(&self.token()?),
            xml_escape(token)
        );
        self.call(lane, Service::Ptz, &body, self.slow_timeout).await.map(|_| ())
    }

    pub async fn set_preset(&self, lane: Lane, token: &str, name: &str) -> Result<String> {
        let tok = if token.is_empty() { String::new() } else { format!("<tptz:PresetToken>{}</tptz:PresetToken>", xml_escape(token)) };
        let body = format!(
            "<tptz:SetPreset><tptz:ProfileToken>{}</tptz:ProfileToken><tptz:PresetName>{}</tptz:PresetName>{tok}</tptz:SetPreset>",
            xml_escape(&self.token()?),
            xml_escape(name)
        );
        let text = self.call(lane, Service::Ptz, &body, self.slow_timeout).await?;
        let doc = Document::parse(&text)?;
        Ok(xml::first_text(doc.root(), "PresetToken").unwrap_or_else(|| token.to_string()))
    }

    pub async fn remove_preset(&self, lane: Lane, token: &str) -> Result<()> {
        let body = format!(
            "<tptz:RemovePreset><tptz:ProfileToken>{}</tptz:ProfileToken><tptz:PresetToken>{}</tptz:PresetToken></tptz:RemovePreset>",
            xml_escape(&self.token()?),
            xml_escape(token)
        );
        self.call(lane, Service::Ptz, &body, self.slow_timeout).await.map(|_| ())
    }

    /// Capacidades PTZ deducidas de GetNodes (o supuestas si falla).
    pub async fn ptz_caps(&self, lane: Lane) -> PtzCaps {
        let assumed = PtzCaps { continuous: true, absolute: true, home: true, presets: true };
        let Ok(text) = self.call(lane, Service::Ptz, "<tptz:GetNodes/>", self.fast_timeout).await else {
            return assumed;
        };
        let Ok(doc) = Document::parse(&text) else { return assumed };
        let Some(node) = xml::first(doc.root(), "PTZNode") else { return assumed };
        let spaces = xml::child(node, "SupportedPTZSpaces");
        let has = |n: &str| spaces.map(|s| xml::child(s, n).is_some()).unwrap_or(true);
        PtzCaps {
            continuous: has("ContinuousPanTiltVelocitySpace") || has("ContinuousZoomVelocitySpace"),
            absolute: has("AbsolutePanTiltPositionSpace"),
            home: xml::child(node, "HomeSupported").map(|n| xml::text_of(n) != "false").unwrap_or(true),
            presets: xml::child(node, "MaximumNumberOfPresets").map(|n| xml::text_of(n) != "0").unwrap_or(true),
        }
    }

    // ------------------------------------------------------------ imaging

    fn vs(&self) -> Result<String> {
        self.video_source.read().clone().ok_or_else(|| anyhow!("sin VideoSourceToken"))
    }

    /// Lee GetOptions y GetMoveOptions para rellenar las capacidades de foco.
    pub async fn probe_imaging(&self, lane: Lane) -> Result<ImagingFocus> {
        let vs = xml_escape(&self.vs()?);
        let mut f = ImagingFocus::default();
        let body = format!("<timg:GetMoveOptions><timg:VideoSourceToken>{vs}</timg:VideoSourceToken></timg:GetMoveOptions>");
        match self.call(lane, Service::Imaging, &body, self.fast_timeout).await {
            Ok(text) => {
                let doc = Document::parse(&text)?;
                let mo = xml::first(doc.root(), "MoveOptions");
                if let Some(mo) = mo {
                    if let Some(c) = xml::child(mo, "Continuous") {
                        f.continuous = true;
                        f.continuous_speed_max = range(c, "Speed").map(|(a, b)| a.abs().max(b.abs())).unwrap_or(1.0);
                    }
                    if let Some(a) = xml::child(mo, "Absolute") {
                        f.absolute = range(a, "Position");
                        f.absolute_speed = range(a, "Speed").map(|(_, b)| b);
                    }
                }
            }
            Err(e) => debug!("GetMoveOptions falló: {e:#}"),
        }
        let body = format!("<timg:GetOptions><timg:VideoSourceToken>{vs}</timg:VideoSourceToken></timg:GetOptions>");
        match self.call(lane, Service::Imaging, &body, self.fast_timeout).await {
            Ok(text) => {
                let doc = Document::parse(&text)?;
                if let Some(focus) = xml::first(doc.root(), "Focus") {
                    f.af_modes = xml::all(focus, "AutoFocusModes")
                        .flat_map(|n| xml::text_of(n).split_whitespace().map(str::to_string).collect::<Vec<_>>())
                        .collect();
                    f.once_after_move = xml::all(focus, "AFModes").any(|n| xml::text_of(n).contains("OnceAfterMove"));
                }
            }
            Err(e) => debug!("GetOptions falló: {e:#}"),
        }
        *self.imaging_focus.write() = f.clone();
        Ok(f)
    }

    pub async fn imaging_settings_raw(&self, lane: Lane) -> Result<String> {
        let body = format!(
            "<timg:GetImagingSettings><timg:VideoSourceToken>{}</timg:VideoSourceToken></timg:GetImagingSettings>",
            xml_escape(&self.vs()?)
        );
        self.call(lane, Service::Imaging, &body, self.fast_timeout).await
    }

    pub async fn camera_af_mode(&self, lane: Lane) -> Result<Option<bool>> {
        let text = self.imaging_settings_raw(lane).await?;
        let doc = Document::parse(&text)?;
        Ok(xml::first(doc.root(), "ImagingSettings")
            .and_then(|s| xml::path_text(s, &["Focus", "AutoFocusMode"]))
            .map(|m| m.eq_ignore_ascii_case("AUTO")))
    }

    /// Leer-modificar-escribir del bloque completo: muchos firmwares
    /// reinician los campos que se omiten.
    pub async fn set_af_mode(&self, lane: Lane, auto: bool) -> Result<()> {
        let text = self.imaging_settings_raw(lane).await?;
        let doc = Document::parse(&text)?;
        let settings = xml::first(doc.root(), "ImagingSettings").ok_or_else(|| anyhow!("GetImagingSettings vacío"))?;
        let mode = if auto { "AUTO" } else { "MANUAL" };
        let mut edits = Edits::default();
        if xml::path(settings, &["Focus", "AutoFocusMode"]).is_some() {
            edits = edits.text("Focus/AutoFocusMode", mode);
        } else if xml::child(settings, "Focus").is_some() {
            edits.append.insert("Focus".into(), format!("<tt:AutoFocusMode>{mode}</tt:AutoFocusMode>"));
        } else {
            edits.append.insert(String::new(), format!("<tt:Focus><tt:AutoFocusMode>{mode}</tt:AutoFocusMode></tt:Focus>"));
        }
        let ser = xml::serialize(settings, &edits);
        let body = format!(
            "<timg:SetImagingSettings><timg:VideoSourceToken>{}</timg:VideoSourceToken>{ser}<timg:ForcePersistence>false</timg:ForcePersistence></timg:SetImagingSettings>",
            xml_escape(&self.vs()?)
        );
        self.call(lane, Service::Imaging, &body, self.fast_timeout).await.map(|_| ())
    }

    pub async fn focus_continuous(&self, lane: Lane, speed: f32) -> Result<()> {
        let max = self.imaging_focus.read().continuous_speed_max.max(f32::EPSILON);
        let body = format!(
            "<timg:Move><timg:VideoSourceToken>{}</timg:VideoSourceToken><timg:Focus><tt:Continuous><tt:Speed>{}</tt:Speed></tt:Continuous></timg:Focus></timg:Move>",
            xml_escape(&self.vs()?),
            fnum(speed.clamp(-1.0, 1.0) * max)
        );
        self.call(lane, Service::Imaging, &body, self.fast_timeout).await?;
        self.focus_moving.store(true, Ordering::Relaxed);
        Ok(())
    }

    pub async fn focus_abs(&self, lane: Lane, pos01: f32) -> Result<()> {
        let f = self.imaging_focus.read().clone();
        let (lo, hi) = f.absolute.ok_or_else(|| anyhow!("la cámara no admite foco absoluto"))?;
        let p = lo + pos01.clamp(0.0, 1.0) * (hi - lo);
        let speed = f.absolute_speed.map(|s| format!("<tt:Speed>{}</tt:Speed>", fnum(s))).unwrap_or_default();
        let body = format!(
            "<timg:Move><timg:VideoSourceToken>{}</timg:VideoSourceToken><timg:Focus><tt:Absolute><tt:Position>{}</tt:Position>{speed}</tt:Absolute></timg:Focus></timg:Move>",
            xml_escape(&self.vs()?),
            fnum(p)
        );
        self.call(lane, Service::Imaging, &body, self.fast_timeout).await.map(|_| ())
    }

    pub async fn imaging_stop(&self, lane: Lane) -> Result<()> {
        let body = format!("<timg:Stop><timg:VideoSourceToken>{}</timg:VideoSourceToken></timg:Stop>", xml_escape(&self.vs()?));
        self.call(lane, Service::Imaging, &body, self.fast_timeout).await?;
        self.focus_moving.store(false, Ordering::Relaxed);
        Ok(())
    }

    pub async fn imaging_status(&self, lane: Lane) -> Result<FocusStatus> {
        let body = format!("<timg:GetStatus><timg:VideoSourceToken>{}</timg:VideoSourceToken></timg:GetStatus>", xml_escape(&self.vs()?));
        let text = self.call(lane, Service::Imaging, &body, self.fast_timeout).await?;
        let doc = Document::parse(&text)?;
        let fs = xml::first(doc.root(), "FocusStatus20").or_else(|| xml::first(doc.root(), "FocusStatus"));
        let Some(fs) = fs else { return Ok(FocusStatus::default()) };
        let raw: Option<f32> = xml::child(fs, "Position").and_then(|n| xml::text_of(n).parse().ok());
        let moving = xml::child(fs, "MoveStatus").map(xml::text_of).and_then(|s| match s.as_str() {
            "MOVING" => Some(true),
            "IDLE" => Some(false),
            _ => None,
        });
        let range = self.imaging_focus.read().absolute;
        let position = match (raw, range) {
            (Some(p), Some((lo, hi))) if hi > lo => Some(((p - lo) / (hi - lo)).clamp(0.0, 1.0)),
            _ => None,
        };
        Ok(FocusStatus { position, moving })
    }

    /// Descarga una URL HTTP de la cámara (instantánea) con Basic/Digest.
    /// Se usa siempre el host configurado; si el puerto anunciado no
    /// responde (IP/puerto viejos), se reintenta con el puerto ONVIF.
    pub async fn http_get(&self, url: &str, timeout: Duration) -> Result<Vec<u8>> {
        match http_get_auth(url, Some(&self.host), &self.user, &self.pass, timeout).await {
            Ok(b) => Ok(b),
            Err(e) => {
                let Some((_, port, path)) = split_http_url(url) else { return Err(e) };
                if port == self.port {
                    return Err(e);
                }
                debug!("instantánea en el puerto {port} falló ({e:#}); pruebo {}", self.port);
                let alt = format!("http://{}:{}{}", self.host, self.port, path);
                http_get_auth(&alt, None, &self.user, &self.pass, timeout).await
            }
        }
    }
}

/// GET con autenticación aprendida del 401. `force_host` sustituye el host.
pub async fn http_get_auth(url: &str, force_host: Option<&str>, user: &str, pass: &str, timeout: Duration) -> Result<Vec<u8>> {
    let (mut host, port, path) = split_http_url(url).ok_or_else(|| anyhow!("URL no HTTP: {url}"))?;
    if let Some(h) = force_host {
        host = h.to_string();
    }
    let mut conn = HttpConn::new(&host, port);
    let mut auth = HttpAuth::Unknown;
    for _ in 0..3 {
        let a = auth.header("GET", &path, user, pass);
        let mut headers = Vec::new();
        if let Some(a) = a.as_deref() {
            headers.push(("Authorization", a));
        }
        let r = conn.request("GET", &path, &headers, &[], timeout).await?;
        match r.status {
            200 => return Ok(r.body),
            401 if auth.learn(r.headers_named("www-authenticate")) => continue,
            s => bail!("HTTP {s} al descargar {path}"),
        }
    }
    bail!("autenticación rechazada en {path}")
}

fn set_slot(p: &mut Paths, slot: u8, path: String) {
    match slot {
        0 => p.device = path,
        1 => p.media = path,
        2 => p.ptz = path,
        _ => p.imaging = Some(path),
    }
}

fn range(n: roxmltree::Node, name: &str) -> Option<(f32, f32)> {
    let r = xml::child(n, name)?;
    let min = xml::child(r, "Min")?.text().map(str::trim)?.parse().ok()?;
    let max = xml::child(r, "Max")?.text().map(str::trim)?.parse().ok()?;
    Some((min, max))
}

fn rel_path(root: roxmltree::Node, n: roxmltree::Node) -> String {
    let mut names = Vec::new();
    let mut cur = Some(n);
    while let Some(c) = cur {
        if c == root {
            break;
        }
        names.push(c.tag_name().name().to_string());
        cur = c.parent();
    }
    names.reverse();
    names.join("/")
}

fn parse_encoder(c: roxmltree::Node) -> EncoderInfo {
    let num = |names: &[&str]| xml::path_text(c, names).and_then(|s| s.parse::<f32>().ok());
    EncoderInfo {
        token: c.attribute("token").unwrap_or_default().to_string(),
        name: xml::path_text(c, &["Name"]).unwrap_or_default(),
        encoding: xml::path_text(c, &["Encoding"]).unwrap_or_default(),
        width: num(&["Resolution", "Width"]).unwrap_or(0.0) as u32,
        height: num(&["Resolution", "Height"]).unwrap_or(0.0) as u32,
        fps: num(&["RateControl", "FrameRateLimit"]).map(|v| v as u32),
        gov_length: xml::first_text(c, "GovLength").and_then(|s| s.parse().ok()),
        bitrate_kbps: num(&["RateControl", "BitrateLimit"]).map(|v| v as u32),
        quality: num(&["Quality"]),
    }
}

/// "tptz:ContinuousMove" -> "http://www.onvif.org/ver20/ptz/wsdl/ContinuousMove".
fn soap_action(body: &str) -> String {
    let tag = body
        .trim_start()
        .strip_prefix('<')
        .map(|s| s.split(|c: char| c == '>' || c == '/' || c.is_whitespace()).next().unwrap_or(""))
        .unwrap_or("");
    let (prefix, op) = tag.split_once(':').unwrap_or(("", tag));
    let ns = match prefix {
        "tds" => xml::NS_TDS,
        "trt" => xml::NS_TRT,
        "tptz" => xml::NS_TPTZ,
        "timg" => xml::NS_TIMG,
        _ => "",
    };
    format!("{ns}/{op}")
}

/// Backend ONVIF: movimiento por PTZ, foco por Imaging.
pub struct OnvifBackend {
    pub client: std::sync::Arc<OnvifClient>,
    /// Segundos de Timeout en ContinuousMove (hombre muerto en la cámara).
    pub deadman_s: u32,
}

impl Backend for OnvifBackend {
    fn kind(&self) -> ActiveBackend {
        ActiveBackend::Onvif
    }

    fn refresh_interval(&self) -> Option<Duration> {
        Some(Duration::from_millis(400))
    }

    fn focus_caps(&self) -> FocusCaps {
        if !self.client.has_imaging() || self.client.video_source.read().is_none() {
            return FocusCaps::default();
        }
        let f = self.client.imaging_focus.read();
        let auto = f.af_modes.iter().any(|m| m == "AUTO");
        let manual = f.af_modes.iter().any(|m| m == "MANUAL");
        FocusCaps {
            continuous: f.continuous,
            absolute: f.absolute.is_some(),
            camera_af: auto,
            native_one_push: auto && manual,
        }
    }

    fn warm(&self, lane: Lane) -> BoxFut<'_, ()> {
        Box::pin(self.client.warm(lane))
    }

    fn continuous(&self, lane: Lane, v: Velocity) -> BoxFut<'_, ()> {
        Box::pin(self.client.continuous_move(lane, v, self.deadman_s))
    }

    fn stop(&self, lane: Lane) -> BoxFut<'_, ()> {
        Box::pin(self.client.ptz_stop(lane))
    }

    fn focus_move(&self, lane: Lane, speed: f32) -> BoxFut<'_, ()> {
        Box::pin(self.client.focus_continuous(lane, speed))
    }

    fn focus_stop(&self, lane: Lane) -> BoxFut<'_, ()> {
        Box::pin(self.client.imaging_stop(lane))
    }

    fn focus_absolute(&self, lane: Lane, pos: f32) -> BoxFut<'_, ()> {
        Box::pin(self.client.focus_abs(lane, pos))
    }

    fn focus_status(&self, lane: Lane) -> BoxFut<'_, FocusStatus> {
        Box::pin(self.client.imaging_status(lane))
    }

    fn set_camera_af(&self, lane: Lane, on: bool) -> BoxFut<'_, ()> {
        Box::pin(self.client.set_af_mode(lane, on))
    }

    /// AUTO, esperar a que el motor quede quieto (o 3 s si no informa) y MANUAL.
    fn one_push(&self, lane: Lane) -> BoxFut<'_, ()> {
        Box::pin(async move {
            self.client.set_af_mode(lane, true).await?;
            let start = Instant::now();
            let mut idle_reads = 0;
            let mut informative = false;
            tokio::time::sleep(Duration::from_millis(300)).await;
            while start.elapsed() < Duration::from_secs(8) {
                match self.client.imaging_status(lane).await {
                    Ok(FocusStatus { moving: Some(false), .. }) => {
                        informative = true;
                        idle_reads += 1;
                        if idle_reads >= 2 {
                            break;
                        }
                    }
                    Ok(FocusStatus { moving: Some(true), .. }) => {
                        informative = true;
                        idle_reads = 0;
                    }
                    _ => {}
                }
                if !informative && start.elapsed() >= Duration::from_secs(3) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
            self.client.set_af_mode(lane, false).await.context("volviendo a MANUAL")
        })
    }

    fn goto_preset(&self, lane: Lane, token: &str) -> BoxFut<'_, ()> {
        let t = token.to_string();
        Box::pin(async move { self.client.goto_preset(lane, &t).await })
    }

    fn set_preset(&self, lane: Lane, token: &str, name: &str) -> BoxFut<'_, String> {
        let (t, n) = (token.to_string(), name.to_string());
        Box::pin(async move { self.client.set_preset(lane, &t, &n).await })
    }

    fn remove_preset(&self, lane: Lane, token: &str) -> BoxFut<'_, ()> {
        let t = token.to_string();
        Box::pin(async move { self.client.remove_preset(lane, &t).await })
    }

    fn home(&self, lane: Lane) -> BoxFut<'_, ()> {
        Box::pin(self.client.goto_home(lane))
    }
}

/// Elige el perfil principal y el secundario por nombre/token.
pub fn pick_profiles(profiles: &[ProfileInfo]) -> (Option<&ProfileInfo>, Option<&ProfileInfo>) {
    let has = |p: &ProfileInfo, keys: &[&str]| {
        let s = format!("{} {}", p.token, p.name).to_lowercase();
        keys.iter().any(|k| s.contains(k))
    };
    let main = profiles
        .iter()
        .find(|p| has(p, &["main", "major"]))
        .or_else(|| profiles.first());
    let sub = profiles
        .iter()
        .find(|p| has(p, &["sub", "minor"]))
        .or_else(|| profiles.iter().find(|p| Some(p.token.as_str()) != main.map(|m| m.token.as_str())))
        .or(main);
    (main, sub)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn actions() {
        assert_eq!(soap_action("<tptz:Stop><x/>"), "http://www.onvif.org/ver20/ptz/wsdl/Stop");
        assert_eq!(soap_action("<tds:GetSystemDateAndTime/>"), "http://www.onvif.org/ver10/device/wsdl/GetSystemDateAndTime");
    }

    #[test]
    fn profile_pick() {
        let p = |t: &str, n: &str| ProfileInfo { token: t.into(), name: n.into(), ..Default::default() };
        let ps = vec![p("VIDEO_CH0", "x"), p("H264_MINOR_CH0", "b"), p("H264_MAJOR_CH0", "a")];
        let (m, s) = pick_profiles(&ps);
        assert_eq!(m.unwrap().token, "H264_MAJOR_CH0");
        assert_eq!(s.unwrap().token, "H264_MINOR_CH0");
        let ps = vec![p("000", "Profile_1"), p("001", "Profile_2")];
        let (m, s) = pick_profiles(&ps);
        assert_eq!(m.unwrap().token, "000");
        assert_eq!(s.unwrap().token, "001");
    }
}
