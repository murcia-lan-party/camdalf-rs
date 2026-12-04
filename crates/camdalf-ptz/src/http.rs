//! Cliente HTTP/1.1 mínimo con keep-alive sobre `TcpStream`.
//!
//! Hecho a mano a propósito: una conexión = un carril de órdenes, con
//! TCP_NODELAY, sin pool compartido y sin reintentos ocultos que puedan
//! colar una orden vieja detrás de una nueva.

use anyhow::{anyhow, bail, Context, Result};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;

#[derive(Debug, Clone)]
pub struct Response {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Response {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    pub fn headers_named<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a str> + 'a {
        self.headers
            .iter()
            .filter(move |(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

/// Error de transporte (red), distinto de una respuesta HTTP de error.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct TransportError(pub String);

pub struct HttpConn {
    host: String,
    port: u16,
    stream: Option<BufReader<TcpStream>>,
    last_used: Instant,
    pub connect_timeout: Duration,
}

impl HttpConn {
    pub fn new(host: &str, port: u16) -> Self {
        HttpConn {
            host: host.to_string(),
            port,
            stream: None,
            last_used: Instant::now(),
            connect_timeout: Duration::from_secs(3),
        }
    }

    pub fn is_open(&self) -> bool {
        self.stream.is_some()
    }

    pub fn idle_for(&self) -> Duration {
        self.last_used.elapsed()
    }

    /// Abre la conexión si no lo está (o si el otro extremo la cerró).
    pub async fn ensure_open(&mut self) -> Result<()> {
        if let Some(s) = &self.stream {
            if peer_closed(s.get_ref()) {
                self.stream = None;
            }
        }
        if self.stream.is_none() {
            let fut = TcpStream::connect((self.host.as_str(), self.port));
            let tcp = tokio::time::timeout(self.connect_timeout, fut)
                .await
                .map_err(|_| TransportError(format!("tiempo agotado conectando a {}:{}", self.host, self.port)))?
                .map_err(|e| TransportError(format!("no se pudo conectar a {}:{}: {e}", self.host, self.port)))?;
            tcp.set_nodelay(true).ok();
            self.stream = Some(BufReader::with_capacity(16 * 1024, tcp));
            self.last_used = Instant::now();
        }
        Ok(())
    }

    /// Envía una petición y lee la respuesta completa. Si la conexión
    /// reutilizada estaba muerta antes de recibir nada, reconecta y reintenta
    /// una sola vez.
    pub async fn request(
        &mut self,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: &[u8],
        timeout: Duration,
    ) -> Result<Response> {
        let deadline = tokio::time::Instant::now() + timeout;
        let reused = self.stream.is_some();
        let res = tokio::time::timeout_at(deadline, self.request_once(method, path, headers, body)).await;
        match res {
            Ok(Ok(r)) => Ok(r),
            Ok(Err(e)) => {
                self.stream = None;
                let nothing_received = e.downcast_ref::<NoResponse>().is_some();
                if reused && nothing_received {
                    match tokio::time::timeout_at(deadline, self.request_once(method, path, headers, body)).await {
                        Ok(Ok(r)) => Ok(r),
                        Ok(Err(e)) => {
                            self.stream = None;
                            Err(transport(e))
                        }
                        Err(_) => {
                            self.stream = None;
                            Err(TransportError(format!("tiempo agotado ({} ms)", timeout.as_millis())).into())
                        }
                    }
                } else {
                    Err(transport(e))
                }
            }
            Err(_) => {
                self.stream = None;
                Err(TransportError(format!("tiempo agotado ({} ms)", timeout.as_millis())).into())
            }
        }
    }

    async fn request_once(
        &mut self,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: &[u8],
    ) -> Result<Response> {
        self.ensure_open().await?;
        let host_hdr = if self.port == 80 {
            self.host.clone()
        } else {
            format!("{}:{}", self.host, self.port)
        };
        let mut req = String::with_capacity(256 + body.len());
        req.push_str(method);
        req.push(' ');
        req.push_str(path);
        req.push_str(" HTTP/1.1\r\nHost: ");
        req.push_str(&host_hdr);
        req.push_str("\r\nConnection: keep-alive\r\nUser-Agent: camdalf/3\r\n");
        for (k, v) in headers {
            req.push_str(k);
            req.push_str(": ");
            req.push_str(v);
            req.push_str("\r\n");
        }
        if !body.is_empty() || method == "POST" {
            req.push_str(&format!("Content-Length: {}\r\n", body.len()));
        }
        req.push_str("\r\n");
        let mut buf = req.into_bytes();
        buf.extend_from_slice(body);

        let stream = self.stream.as_mut().ok_or_else(|| anyhow!("sin conexión"))?;
        if let Err(e) = stream.get_mut().write_all(&buf).await {
            return Err(NoResponse(e.to_string()).into());
        }
        let resp = read_response(stream, method == "HEAD").await?;
        self.last_used = Instant::now();
        let close = resp
            .header("connection")
            .map(|v| v.eq_ignore_ascii_case("close"))
            .unwrap_or(false);
        if close {
            self.stream = None;
        }
        Ok(resp)
    }
}

#[derive(Debug, thiserror::Error)]
#[error("conexión cerrada sin respuesta: {0}")]
struct NoResponse(String);

fn transport(e: anyhow::Error) -> anyhow::Error {
    if e.downcast_ref::<TransportError>().is_some() {
        e
    } else {
        TransportError(e.to_string()).into()
    }
}

/// Comprueba sin bloquear si el otro extremo cerró la conexión inactiva.
fn peer_closed(s: &TcpStream) -> bool {
    let mut b = [0u8; 1];
    match s.try_read(&mut b) {
        Ok(0) => true,
        // Datos inesperados en una conexión inactiva: mejor descartarla.
        Ok(_) => true,
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => false,
        Err(_) => true,
    }
}

pub async fn read_response<R: tokio::io::AsyncBufRead + Unpin>(r: &mut R, head_only: bool) -> Result<Response> {
    loop {
        let mut line = String::new();
        let n = r.read_line(&mut line).await.map_err(|e| NoResponse(e.to_string()))?;
        if n == 0 {
            return Err(NoResponse("EOF".into()).into());
        }
        let line = line.trim_end();
        if line.is_empty() {
            continue;
        }
        let mut parts = line.splitn(3, ' ');
        let proto = parts.next().unwrap_or("");
        if !proto.starts_with("HTTP/") {
            bail!("respuesta HTTP no válida: {line:?}");
        }
        let status: u16 = parts
            .next()
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| anyhow!("código HTTP no válido: {line:?}"))?;
        let http10 = proto == "HTTP/1.0";
        let headers = read_headers(r).await?;
        if status == 100 {
            continue;
        }
        let mut resp = Response { status, headers, body: Vec::new() };
        if head_only || status == 204 || status == 304 {
            return Ok(resp);
        }
        let chunked = resp
            .header("transfer-encoding")
            .map(|v| v.to_ascii_lowercase().contains("chunked"))
            .unwrap_or(false);
        if chunked {
            resp.body = read_chunked(r).await?;
        } else if let Some(len) = resp.header("content-length").and_then(|v| v.trim().parse::<usize>().ok()) {
            if len > 64 * 1024 * 1024 {
                bail!("respuesta demasiado grande ({len} bytes)");
            }
            let mut body = vec![0u8; len];
            r.read_exact(&mut body).await.context("cuerpo HTTP incompleto")?;
            resp.body = body;
        } else {
            // Sin longitud: el cuerpo termina al cerrar la conexión.
            let mut body = Vec::new();
            r.read_to_end(&mut body).await.context("leyendo cuerpo HTTP")?;
            resp.body = body;
            resp.headers.push(("Connection".into(), "close".into()));
        }
        if http10 && resp.header("connection").map(|v| !v.eq_ignore_ascii_case("keep-alive")).unwrap_or(true) {
            resp.headers.push(("Connection".into(), "close".into()));
        }
        return Ok(resp);
    }
}

pub async fn read_headers<R: tokio::io::AsyncBufRead + Unpin>(r: &mut R) -> Result<Vec<(String, String)>> {
    let mut headers = Vec::new();
    loop {
        let mut line = String::new();
        let n = r.read_line(&mut line).await?;
        if n == 0 {
            bail!("cabeceras HTTP incompletas");
        }
        let line = line.trim_end();
        if line.is_empty() {
            return Ok(headers);
        }
        if headers.len() > 200 {
            bail!("demasiadas cabeceras");
        }
        if let Some((k, v)) = line.split_once(':') {
            headers.push((k.trim().to_string(), v.trim().to_string()));
        }
    }
}

async fn read_chunked<R: tokio::io::AsyncBufRead + Unpin>(r: &mut R) -> Result<Vec<u8>> {
    let mut body = Vec::new();
    loop {
        let mut line = String::new();
        r.read_line(&mut line).await?;
        let size_str = line.trim().split(';').next().unwrap_or("");
        let size = usize::from_str_radix(size_str, 16).map_err(|_| anyhow!("trozo HTTP no válido: {line:?}"))?;
        if size == 0 {
            // Cabeceras finales opcionales hasta línea vacía.
            loop {
                let mut t = String::new();
                let n = r.read_line(&mut t).await?;
                if n == 0 || t.trim().is_empty() {
                    break;
                }
            }
            return Ok(body);
        }
        if body.len() + size > 64 * 1024 * 1024 {
            bail!("respuesta demasiado grande");
        }
        let start = body.len();
        body.resize(start + size, 0);
        r.read_exact(&mut body[start..]).await?;
        let mut crlf = [0u8; 2];
        r.read_exact(&mut crlf).await?;
    }
}

/// Descompone "http://host:port/path?x" en (host, port, path_y_query).
pub fn split_http_url(url: &str) -> Option<(String, u16, String)> {
    let rest = url.trim().strip_prefix("http://")?;
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], rest[i..].to_string()),
        None => (rest, "/".to_string()),
    };
    let authority = authority.rsplit('@').next().unwrap_or(authority);
    let (host, port) = split_host_port(authority, 80)?;
    Some((host, port, path))
}

