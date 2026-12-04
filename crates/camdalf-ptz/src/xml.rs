//! Lectura de respuestas SOAP con roxmltree (fuera del camino crítico) y
//! reserialización de bloques de configuración para el patrón
//! leer-modificar-escribir.

use roxmltree::{Document, Node};
use std::collections::HashMap;

pub const NS_TT: &str = "http://www.onvif.org/ver10/schema";
pub const NS_TDS: &str = "http://www.onvif.org/ver10/device/wsdl";
pub const NS_TRT: &str = "http://www.onvif.org/ver10/media/wsdl";
pub const NS_TPTZ: &str = "http://www.onvif.org/ver20/ptz/wsdl";
pub const NS_TIMG: &str = "http://www.onvif.org/ver20/imaging/wsdl";

/// Fallo SOAP devuelto por la cámara (la red funcionó).
#[derive(Debug, Clone, thiserror::Error)]
#[error("fallo SOAP {code}: {reason}")]
pub struct SoapFault {
    pub code: String,
    pub reason: String,
    pub http_status: u16,
}

pub fn first<'a, 'i>(n: Node<'a, 'i>, local: &str) -> Option<Node<'a, 'i>> {
    n.descendants().find(|d| d.is_element() && d.tag_name().name() == local)
}

pub fn all<'a, 'i>(n: Node<'a, 'i>, local: &'a str) -> impl Iterator<Item = Node<'a, 'i>> + 'a {
    n.descendants().filter(move |d| d.is_element() && d.tag_name().name() == local)
}

pub fn child<'a, 'i>(n: Node<'a, 'i>, local: &str) -> Option<Node<'a, 'i>> {
    n.children().find(|d| d.is_element() && d.tag_name().name() == local)
}

pub fn text_of(n: Node) -> String {
    n.descendants()
        .filter(|d| d.is_text())
        .filter_map(|d| d.text())
        .collect::<String>()
        .trim()
        .to_string()
}

pub fn first_text(n: Node, local: &str) -> Option<String> {
    first(n, local).map(text_of).filter(|s| !s.is_empty())
}

/// Ruta de hijos por nombre local: path(n, &["Focus", "AutoFocusMode"]).
pub fn path<'a, 'i>(n: Node<'a, 'i>, names: &[&str]) -> Option<Node<'a, 'i>> {
    let mut cur = n;
    for name in names {
        cur = child(cur, name)?;
    }
    Some(cur)
}

pub fn path_text(n: Node, names: &[&str]) -> Option<String> {
    path(n, names).map(text_of).filter(|s| !s.is_empty())
}

/// Extrae un fallo SOAP si lo hay.
pub fn fault(doc: &Document, http_status: u16) -> Option<SoapFault> {
    let f = first(doc.root(), "Fault")?;
    // SOAP 1.2: Code/Value + Subcode/Value; SOAP 1.1: faultcode/faultstring.
    let mut codes: Vec<String> = all(f, "Value").map(text_of).filter(|s| !s.is_empty()).collect();
    if codes.is_empty() {
        if let Some(c) = first_text(f, "faultcode") {
            codes.push(c);
        }
    }
    let reason = first(f, "Reason")
        .map(text_of)
        .or_else(|| first_text(f, "faultstring"))
        .unwrap_or_default();
    Some(SoapFault { code: codes.join("/"), reason, http_status })
}

/// Prefijos que declaramos en nuestro sobre.
fn known_prefix(ns: &str) -> Option<&'static str> {
    Some(match ns {
        NS_TT => "tt",
        NS_TDS => "tds",
        NS_TRT => "trt",
        NS_TPTZ => "tptz",
        NS_TIMG => "timg",
        _ => return None,
    })
}

/// Cambios a aplicar al reserializar: rutas de nombres locales relativas al
/// nodo raíz ("H264/GovLength").
#[derive(Default)]
pub struct Edits {
    pub set_text: HashMap<String, String>,
    pub set_attr: HashMap<String, (String, String)>,
    /// Hijo XML crudo a añadir al final del elemento de esa ruta ("" = raíz).
    pub append: HashMap<String, String>,
    /// Rutas cuyo texto se ha sustituido (para saber qué faltaba).
    pub applied: std::cell::RefCell<Vec<String>>,
}

impl Edits {
    pub fn text(mut self, path: &str, v: impl Into<String>) -> Self {
        self.set_text.insert(path.to_string(), v.into());
        self
    }
    pub fn was_applied(&self, path: &str) -> bool {
        self.applied.borrow().iter().any(|p| p == path)
    }
}

/// Reserializa `n` con nuestros prefijos (tt:, trt:, timg:...). Los espacios
/// de nombres desconocidos se declaran en línea.
pub fn serialize(n: Node, edits: &Edits) -> String {
    let mut out = String::new();
    let mut extra = 0usize;
    ser(n, "", edits, &mut out, &mut extra, true);
    out
}

