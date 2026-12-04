//! Detección del puerto ONVIF: WS-Discovery unicast y sondeo de puertos.

use crate::http::{split_http_url, HttpConn};
use std::time::Duration;
use tokio::net::UdpSocket;
use tracing::debug;

pub const COMMON_PORTS: [u16; 8] = [80, 8899, 8999, 8000, 8080, 2020, 5000, 10080];

fn probe_message() -> String {
    let id = crate::auth::fresh_nonce().iter().map(|b| format!("{b:02x}")).collect::<String>();
    format!(
        concat!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>",
            "<e:Envelope xmlns:e=\"http://www.w3.org/2003/05/soap-envelope\" ",
            "xmlns:w=\"http://schemas.xmlsoap.org/ws/2004/08/addressing\" ",
            "xmlns:d=\"http://schemas.xmlsoap.org/ws/2005/04/discovery\" ",
            "xmlns:dn=\"http://www.onvif.org/ver10/network/wsdl\">",
            "<e:Header><w:MessageID>uuid:{}</w:MessageID>",
            "<w:To e:mustUnderstand=\"true\">urn:schemas-xmlsoap-org:ws:2005:04:discovery</w:To>",
            "<w:Action e:mustUnderstand=\"true\">http://schemas.xmlsoap.org/ws/2005/04/discovery/Probe</w:Action>",
            "</e:Header><e:Body><d:Probe><d:Types>dn:NetworkVideoTransmitter</d:Types></d:Probe></e:Body></e:Envelope>"
        ),
        id
    )
}

/// Puertos anunciados en XAddrs (preferidos los del host pedido).
pub fn ports_from_probe_match(xml_text: &str, host: &str) -> Vec<u16> {
    let Ok(doc) = roxmltree::Document::parse(xml_text) else { return Vec::new() };
    let mut same = Vec::new();
    let mut other = Vec::new();
    for x in crate::xml::all(doc.root(), "XAddrs") {
        for url in crate::xml::text_of(x).split_whitespace() {
            if let Some((h, p, _)) = split_http_url(url) {
                if h == host {
                    same.push(p);
                } else {
                    other.push(p);
                }
            }
        }
    }
    same.extend(other);
    same.dedup();
    same
}

async fn ws_discovery(host: &str, port: u16, wait: Duration) -> Vec<u16> {
    let Ok(sock) = UdpSocket::bind("0.0.0.0:0").await else { return Vec::new() };
    if sock.send_to(probe_message().as_bytes(), (host, port)).await.is_err() {
        return Vec::new();
    }
    let mut buf = vec![0u8; 65535];
    match tokio::time::timeout(wait, sock.recv_from(&mut buf)).await {
        Ok(Ok((n, _))) => ports_from_probe_match(&String::from_utf8_lossy(&buf[..n]), host),
        _ => Vec::new(),
    }
}

/// ¿Responde un servicio SOAP en ese puerto?
pub async fn is_onvif(host: &str, port: u16, timeout: Duration) -> bool {
    let body = concat!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?><s:Envelope xmlns:s=\"http://www.w3.org/2003/05/soap-envelope\">",
        "<s:Body><GetSystemDateAndTime xmlns=\"http://www.onvif.org/ver10/device/wsdl\"/></s:Body></s:Envelope>"
    );
    let mut c = HttpConn::new(host, port);
    c.connect_timeout = timeout;
    match c
        .request("POST", crate::onvif::DEVICE_PATH, &[("Content-Type", "application/soap+xml; charset=utf-8")], body.as_bytes(), timeout)
        .await
    {
        Ok(r) => String::from_utf8_lossy(&r.body).contains("Envelope"),
        Err(_) => false,
    }
}

/// Puerto ONVIF de `host`, o None.
pub async fn detect_onvif_port(host: &str) -> Option<u16> {
    detect_with(host, 3702, &COMMON_PORTS).await
}

pub async fn detect_with(host: &str, ws_port: u16, candidates: &[u16]) -> Option<u16> {
    let t = Duration::from_millis(1500);
    for p in ws_discovery(host, ws_port, t).await {
        if is_onvif(host, p, t).await {
            debug!("ONVIF en {host}:{p} (WS-Discovery)");
            return Some(p);
        }
    }
    let handles: Vec<_> = candidates
        .iter()
        .map(|&p| {
            let h = host.to_string();
            tokio::spawn(async move { (p, is_onvif(&h, p, t).await) })
        })
        .collect();
    let mut found = None;
    for h in handles {
        if let Ok((p, true)) = h.await {
            if found.is_none() {
                found = Some(p);
            }
        }
    }
    if let Some(p) = found {
        debug!("ONVIF en {host}:{p} (sondeo)");
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_probe_match() {
        let x = r#"<e:Envelope xmlns:e="http://www.w3.org/2003/05/soap-envelope" xmlns:d="http://schemas.xmlsoap.org/ws/2005/04/discovery"><e:Body><d:ProbeMatches><d:ProbeMatch><d:XAddrs>http://192.168.0.254:8999/onvif/device_service http://10.0.0.5:8899/onvif/device_service</d:XAddrs></d:ProbeMatch></d:ProbeMatches></e:Body></e:Envelope>"#;
        assert_eq!(ports_from_probe_match(x, "10.0.0.5"), vec![8899, 8999]);
        roxmltree::Document::parse(&probe_message()).unwrap();
    }
}
