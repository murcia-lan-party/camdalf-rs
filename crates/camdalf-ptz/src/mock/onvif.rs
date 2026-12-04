//! Lado servidor ONVIF del simulador.

use super::Inner;
use crate::auth::{b64_decode, wsse_digest};
use crate::util::{civil_from_unix, parse_utc, unix_now_offset, xml_escape};
use crate::xml::{self, NS_TIMG, NS_TPTZ};
use roxmltree::{Document, Node};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

// Prefijos distintos de los del cliente a propósito (p. ej. "sch" para el
// esquema), para ejercitar la reserialización con espacios de nombres.
const ENV_OPEN: &str = concat!(
    "<?xml version=\"1.0\" encoding=\"UTF-8\"?>",
    "<SOAP-ENV:Envelope xmlns:SOAP-ENV=\"http://www.w3.org/2003/05/soap-envelope\" ",
    "xmlns:sch=\"http://www.onvif.org/ver10/schema\" ",
    "xmlns:tds=\"http://www.onvif.org/ver10/device/wsdl\" ",
    "xmlns:trt=\"http://www.onvif.org/ver10/media/wsdl\" ",
    "xmlns:tptz=\"http://www.onvif.org/ver20/ptz/wsdl\" ",
    "xmlns:img=\"http://www.onvif.org/ver20/imaging/wsdl\" ",
    "xmlns:ter=\"http://www.onvif.org/ver10/error\"><SOAP-ENV:Body>"
);
const ENV_CLOSE: &str = "</SOAP-ENV:Body></SOAP-ENV:Envelope>";

fn ok(body: String) -> (u16, String) {
    (200, format!("{ENV_OPEN}{body}{ENV_CLOSE}"))
}

fn fault(sub: &str, reason: &str) -> (u16, String) {
    (
        400,
        format!(
            "{ENV_OPEN}<SOAP-ENV:Fault><SOAP-ENV:Code><SOAP-ENV:Value>SOAP-ENV:Sender</SOAP-ENV:Value><SOAP-ENV:Subcode><SOAP-ENV:Value>{sub}</SOAP-ENV:Value></SOAP-ENV:Subcode></SOAP-ENV:Code><SOAP-ENV:Reason><SOAP-ENV:Text xml:lang=\"en\">{}</SOAP-ENV:Text></SOAP-ENV:Reason></SOAP-ENV:Fault>{ENV_CLOSE}",
            xml_escape(reason)
        ),
    )
}

fn check_auth(inner: &Inner, env: Node) -> Result<(), String> {
    let tok = xml::first(env, "UsernameToken").ok_or("sin UsernameToken")?;
    let user = xml::first_text(tok, "Username").unwrap_or_default();
    let pw = xml::first(tok, "Password").ok_or("sin Password")?;
    if !pw.attribute("Type").unwrap_or("").ends_with("#PasswordDigest") {
        return Err("Password sin tipo PasswordDigest".into());
    }
    let digest = xml::text_of(pw);
    let nonce = xml::first_text(tok, "Nonce").and_then(|n| b64_decode(&n)).ok_or("Nonce no válido")?;
    let created_node = xml::first(tok, "Created").ok_or("sin Created")?;
    if created_node.tag_name().namespace() != Some("http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-wssecurity-utility-1.0.xsd") {
        return Err("Created debe ir en el espacio wsu".into());
    }
    let created = xml::text_of(created_node);
    let ts = parse_utc(&created).ok_or("Created no válido")?;
    let (cam_now, _) = unix_now_offset(inner.cfg.clock_offset_s);
    if (cam_now - ts).abs() > inner.cfg.max_clock_skew_s {
        return Err(format!("Created fuera de margen ({} s)", cam_now - ts));
    }
    if user != inner.cfg.user || wsse_digest(&nonce, &created, &inner.cfg.pass) != digest {
        return Err("credenciales incorrectas".into());
    }
    Ok(())
}

fn attr_f(n: Option<Node>, a: &str) -> Option<f64> {
    n.and_then(|n| n.attribute(a)).and_then(|v| v.parse().ok())
}

