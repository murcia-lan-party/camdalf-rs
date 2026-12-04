//! Registro reciente para la pestaña Diagnóstico: avisos y errores de
//! `tracing` de todos los crates más los mensajes de la propia aplicación.

use parking_lot::Mutex;
use std::collections::VecDeque;
use std::fmt::Write as _;
use std::sync::{Arc, OnceLock};
use std::time::SystemTime;
use tracing::field::{Field, Visit};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::layer::{Context, Layer};

const CAP: usize = 300;

#[derive(Clone, Debug)]
pub struct LogLine {
    pub at: SystemTime,
    pub level: Level,
    pub target: String,
    pub msg: String,
}

#[derive(Default)]
pub struct LogBuffer {
    lines: Mutex<VecDeque<LogLine>>,
    /// Aumenta con cada línea nueva.
    generation: std::sync::atomic::AtomicU64,
}

impl LogBuffer {
    pub fn push(&self, level: Level, target: &str, msg: impl Into<String>) {
        let mut l = self.lines.lock();
        if l.len() >= CAP {
            l.pop_front();
        }
        l.push_back(LogLine { at: SystemTime::now(), level, target: target.to_string(), msg: msg.into() });
        self.generation.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn snapshot(&self) -> Vec<LogLine> {
        self.lines.lock().iter().cloned().collect()
    }

    pub fn last_error(&self) -> Option<LogLine> {
        self.lines.lock().iter().rev().find(|l| l.level == Level::ERROR).cloned()
    }

    pub fn clear(&self) {
        self.lines.lock().clear();
    }

    pub fn generation(&self) -> u64 {
        self.generation.load(std::sync::atomic::Ordering::Relaxed)
    }
}

pub fn global() -> Arc<LogBuffer> {
    static G: OnceLock<Arc<LogBuffer>> = OnceLock::new();
    G.get_or_init(|| Arc::new(LogBuffer::default())).clone()
}

/// Capa de `tracing` que copia WARN y ERROR al búfer global.
pub struct CaptureLayer;

struct MsgVisitor(String);

impl Visit for MsgVisitor {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            let _ = write!(self.0, "{value:?}");
        } else {
            let _ = write!(self.0, " {}={value:?}", field.name());
        }
    }
    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            self.0.push_str(value);
        } else {
            let _ = write!(self.0, " {}={value}", field.name());
        }
    }
}

impl<S: Subscriber> Layer<S> for CaptureLayer {
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        let level = *event.metadata().level();
        if level > Level::WARN {
            return;
        }
        let mut v = MsgVisitor(String::new());
        event.record(&mut v);
        global().push(level, event.metadata().target(), v.0);
    }
}