pub fn split_host_port(authority: &str, default_port: u16) -> Option<(String, u16)> {
    if authority.is_empty() {
        return None;
    }
    if let Some(rest) = authority.strip_prefix('[') {
        let end = rest.find(']')?;
        let host = rest[..end].to_string();
        let port = rest[end + 1..].strip_prefix(':').and_then(|p| p.parse().ok()).unwrap_or(default_port);
        return Some((host, port));
    }
    match authority.rsplit_once(':') {
        Some((h, p)) if !h.contains(':') => Some((h.to_string(), p.parse().ok()?)),
        _ => Some((authority.to_string(), default_port)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_urls() {
        assert_eq!(
            split_http_url("http://192.168.0.254:8999/onvif/ptz_service"),
            Some(("192.168.0.254".into(), 8999, "/onvif/ptz_service".into()))
        );
        assert_eq!(split_http_url("http://cam/x?y=1"), Some(("cam".into(), 80, "/x?y=1".into())));
        assert_eq!(split_http_url("http://u:p@cam:81"), Some(("cam".into(), 81, "/".into())));
        assert_eq!(split_http_url("rtsp://cam"), None);
    }

    #[tokio::test]
    async fn parses_chunked_and_length() {
        let raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n4\r\nWiki\r\n5\r\npedia\r\n0\r\n\r\nHTTP/1.1 401 No\r\nContent-Length: 3\r\nWWW-Authenticate: Digest realm=\"x\"\r\n\r\nabc";
        let mut r = BufReader::new(&raw[..]);
        let a = read_response(&mut r, false).await.unwrap();
        assert_eq!(a.status, 200);
        assert_eq!(a.body, b"Wikipedia");
        let b = read_response(&mut r, false).await.unwrap();
        assert_eq!(b.status, 401);
        assert_eq!(b.body, b"abc");
        assert_eq!(b.header("www-authenticate"), Some("Digest realm=\"x\""));
    }
}
