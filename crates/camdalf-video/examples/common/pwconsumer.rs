//! Consumidor PipeWire en un hilo propio que mide captura -> búfer recibido
//! leyendo el código de barras de cada fotograma YUY2.

use super::barcode;
use parking_lot::Mutex;
use pipewire as pw;
use pw::spa;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

pub struct PwMeasure {
    pub samples: Arc<Mutex<Vec<f64>>>,
    pub stop: Arc<AtomicBool>,
}

pub fn spawn(target: String, width: usize) -> PwMeasure {
    let samples = Arc::new(Mutex::new(Vec::new()));
    let stop = Arc::new(AtomicBool::new(false));
    let (s2, st2) = (samples.clone(), stop.clone());
    std::thread::spawn(move || {
        if let Err(e) = run(target, width, s2, st2) {
            eprintln!("consumidor PipeWire: {e:#}");
        }
    });
    PwMeasure { samples, stop }
}

fn run(target: String, width: usize, samples: Arc<Mutex<Vec<f64>>>, stop: Arc<AtomicBool>) -> anyhow::Result<()> {
    pw::init();
    let ml = pw::main_loop::MainLoopRc::new(None)?;
    let ctx = pw::context::ContextRc::new(&ml, None)?;
    let core = ctx.connect_rc(None)?;
    let stream = pw::stream::StreamRc::new(
        core,
        "camdalf-latency-check",
        pw::properties::properties! {
            *pw::keys::MEDIA_TYPE => "Video",
            *pw::keys::MEDIA_CATEGORY => "Capture",
            *pw::keys::MEDIA_ROLE => "Camera",
            *pw::keys::TARGET_OBJECT => target.as_str(),
        },
    )?;
    let _l = stream
        .add_local_listener_with_user_data(())
        .process(move |s, _| {
            let Some(mut b) = s.dequeue_buffer() else { return };
            let now = barcode::now_us() as f64;
            let Some(d) = b.datas_mut().first_mut() else { return };
            let (size, stride) = (d.chunk().size() as usize, d.chunk().stride() as usize);
            if size == 0 || stride == 0 {
                return;
            }
            if let Some(data) = d.data() {
                if let Some(sent) = barcode::read_step(&data[..size.min(data.len())], stride, 2, width) {
                    samples.lock().push((now - sent as f64) / 1e3);
                }
            }
        })
        .register()?;
    let fmt = spa::pod::object!(
        spa::utils::SpaTypes::ObjectParamFormat,
        spa::param::ParamType::EnumFormat,
        spa::pod::property!(spa::param::format::FormatProperties::MediaType, Id, spa::param::format::MediaType::Video),
        spa::pod::property!(spa::param::format::FormatProperties::MediaSubtype, Id, spa::param::format::MediaSubtype::Raw),
        spa::pod::property!(spa::param::format::FormatProperties::VideoFormat, Id, spa::param::video::VideoFormat::YUY2),
    );
    let bytes = spa::pod::serialize::PodSerializer::serialize(std::io::Cursor::new(Vec::new()), &spa::pod::Value::Object(fmt))
        .map_err(|e| anyhow::anyhow!("{e:?}"))?
        .0
        .into_inner();
    let pod = spa::pod::Pod::from_bytes(&bytes).ok_or_else(|| anyhow::anyhow!("pod"))?;
    stream.connect(
        spa::utils::Direction::Input,
        None,
        pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
        &mut [pod],
    )?;
    let ml2 = ml.clone();
    let timer = ml.loop_().add_timer(move |_| {
        if stop.load(Ordering::Relaxed) {
            ml2.quit();
        }
    });
    timer
        .update_timer(Some(std::time::Duration::from_millis(100)), Some(std::time::Duration::from_millis(100)))
        .into_result()?;
    ml.run();
    Ok(())
}