fn parse_duration(s: &str) -> Option<Duration> {
    // Solo la forma PTnS / PTn.nS que usan los clientes.
    let v = s.trim().strip_prefix("PT")?.strip_suffix('S')?;
    v.parse::<f64>().ok().map(Duration::from_secs_f64)
}

pub(super) fn handle(inner: &Arc<Inner>, body: &[u8], conn: u64) -> (u16, String, String) {
    let text = String::from_utf8_lossy(body).to_string();
    let doc = match Document::parse(&text) {
        Ok(d) => d,
        Err(e) => {
            inner.parse_errors.fetch_add(1, Ordering::Relaxed);
            inner.record("onvif", "XML_INVALIDO", e.to_string(), conn);
            let (s, b) = fault("ter:WellFormed", &format!("XML no válido: {e}"));
            return (s, b, "?".into());
        }
    };
    let env = doc.root_element();
    let Some(op_node) = xml::first(env, "Body").and_then(|b| b.children().find(|c| c.is_element())) else {
        inner.parse_errors.fetch_add(1, Ordering::Relaxed);
        let (s, b) = fault("ter:WellFormed", "sin Body");
        return (s, b, "?".into());
    };
    let op = op_node.tag_name().name().to_string();
    let ns = op_node.tag_name().namespace().unwrap_or("");
    let label = match (ns, op.as_str()) {
        (NS_TIMG, "Stop") => "ImagingStop".to_string(),
        (NS_TIMG, "GetStatus") => "ImagingGetStatus".to_string(),
        (NS_TIMG, "Move") => "ImagingMove".to_string(),
        _ => op.clone(),
    };
    if op != "GetSystemDateAndTime" {
        if let Err(why) = check_auth(inner, env) {
            inner.auth_failures.fetch_add(1, Ordering::Relaxed);
            inner.record("onvif", &label, format!("RECHAZADA: {why}"), conn);
            let (s, b) = fault("ter:NotAuthorized", &why);
            return (s, b, label);
        }
    }
    let (status, out, detail) = dispatch(inner, &label, op_node);
    inner.record("onvif", &label, detail, conn);
    (status, out, label)
}

fn tok(n: Node, name: &str) -> String {
    xml::first_text(n, name).unwrap_or_default()
}