fn ser(n: Node, path: &str, edits: &Edits, out: &mut String, extra: &mut usize, root: bool) {
    if !n.is_element() {
        return;
    }
    let tag = n.tag_name();
    let (name, decl) = qualify(tag.namespace(), tag.name(), extra);
    out.push('<');
    out.push_str(&name);
    if let Some(d) = decl {
        out.push(' ');
        out.push_str(&d);
    }
    let attr_edit = edits.set_attr.get(path);
    for a in n.attributes() {
        if a.name() == "xmlns" || a.namespace() == Some("http://www.w3.org/2000/xmlns/") {
            continue;
        }
        let (aname, adecl) = match a.namespace() {
            Some(ns) => {
                let (q, d) = qualify(Some(ns), a.name(), extra);
                (q, d)
            }
            None => (a.name().to_string(), None),
        };
        if let Some(d) = adecl {
            out.push(' ');
            out.push_str(&d);
        }
        let value = match attr_edit {
            Some((k, v)) if k == a.name() => v.clone(),
            _ => a.value().to_string(),
        };
        out.push_str(&format!(" {}=\"{}\"", aname, crate::util::xml_escape(&value)));
    }
    if let Some((k, v)) = attr_edit {
        if n.attribute(k.as_str()).is_none() {
            out.push_str(&format!(" {}=\"{}\"", k, crate::util::xml_escape(v)));
        }
    }
    out.push('>');
    if let Some(t) = edits.set_text.get(path).filter(|_| !root) {
        out.push_str(&crate::util::xml_escape(t));
        edits.applied.borrow_mut().push(path.to_string());
    } else {
        for c in n.children() {
            if c.is_element() {
                let cp = if path.is_empty() {
                    c.tag_name().name().to_string()
                } else {
                    format!("{path}/{}", c.tag_name().name())
                };
                ser(c, &cp, edits, out, extra, false);
            } else if let Some(t) = c.text() {
                out.push_str(&crate::util::xml_escape(t));
            }
        }
    }
    if let Some(x) = edits.append.get(path) {
        out.push_str(x);
        edits.applied.borrow_mut().push(format!("+{path}"));
    }
    out.push_str("</");
    out.push_str(&name);
    out.push('>');
}

fn qualify(ns: Option<&str>, local: &str, extra: &mut usize) -> (String, Option<String>) {
    match ns {
        None => (local.to_string(), None),
        Some(ns) => match known_prefix(ns) {
            Some(p) => (format!("{p}:{local}"), None),
            None => {
                *extra += 1;
                let p = format!("x{}", extra);
                (
                    format!("{p}:{local}"),
                    Some(format!("xmlns:{p}=\"{}\"", crate::util::xml_escape(ns))),
                )
            }
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reserialize_with_edits() {
        let x = r#"<a:Configuration xmlns:a="http://www.onvif.org/ver10/media/wsdl" xmlns:b="http://www.onvif.org/ver10/schema" xmlns:v="urn:vendor" token="V1">
            <b:Name>main</b:Name><b:H264><b:GovLength>50</b:GovLength></b:H264><v:Ext v:k="1">z</v:Ext></a:Configuration>"#;
        let doc = Document::parse(x).unwrap();
        let e = Edits::default().text("H264/GovLength", "25");
        let s = serialize(doc.root_element(), &e);
        assert!(e.was_applied("H264/GovLength"));
        assert!(s.starts_with("<trt:Configuration token=\"V1\">"), "{s}");
        assert!(s.contains("<tt:H264><tt:GovLength>25</tt:GovLength></tt:H264>"), "{s}");
        assert!(s.contains("xmlns:x1=\"urn:vendor\""), "{s}");
        // Debe seguir siendo XML válido una vez declarados nuestros prefijos.
        let wrapped = format!(
            "<r xmlns:tt=\"{NS_TT}\" xmlns:trt=\"{NS_TRT}\">{s}</r>"
        );
        Document::parse(&wrapped).unwrap();
    }

    #[test]
    fn soap_fault() {
        let x = r#"<s:Envelope xmlns:s="http://www.w3.org/2003/05/soap-envelope" xmlns:ter="http://www.onvif.org/ver10/error"><s:Body><s:Fault><s:Code><s:Value>s:Sender</s:Value><s:Subcode><s:Value>ter:ActionNotSupported</s:Value></s:Subcode></s:Code><s:Reason><s:Text xml:lang="en">no</s:Text></s:Reason></s:Fault></s:Body></s:Envelope>"#;
        let doc = Document::parse(x).unwrap();
        let f = fault(&doc, 500).unwrap();
        assert_eq!(f.code, "s:Sender/ter:ActionNotSupported");
        assert_eq!(f.reason, "no");
    }
}
