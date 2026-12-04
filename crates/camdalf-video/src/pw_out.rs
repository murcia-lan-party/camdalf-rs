//! Salida a OBS: nodo PipeWire "Video/Source" con media.role=Camera, que OBS
//! ve en "Dispositivo de captura de vídeo (PipeWire)".
//!
//! Formato: YUY2 con stride exacto width*2 (o BGRx, width*4). El origen de
//! cámara PipeWire de OBS sólo fija linesize[0] y no respeta el stride SPA,
//! por eso NV12 (dos planos) no sirve.
//!
//! Hilos: un vigilante espera fotogramas nuevos en el `FrameSlot` (nunca
//! bloquea al decodificador) y despierta al bucle PipeWire, que convierte
//! directamente en el búfer compartido. Si el consumidor no ha devuelto
//! ningún búfer, ese fotograma se salta: siempre se envía el más reciente.

use crate::convert;
use camdalf_core::{FrameSlot, VideoFrame};
use parking_lot::Mutex;
use pipewire as pw;
use pw::spa;
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum PwFormat {
    #[default]
    Yuy2,
    Bgrx,
}

impl PwFormat {
    fn bpp(self) -> usize {
        match self {
            PwFormat::Yuy2 => 2,
            PwFormat::Bgrx => 4,
        }
    }
    fn spa(self) -> spa::param::video::VideoFormat {
        match self {
            PwFormat::Yuy2 => spa::param::video::VideoFormat::YUY2,
            PwFormat::Bgrx => spa::param::video::VideoFormat::BGRx,
        }
    }
}

#[derive(Clone, Debug)]
pub struct ObsOutputConfig {
    /// node.name: identificador estable (es el device_id que guarda OBS).
    pub node_name: String,
    /// node.description: lo que ve el usuario en OBS.
    pub description: String,
    /// Formato preferido (se ofrecen ambos; el consumidor elige).
    pub format: PwFormat,
    /// Fotogramas por segundo anunciados (informativo; se envía al ritmo real).
    pub fps: u32,
}