fn dispatch(inner: &Arc<Inner>, op: &str, n: Node) -> (u16, String, String) {
    let cfg = &inner.cfg;
    let now = Instant::now();
    let host = if cfg.stale_xaddr { "192.0.2.254:9999".to_string() } else { format!("{}:{}", cfg.bind, inner.onvif_port) };
    let mut detail = String::new();
    let r = match op {
        "GetSystemDateAndTime" => {
            let (secs, _) = unix_now_offset(cfg.clock_offset_s);
            let c = civil_from_unix(secs);
            ok(format!(
                "<tds:GetSystemDateAndTimeResponse><tds:SystemDateAndTime><sch:DateTimeType>NTP</sch:DateTimeType><sch:DaylightSavings>false</sch:DaylightSavings><sch:UTCDateTime><sch:Time><sch:Hour>{}</sch:Hour><sch:Minute>{}</sch:Minute><sch:Second>{}</sch:Second></sch:Time><sch:Date><sch:Year>{}</sch:Year><sch:Month>{}</sch:Month><sch:Day>{}</sch:Day></sch:Date></sch:UTCDateTime></tds:SystemDateAndTime></tds:GetSystemDateAndTimeResponse>",
                c.hour, c.minute, c.second, c.year, c.month, c.day
            ))
        }
        "GetCapabilities" => ok(format!(
            "<tds:GetCapabilitiesResponse><tds:Capabilities><sch:Device><sch:XAddr>http://{host}/onvif/device_service</sch:XAddr></sch:Device><sch:Imaging><sch:XAddr>http://{host}/onvif/image_service</sch:XAddr></sch:Imaging><sch:Media><sch:XAddr>http://{host}/onvif/media_service</sch:XAddr></sch:Media><sch:PTZ><sch:XAddr>http://{host}/onvif/ptz_service</sch:XAddr></sch:PTZ></tds:Capabilities></tds:GetCapabilitiesResponse>"
        )),
        "GetServices" => ok(format!(
            "<tds:GetServicesResponse><tds:Service><tds:Namespace>http://www.onvif.org/ver20/ptz/wsdl</tds:Namespace><tds:XAddr>http://{host}/onvif/ptz_service</tds:XAddr></tds:Service></tds:GetServicesResponse>"
        )),
        "GetDeviceInformation" => ok(format!(
            "<tds:GetDeviceInformationResponse><tds:Manufacturer>{}</tds:Manufacturer><tds:Model>{}</tds:Model><tds:FirmwareVersion>V3.0.0-mock</tds:FirmwareVersion><tds:SerialNumber>CAMDALF0001</tds:SerialNumber><tds:HardwareId>NT98566</tds:HardwareId></tds:GetDeviceInformationResponse>",
            xml_escape(&cfg.manufacturer),
            xml_escape(&cfg.model)
        )),
        "GetProfiles" => ok(concat!(
            "<trt:GetProfilesResponse>",
            "<trt:Profiles token=\"PROFILE_MAIN\" fixed=\"true\"><sch:Name>MainStream</sch:Name>",
            "<sch:VideoSourceConfiguration token=\"VSC0\"><sch:Name>vsc</sch:Name><sch:UseCount>2</sch:UseCount><sch:SourceToken>VS0</sch:SourceToken><sch:Bounds x=\"0\" y=\"0\" width=\"1920\" height=\"1080\"/></sch:VideoSourceConfiguration>",
            "<sch:VideoEncoderConfiguration token=\"ENC_MAIN\"><sch:Name>MainStream</sch:Name></sch:VideoEncoderConfiguration>",
            "<sch:PTZConfiguration token=\"PTZ0\"><sch:Name>ptz</sch:Name><sch:NodeToken>NODE0</sch:NodeToken></sch:PTZConfiguration></trt:Profiles>",
            "<trt:Profiles token=\"PROFILE_SUB\" fixed=\"true\"><sch:Name>SubStream</sch:Name>",
            "<sch:VideoSourceConfiguration token=\"VSC0\"><sch:Name>vsc</sch:Name><sch:UseCount>2</sch:UseCount><sch:SourceToken>VS0</sch:SourceToken><sch:Bounds x=\"0\" y=\"0\" width=\"1920\" height=\"1080\"/></sch:VideoSourceConfiguration>",
            "<sch:VideoEncoderConfiguration token=\"ENC_SUB\"><sch:Name>SubStream</sch:Name></sch:VideoEncoderConfiguration></trt:Profiles>",
            "</trt:GetProfilesResponse>"
        ).to_string()),
        "GetVideoSources" => ok("<trt:GetVideoSourcesResponse><trt:VideoSources token=\"VS0\"><sch:Framerate>25</sch:Framerate></trt:VideoSources></trt:GetVideoSourcesResponse>".into()),
        "GetStreamUri" => {
            let p = tok(n, "ProfileToken");
            let path = if p == "PROFILE_SUB" { "sub" } else { "main" };
            let h = if cfg.stale_xaddr { "192.0.2.254".to_string() } else { cfg.bind.clone() };
            detail = p;
            ok(format!("<trt:GetStreamUriResponse><trt:MediaUri><sch:Uri>rtsp://{h}:554/{path}</sch:Uri><sch:InvalidAfterConnect>false</sch:InvalidAfterConnect><sch:InvalidAfterReboot>false</sch:InvalidAfterReboot><sch:Timeout>PT0S</sch:Timeout></trt:MediaUri></trt:GetStreamUriResponse>"))
        }
        "GetSnapshotUri" => ok(format!(
            "<trt:GetSnapshotUriResponse><trt:MediaUri><sch:Uri>http://{host}/snapshot.jpg</sch:Uri></trt:MediaUri></trt:GetSnapshotUriResponse>"
        )),
        "GetVideoEncoderConfigurations" => {
            let sim = inner.sim.lock();
            let cfgs: String = sim.encoders.iter().map(|e| enc_xml("trt:Configurations", e)).collect();
            ok(format!("<trt:GetVideoEncoderConfigurationsResponse>{cfgs}</trt:GetVideoEncoderConfigurationsResponse>"))
        }
        "GetVideoEncoderConfiguration" => {
            let t = tok(n, "ConfigurationToken");
            let sim = inner.sim.lock();
            match sim.encoders.iter().find(|e| e.token == t) {
                Some(e) => ok(format!("<trt:GetVideoEncoderConfigurationResponse>{}</trt:GetVideoEncoderConfigurationResponse>", enc_xml("trt:Configuration", e))),
                None => fault("ter:NoConfig", "configuración inexistente"),
            }
        }
        "SetVideoEncoderConfiguration" => {
            let Some(c) = xml::child(n, "Configuration") else { return with(fault("ter:InvalidArgVal", "sin Configuration"), detail) };
            let t = c.attribute("token").unwrap_or("").to_string();
            // Debe venir completa: si falta algo, la cámara "real" lo pondría a cero.
            let need = ["Name", "UseCount", "Encoding", "Resolution", "Quality", "RateControl", "H264"];
            if let Some(missing) = need.iter().find(|k| xml::child(c, k).is_none()) {
                return with(fault("ter:InvalidArgVal", &format!("falta {missing}")), detail);
            }
            let gov: Option<u32> = xml::first_text(c, "GovLength").and_then(|v| v.parse().ok());
            let fps: Option<u32> = xml::first_text(c, "FrameRateLimit").and_then(|v| v.parse().ok());
            detail = format!("{t} gov={gov:?} fps={fps:?}");
            let mut sim = inner.sim.lock();
            match sim.encoders.iter_mut().find(|e| e.token == t) {
                Some(e) => {
                    if let Some(g) = gov {
                        e.gov = g.clamp(1, 250);
                    }
                    if let Some(f) = fps {
                        e.fps = f.clamp(1, 30);
                    }
                    ok("<trt:SetVideoEncoderConfigurationResponse/>".into())
                }
                None => fault("ter:NoConfig", "configuración inexistente"),
            }
        }
        "GetNodes" => ok(concat!(
            "<tptz:GetNodesResponse><tptz:PTZNode token=\"NODE0\" FixedHomePosition=\"false\"><sch:Name>PTZ</sch:Name>",
            "<sch:SupportedPTZSpaces><sch:AbsolutePanTiltPositionSpace><sch:URI>x</sch:URI></sch:AbsolutePanTiltPositionSpace>",
            "<sch:ContinuousPanTiltVelocitySpace><sch:URI>x</sch:URI></sch:ContinuousPanTiltVelocitySpace>",
            "<sch:ContinuousZoomVelocitySpace><sch:URI>x</sch:URI></sch:ContinuousZoomVelocitySpace></sch:SupportedPTZSpaces>",
            "<sch:MaximumNumberOfPresets>255</sch:MaximumNumberOfPresets><sch:HomeSupported>true</sch:HomeSupported></tptz:PTZNode></tptz:GetNodesResponse>"
        ).to_string()),
        "ContinuousMove" => {
            let v = xml::child(n, "Velocity");
            let pt = v.and_then(|v| xml::child(v, "PanTilt"));
            let z = v.and_then(|v| xml::child(v, "Zoom"));
            let timeout = xml::first_text(n, "Timeout").and_then(|t| parse_duration(&t));
            let mut sim = inner.sim.lock();
            sim.advance(now);
            let cur = sim.vel;
            // Un eje omitido conserva su velocidad.
            let vel = (
                attr_f(pt, "x").unwrap_or(cur.0),
                attr_f(pt, "y").unwrap_or(cur.1),
                attr_f(z, "x").unwrap_or(cur.2),
            );
            detail = format!("pan={:.4} tilt={:.4} zoom={:.4} timeout={:?}", vel.0, vel.1, vel.2, timeout);
            let t = if cfg.honour_timeout { timeout } else { None };
            sim.set_velocity(now, vel, t);
            ok("<tptz:ContinuousMoveResponse/>".into())
        }
        "Stop" => {
            if cfg.stop_faults {
                fault("ter:ActionNotSupported", "Stop no implementado")
            } else {
                let pan_tilt = xml::first_text(n, "PanTilt").map(|v| v == "true").unwrap_or(true);
                let zoom = xml::first_text(n, "Zoom").map(|v| v == "true").unwrap_or(true);
                detail = format!("PanTilt={pan_tilt} Zoom={zoom}");
                let mut sim = inner.sim.lock();
                sim.advance(now);
                let mut v = sim.vel;
                if pan_tilt {
                    v.0 = 0.0;
                    v.1 = 0.0;
                }
                if zoom {
                    v.2 = 0.0;
                }
                sim.set_velocity(now, v, None);
                ok("<tptz:StopResponse/>".into())
            }
        }
        "AbsoluteMove" => {
            let pos = xml::child(n, "Position");
            let pt = pos.and_then(|p| xml::child(p, "PanTilt"));
            let z = pos.and_then(|p| xml::child(p, "Zoom"));
            let mut sim = inner.sim.lock();
            sim.advance(now);
            let p = (attr_f(pt, "x").unwrap_or(sim.pan), attr_f(pt, "y").unwrap_or(sim.tilt), attr_f(z, "x").unwrap_or(sim.zoom));
            detail = format!("{p:?}");
            sim.goto(now, p);
            ok("<tptz:AbsoluteMoveResponse/>".into())
        }
        "GotoHomePosition" => {
            inner.sim.lock().goto(now, (0.0, 0.0, 0.0));
            ok("<tptz:GotoHomePositionResponse/>".into())
        }
        "GetPresets" => {
            let sim = inner.sim.lock();
            let ps: String = sim
                .presets
                .iter()
                .map(|(t, p)| format!("<tptz:Preset token=\"{}\"><sch:Name>{}</sch:Name></tptz:Preset>", xml_escape(t), xml_escape(&p.name)))
                .collect();
            ok(format!("<tptz:GetPresetsResponse>{ps}</tptz:GetPresetsResponse>"))
        }
        "GotoPreset" => {
            let t = tok(n, "PresetToken");
            detail = t.clone();
            let mut sim = inner.sim.lock();
            match sim.presets.get(&t).cloned() {
                Some(p) => {
                    sim.goto(now, (p.pan, p.tilt, p.zoom));
                    ok("<tptz:GotoPresetResponse/>".into())
                }
                None => fault("ter:NoToken", "preset inexistente"),
            }
        }
        "SetPreset" => {
            let mut t = tok(n, "PresetToken");
            let name = tok(n, "PresetName");
            let mut sim = inner.sim.lock();
            sim.advance(now);
            if t.is_empty() {
                t = (1..).map(|i: u32| i.to_string()).find(|k| !sim.presets.contains_key(k)).unwrap_or_default();
            }
            detail = format!("{t} {name}");
            let (pan, tilt, zoom) = (sim.pan, sim.tilt, sim.zoom);
            sim.presets.insert(t.clone(), super::sim::PresetPos { name: if name.is_empty() { format!("preset{t}") } else { name }, pan, tilt, zoom });
            ok(format!("<tptz:SetPresetResponse><tptz:PresetToken>{}</tptz:PresetToken></tptz:SetPresetResponse>", xml_escape(&t)))
        }
        "RemovePreset" => {
            let t = tok(n, "PresetToken");
            detail = t.clone();
            if inner.sim.lock().presets.remove(&t).is_some() {
                ok("<tptz:RemovePresetResponse/>".into())
            } else {
                fault("ter:NoToken", "preset inexistente")
            }
        }
        "GetStatus" if n.tag_name().namespace() == Some(NS_TPTZ) => {
            let mut sim = inner.sim.lock();
            sim.advance(now);
            let st = if sim.moving() { "MOVING" } else { "IDLE" };
            ok(format!(
                "<tptz:GetStatusResponse><tptz:PTZStatus><sch:Position><sch:PanTilt x=\"{:.4}\" y=\"{:.4}\"/><sch:Zoom x=\"{:.4}\"/></sch:Position><sch:MoveStatus><sch:PanTilt>{st}</sch:PanTilt><sch:Zoom>{st}</sch:Zoom></sch:MoveStatus></tptz:PTZStatus></tptz:GetStatusResponse>",
                sim.pan, sim.tilt, sim.zoom
            ))
        }
        // ---------------------------------------------------------- imaging
        "GetMoveOptions" | "GetOptions" | "GetImagingSettings" | "SetImagingSettings" | "ImagingMove" | "ImagingStop" | "ImagingGetStatus" => {
            if tok(n, "VideoSourceToken") != "VS0" {
                return with(fault("ter:NoSource", "VideoSourceToken desconocido"), detail);
            }
            imaging(inner, op, n, now, &mut detail)
        }
        _ => fault("ter:ActionNotSupported", &format!("{op} no implementado")),
    };
    with(r, detail)
}

