//! Consumidor PipeWire de prueba: se conecta al nodo de Camdalf como lo haría
//! OBS (target.object + autoconexión vía WirePlumber) y cuenta fotogramas.
//!
//!   pw_check [OBJETIVO=camdalf.cam1] [SEGUNDOS=5]

use pipewire as pw;
use pw::spa;
use std::cell::RefCell;
use std::rc::Rc;
use std::time::{Duration, Instant};

fn main() -> anyhow::Result<()> {
    let mut a = std::env::args().skip(1);
    let target = a.next().unwrap_or_else(|| "camdalf.cam1".into());
    let secs: u64 = a.next().map(|s| s.parse()).transpose()?.unwrap_or(5);
    pw::init();
    let ml = pw::main_loop::MainLoopRc::new(None)?;
    let ctx = pw::context::ContextRc::new(&ml, None)?;
    let core = ctx.connect_rc(None)?;
    let stream = pw::stream::StreamRc::new(
        core,
        "camdalf-pw-check",
        pw::properties::properties! {
            *pw::keys::MEDIA_TYPE => "Video",
            *pw::keys::MEDIA_CATEGORY => "Capture",
            *pw::keys::MEDIA_ROLE => "Camera",
            *pw::keys::TARGET_OBJECT => target.as_str(),
        },
    )?;
    let count = Rc::new(RefCell::new((0u64, None::<Instant>, Instant::now(), String::new())));
    let c1 = count.clone();
    let c2 = count.clone();
    let _l = stream
        .add_local_listener_with_user_data(())
        .state_changed(|_, _, o, n| println!("estado: {o:?} -> {n:?}"))
        .param_changed(move |_, _, id, p| {
            if id != spa::param::ParamType::Format.as_raw() {
                return;
            }
            if let Some(p) = p {
                let mut i = spa::param::video::VideoInfoRaw::default();
                if i.parse(p).is_ok() {
                    c1.borrow_mut().3 = format!("{:?} {}x{}", i.format(), i.size().width, i.size().height);
                }
            }
        })
        .process(move |s, _| {
            if let Some(mut b) = s.dequeue_buffer() {
                let size = b.datas_mut().first().map(|d| d.chunk().size()).unwrap_or(0);
                let mut c = c2.borrow_mut();
                if size > 0 {
                    c.0 += 1;
                    c.1.get_or_insert(Instant::now());
                }
            }
        })
        .register()?;
    let fmt = spa::pod::object!(
        spa::utils::SpaTypes::ObjectParamFormat,
        spa::param::ParamType::EnumFormat,
        spa::pod::property!(spa::param::format::FormatProperties::MediaType, Id, spa::param::format::MediaType::Video),
        spa::pod::property!(spa::param::format::FormatProperties::MediaSubtype, Id, spa::param::format::MediaSubtype::Raw),
        spa::pod::property!(
            spa::param::format::FormatProperties::VideoFormat,
            Choice,
            Enum,
            Id,
            spa::param::video::VideoFormat::YUY2,
            spa::param::video::VideoFormat::YUY2,
            spa::param::video::VideoFormat::BGRx
        ),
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
    let timer = ml.loop_().add_timer(move |_| ml2.quit());
    timer.update_timer(Some(Duration::from_secs(secs)), None).into_result()?;
    ml.run();
    let c = count.borrow();
    let el = c.1.map(|t| t.elapsed().as_secs_f64()).unwrap_or(0.0);
    println!(
        "objetivo {target}: {} fotogramas en {:.1} s ({:.1} fps), formato {}",
        c.0,
        el,
        if el > 0.0 { c.0 as f64 / el } else { 0.0 },
        c.3
    );
    let _ = c.2;
    if c.0 == 0 {
        anyhow::bail!("no llegó ningún fotograma");
    }
    Ok(())
}