impl Default for ObsOutputConfig {
    fn default() -> Self {
        ObsOutputConfig {
            node_name: "camdalf.cam1".into(),
            description: "Camdalf".into(),
            format: PwFormat::Yuy2,
            fps: 30,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct ObsOutputStatus {
    pub running: bool,
    /// Texto en español para la interfaz.
    pub state_text: String,
    pub node_id: Option<u32>,
    /// Hay un consumidor (OBS) enlazado y recibiendo.
    pub consumer_connected: bool,
    pub format: Option<PwFormat>,
    pub width: u32,
    pub height: u32,
    pub frames_sent: u64,
    /// Fotogramas saltados porque el consumidor no devolvió búfer a tiempo.
    pub frames_skipped: u64,
    pub error: Option<String>,
}

enum Cmd {
    Wake,
    Stop,
}

struct PwShared {
    status: Mutex<ObsOutputStatus>,
    latest: Mutex<Option<Arc<VideoFrame>>>,
    stop: AtomicBool,
    wake_pending: AtomicBool,
}

/// Publicador PipeWire. `start` y `stop` vuelven al instante.
pub struct ObsOutput {
    shared: Arc<PwShared>,
    tx: Mutex<Option<pw::channel::Sender<Cmd>>>,
}

impl ObsOutput {
    pub fn start(slot: Arc<FrameSlot>, cfg: ObsOutputConfig) -> ObsOutput {
        let shared = Arc::new(PwShared {
            status: Mutex::new(ObsOutputStatus {
                running: true,
                state_text: "Iniciando salida PipeWire…".into(),
                ..Default::default()
            }),
            latest: Mutex::new(None),
            stop: AtomicBool::new(false),
            wake_pending: AtomicBool::new(false),
        });
        let (tx, rx) = pw::channel::channel::<Cmd>();
        let out = ObsOutput { shared: shared.clone(), tx: Mutex::new(Some(tx.clone())) };

        let pw_shared = shared.clone();
        let r = std::thread::Builder::new().name("camdalf-pipewire".into()).spawn(move || {
            if let Err(e) = pw_thread(cfg, pw_shared.clone(), rx) {
                tracing::error!("PipeWire: {e:#}");
                let mut s = pw_shared.status.lock();
                s.error = Some(format!("{e:#}"));
                s.state_text = format!("Error PipeWire: {e:#}");
            }
            let mut s = pw_shared.status.lock();
            s.running = false;
            s.consumer_connected = false;
            if s.error.is_none() {
                s.state_text = "Salida a OBS detenida".into();
            }
        });
        if let Err(e) = r {
            let mut s = shared.status.lock();
            s.running = false;
            s.error = Some(e.to_string());
            s.state_text = format!("Error: {e}");
            return out;
        }

        let w_shared = shared.clone();
        let _ = std::thread::Builder::new().name("camdalf-pw-feed".into()).spawn(move || {
            let mut last = None;
            while !w_shared.stop.load(Ordering::Relaxed) {
                if let Some(f) = slot.wait_newer(last, Duration::from_millis(200)) {
                    last = Some(f.seq);
                    *w_shared.latest.lock() = Some(f);
                    // Un solo aviso pendiente como máximo: el bucle siempre lee el último.
                    if !w_shared.wake_pending.swap(true, Ordering::AcqRel) && tx.send(Cmd::Wake).is_err() {
                        break;
                    }
                }
            }
        });
        out
    }

    pub fn status(&self) -> ObsOutputStatus {
        self.shared.status.lock().clone()
    }

    pub fn stop(&self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        if let Some(tx) = self.tx.lock().take() {
            let _ = tx.send(Cmd::Stop);
        }
    }
}

impl Drop for ObsOutput {
    fn drop(&mut self) {
        self.stop();
    }
}

fn serialize(obj: spa::pod::Object) -> anyhow::Result<Vec<u8>> {
    Ok(spa::pod::serialize::PodSerializer::serialize(std::io::Cursor::new(Vec::new()), &spa::pod::Value::Object(obj))
        .map_err(|e| anyhow::anyhow!("serializando pod: {e:?}"))?
        .0
        .into_inner())
}

fn enum_format(pref: PwFormat, w: u32, h: u32, fps: u32) -> anyhow::Result<Vec<u8>> {
    use spa::param::format::{FormatProperties, MediaSubtype, MediaType};
    let other = if pref == PwFormat::Yuy2 { PwFormat::Bgrx } else { PwFormat::Yuy2 };
    let obj = spa::pod::object!(
        spa::utils::SpaTypes::ObjectParamFormat,
        spa::param::ParamType::EnumFormat,
        spa::pod::property!(FormatProperties::MediaType, Id, MediaType::Video),
        spa::pod::property!(FormatProperties::MediaSubtype, Id, MediaSubtype::Raw),
        spa::pod::property!(FormatProperties::VideoFormat, Choice, Enum, Id, pref.spa(), pref.spa(), other.spa()),
        spa::pod::property!(FormatProperties::VideoSize, Rectangle, spa::utils::Rectangle { width: w, height: h }),
        spa::pod::property!(
            FormatProperties::VideoFramerate,
            Fraction,
            spa::utils::Fraction { num: fps.max(1), denom: 1 }
        ),
    );
    serialize(obj)
}

fn buffers_param(stride: usize, h: u32) -> anyhow::Result<Vec<u8>> {
    use spa::pod::{ChoiceValue, Property, Value};
    use spa::utils::{Choice, ChoiceEnum, ChoiceFlags};
    let obj = spa::pod::Object {
        type_: spa::utils::SpaTypes::ObjectParamBuffers.as_raw(),
        id: spa::param::ParamType::Buffers.as_raw(),
        properties: vec![
            // Pocos búferes: más no reduce saltos y sí puede añadir cola en el consumidor.
            Property::new(
                spa::sys::SPA_PARAM_BUFFERS_buffers,
                Value::Choice(ChoiceValue::Int(Choice(
                    ChoiceFlags::empty(),
                    ChoiceEnum::Range { default: 3, min: 2, max: 8 },
                ))),
            ),
            Property::new(spa::sys::SPA_PARAM_BUFFERS_blocks, Value::Int(1)),
            Property::new(spa::sys::SPA_PARAM_BUFFERS_size, Value::Int((stride * h as usize) as i32)),
            Property::new(spa::sys::SPA_PARAM_BUFFERS_stride, Value::Int(stride as i32)),
        ],
    };
    serialize(obj)
}

struct Active {
    stream: pw::stream::StreamRc,
    _listener: pw::stream::StreamListener<()>,
    w: u32,
    h: u32,
}

fn fill(frame: &VideoFrame, fmt: PwFormat, dst: &mut [u8]) -> Option<(usize, usize)> {
    let (w, h) = (frame.width as usize, frame.height as usize);
    let stride = w * fmt.bpp();
    let size = stride * h;
    if dst.len() < size {
        return None;
    }
    match fmt {
        PwFormat::Yuy2 => convert::nv12_to_yuy2(&frame.y, frame.y_stride, &frame.uv, frame.uv_stride, w, h, dst),
        PwFormat::Bgrx => convert::nv12_to_bgrx(
            &frame.y,
            frame.y_stride,
            &frame.uv,
            frame.uv_stride,
            w,
            h,
            frame.full_range,
            frame.bt709,
            dst,
        ),
    }
    Some((stride, size))
}

fn create_stream(
    core: &pw::core::CoreRc,
    cfg: &ObsOutputConfig,
    shared: &Arc<PwShared>,
    w: u32,
    h: u32,
) -> anyhow::Result<Active> {
    let props = pw::properties::properties! {
        *pw::keys::MEDIA_TYPE => "Video",
        *pw::keys::MEDIA_CATEGORY => "Capture",
        *pw::keys::MEDIA_ROLE => "Camera",
        *pw::keys::MEDIA_CLASS => "Video/Source",
        *pw::keys::NODE_NAME => cfg.node_name.as_str(),
        *pw::keys::NODE_DESCRIPTION => cfg.description.as_str(),
        *pw::keys::NODE_NICK => cfg.description.as_str(),
    };
    let stream = pw::stream::StreamRc::new(core.clone(), "camdalf-video", props)?;
    let negotiated: Rc<Cell<Option<PwFormat>>> = Rc::new(Cell::new(None));

    let st_shared = shared.clone();
    let pc_shared = shared.clone();
    let pr_shared = shared.clone();
    let neg_pc = negotiated.clone();
    let neg_pr = negotiated.clone();
    let listener = stream
        .add_local_listener_with_user_data(())
        .state_changed(move |stream, _, _old, new| {
            let mut s = st_shared.status.lock();
            let id = stream.node_id();
            s.node_id = (id != u32::MAX).then_some(id);
            match new {
                pw::stream::StreamState::Streaming => {
                    s.consumer_connected = true;
                    s.state_text = "OBS conectado: enviando vídeo".into();
                }
                pw::stream::StreamState::Paused => {
                    s.consumer_connected = false;
                    s.state_text = "Esperando a que OBS se conecte".into();
                }
                pw::stream::StreamState::Error(e) => {
                    s.consumer_connected = false;
                    s.error = Some(e.clone());
                    s.state_text = format!("Error PipeWire: {e}");
                }
                pw::stream::StreamState::Connecting => s.state_text = "Registrando nodo PipeWire…".into(),
                pw::stream::StreamState::Unconnected => {
                    s.consumer_connected = false;
                    s.state_text = "Nodo PipeWire desconectado".into();
                }
            }
        })
        .param_changed(move |stream, _, id, param| {
            let Some(param) = param else { return };
            if id != spa::param::ParamType::Format.as_raw() {
                return;
            }
            let mut info = spa::param::video::VideoInfoRaw::default();
            if info.parse(param).is_err() {
                return;
            }
            let fmt = if info.format() == spa::param::video::VideoFormat::BGRx {
                PwFormat::Bgrx
            } else {
                PwFormat::Yuy2
            };
            neg_pc.set(Some(fmt));
            let size = info.size();
            let stride = size.width as usize * fmt.bpp();
            {
                let mut s = pc_shared.status.lock();
                s.format = Some(fmt);
                s.width = size.width;
                s.height = size.height;
            }
            match buffers_param(stride, size.height) {
                Ok(bytes) => {
                    if let Some(pod) = spa::pod::Pod::from_bytes(&bytes) {
                        if let Err(e) = stream.update_params(&mut [pod]) {
                            tracing::warn!("PipeWire: update_params: {e}");
                        }
                    }
                }
                Err(e) => tracing::warn!("PipeWire: {e:#}"),
            }
        })
        .process(move |stream, _| {
            let Some(fmt) = neg_pr.get() else { return };
            let Some(mut buffer) = stream.dequeue_buffer() else {
                pr_shared.status.lock().frames_skipped += 1;
                return;
            };
            let frame = pr_shared.latest.lock().clone();
            let datas = buffer.datas_mut();
            let Some(d) = datas.first_mut() else { return };
            let mut written = None;
            if let (Some(frame), Some(dst)) = (frame.as_ref(), d.data()) {
                written = fill(frame, fmt, dst);
            }
            let chunk = d.chunk_mut();
            *chunk.offset_mut() = 0;
            match written {
                Some((stride, size)) => {
                    *chunk.stride_mut() = stride as i32;
                    *chunk.size_mut() = size as u32;
                    pr_shared.status.lock().frames_sent += 1;
                }
                None => *chunk.size_mut() = 0,
            }
        })
        .register()?;

    let fmt_bytes = enum_format(cfg.format, w, h, cfg.fps)?;
    let pod = spa::pod::Pod::from_bytes(&fmt_bytes).ok_or_else(|| anyhow::anyhow!("pod de formato no válido"))?;
    stream.connect(
        spa::utils::Direction::Output,
        None,
        pw::stream::StreamFlags::DRIVER | pw::stream::StreamFlags::MAP_BUFFERS,
        &mut [pod],
    )?;
    Ok(Active { stream, _listener: listener, w, h })
}

fn pw_thread(cfg: ObsOutputConfig, shared: Arc<PwShared>, rx: pw::channel::Receiver<Cmd>) -> anyhow::Result<()> {
    pw::init();
    let mainloop = pw::main_loop::MainLoopRc::new(None)?;
    let context = pw::context::ContextRc::new(&mainloop, None)?;
    let core = context
        .connect_rc(None)
        .map_err(|e| anyhow::anyhow!("no se pudo conectar con PipeWire ({e}); en Flatpak hace falta --filesystem=xdg-run/pipewire-0"))?;
    {
        let mut s = shared.status.lock();
        s.state_text = "Esperando la primera imagen…".into();
    }
    let active: Rc<RefCell<Option<Active>>> = Rc::new(RefCell::new(None));
    let ml = mainloop.clone();
    let a = active.clone();
    let sh = shared.clone();
    let _rx = rx.attach(mainloop.loop_(), move |cmd| match cmd {
        Cmd::Stop => ml.quit(),
        Cmd::Wake => {
            sh.wake_pending.store(false, Ordering::Release);
            let Some(frame) = sh.latest.lock().clone() else { return };
            let mut cur = a.borrow_mut();
            let resized = cur.as_ref().is_some_and(|c| c.w != frame.width || c.h != frame.height);
            if resized || cur.is_none() {
                // Cambio de resolución: nodo nuevo (renegociar con OBS no es fiable).
                *cur = None;
                match create_stream(&core, &cfg, &sh, frame.width, frame.height) {
                    Ok(act) => *cur = Some(act),
                    Err(e) => {
                        let mut s = sh.status.lock();
                        s.error = Some(format!("{e:#}"));
                        s.state_text = format!("Error PipeWire: {e:#}");
                        return;
                    }
                }
            }
            if let Some(act) = cur.as_ref() {
                if act.stream.state() == pw::stream::StreamState::Streaming && act.stream.is_driving() {
                    let _ = act.stream.trigger_process();
                }
            }
        }
    });
    if shared.stop.load(Ordering::SeqCst) {
        return Ok(());
    }
    mainloop.run();
    if let Some(act) = active.borrow_mut().take() {
        let _ = act.stream.disconnect();
    }
    Ok(())
}