fn with(r: (u16, String), d: String) -> (u16, String, String) {
    (r.0, r.1, d)
}

fn enc_xml(tag: &str, e: &super::sim::EncCfg) -> String {
    format!(
        concat!(
            "<{tag} token=\"{}\"><sch:Name>{}</sch:Name><sch:UseCount>1</sch:UseCount><sch:Encoding>{}</sch:Encoding>",
            "<sch:Resolution><sch:Width>{}</sch:Width><sch:Height>{}</sch:Height></sch:Resolution><sch:Quality>4</sch:Quality>",
            "<sch:RateControl><sch:FrameRateLimit>{}</sch:FrameRateLimit><sch:EncodingInterval>1</sch:EncodingInterval><sch:BitrateLimit>{}</sch:BitrateLimit></sch:RateControl>",
            "<sch:H264><sch:GovLength>{}</sch:GovLength><sch:H264Profile>Main</sch:H264Profile></sch:H264>",
            "<sch:Multicast><sch:Address><sch:Type>IPv4</sch:Type><sch:IPv4Address>0.0.0.0</sch:IPv4Address></sch:Address><sch:Port>0</sch:Port><sch:TTL>0</sch:TTL><sch:AutoStart>false</sch:AutoStart></sch:Multicast>",
            "<sch:SessionTimeout>PT60S</sch:SessionTimeout></{tag}>"
        ),
        xml_escape(&e.token),
        xml_escape(&e.name),
        e.encoding,
        e.width,
        e.height,
        e.fps,
        e.bitrate,
        e.gov,
        tag = tag
    )
}

fn imaging(inner: &Arc<Inner>, op: &str, n: Node, now: Instant, detail: &mut String) -> (u16, String) {
    let f = &inner.cfg.focus;
    match op {
        "GetMoveOptions" => {
            let mut s = String::new();
            if f.absolute {
                s.push_str("<sch:Absolute><sch:Position><sch:Min>0</sch:Min><sch:Max>1</sch:Max></sch:Position><sch:Speed><sch:Min>0</sch:Min><sch:Max>1</sch:Max></sch:Speed></sch:Absolute>");
            }
            if f.continuous {
                s.push_str("<sch:Continuous><sch:Speed><sch:Min>-1</sch:Min><sch:Max>1</sch:Max></sch:Speed></sch:Continuous>");
            }
            ok(format!("<img:GetMoveOptionsResponse><img:MoveOptions>{s}</img:MoveOptions></img:GetMoveOptionsResponse>"))
        }
        "GetOptions" => {
            let modes: String = f.af_modes.iter().map(|m| format!("<sch:AutoFocusModes>{m}</sch:AutoFocusModes>")).collect();
            ok(format!(
                "<img:GetOptionsResponse><img:ImagingOptions><sch:Brightness><sch:Min>0</sch:Min><sch:Max>100</sch:Max></sch:Brightness><sch:Focus>{modes}<sch:DefaultSpeed><sch:Min>0</sch:Min><sch:Max>1</sch:Max></sch:DefaultSpeed></sch:Focus></img:ImagingOptions></img:GetOptionsResponse>"
            ))
        }
        "GetImagingSettings" => {
            let af = if inner.sim.lock().af_auto { "AUTO" } else { "MANUAL" };
            ok(format!(
                "<img:GetImagingSettingsResponse><img:ImagingSettings><sch:Brightness>50</sch:Brightness><sch:ColorSaturation>50</sch:ColorSaturation><sch:Contrast>50</sch:Contrast><sch:Focus><sch:AutoFocusMode>{af}</sch:AutoFocusMode><sch:DefaultSpeed>0.5</sch:DefaultSpeed></sch:Focus><sch:Sharpness>50</sch:Sharpness></img:ImagingSettings></img:GetImagingSettingsResponse>"
            ))
        }
        "SetImagingSettings" => {
            let Some(s) = xml::child(n, "ImagingSettings") else { return fault("ter:InvalidArgVal", "sin ImagingSettings") };
            // Leer-modificar-escribir: el bloque debe venir completo.
            for k in ["Brightness", "ColorSaturation", "Contrast", "Sharpness"] {
                if xml::child(s, k).is_none() {
                    return fault("ter:InvalidArgVal", &format!("falta {k} (se habría reiniciado)"));
                }
            }
            let mode = xml::path_text(s, &["Focus", "AutoFocusMode"]).unwrap_or_default();
            *detail = format!("AutoFocusMode={mode}");
            let mut sim = inner.sim.lock();
            sim.advance(now);
            match mode.as_str() {
                "AUTO" if f.af_modes.iter().any(|m| m == "AUTO") => sim.af_auto = true,
                "MANUAL" => sim.af_auto = false,
                "" => {}
                _ => return fault("ter:SettingsInvalid", "modo AF no admitido"),
            }
            ok("<img:SetImagingSettingsResponse/>".into())
        }
        "ImagingMove" => {
            let focus = xml::child(n, "Focus");
            let mut sim = inner.sim.lock();
            sim.advance(now);
            if let Some(c) = focus.and_then(|f| xml::child(f, "Continuous")).filter(|_| f.continuous) {
                let sp: f64 = xml::first_text(c, "Speed").and_then(|v| v.parse().ok()).unwrap_or(0.0);
                *detail = format!("continuous speed={sp:.3}");
                sim.af_auto = false;
                sim.focus_target = None;
                sim.focus_drive = sp.clamp(-1.0, 1.0);
                ok("<img:MoveResponse/>".into())
            } else if let Some(a) = focus.and_then(|f| xml::child(f, "Absolute")).filter(|_| f.absolute) {
                let p: f64 = xml::first_text(a, "Position").and_then(|v| v.parse().ok()).unwrap_or(0.5);
                *detail = format!("absolute position={p:.3}");
                sim.af_auto = false;
                sim.focus_drive = 0.0;
                sim.focus_target = Some(p.clamp(0.0, 1.0));
                ok("<img:MoveResponse/>".into())
            } else {
                fault("ter:ActionNotSupported", "movimiento de foco no admitido")
            }
        }
        "ImagingStop" => {
            let mut sim = inner.sim.lock();
            sim.advance(now);
            sim.focus_drive = 0.0;
            sim.focus_target = None;
            ok("<img:StopResponse/>".into())
        }
        "ImagingGetStatus" => {
            let mut sim = inner.sim.lock();
            sim.advance(now);
            if f.readback {
                let st = if sim.focus_drive != 0.0 || sim.focus_target.is_some() { "MOVING" } else { "IDLE" };
                ok(format!(
                    "<img:GetStatusResponse><img:Status><sch:FocusStatus20><sch:Position>{:.4}</sch:Position><sch:MoveStatus>{st}</sch:MoveStatus><sch:Error></sch:Error></sch:FocusStatus20></img:Status></img:GetStatusResponse>",
                    sim.focus_pos
                ))
            } else {
                ok("<img:GetStatusResponse><img:Status><sch:FocusStatus20><sch:Position>0</sch:Position><sch:MoveStatus>UNKNOWN</sch:MoveStatus></sch:FocusStatus20></img:Status></img:GetStatusResponse>".into())
            }
        }
        _ => fault("ter:ActionNotSupported", op),
    }
}
