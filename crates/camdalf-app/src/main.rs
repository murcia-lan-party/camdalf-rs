//! camdalf: consola de control PTZ de baja latencia.

use anyhow::{anyhow, bail, Context, Result};
use camdalf_app::{AppOptions, CamdalfApp, PresentPref};
use eframe::egui_wgpu;
use eframe::wgpu;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

const HELP: &str = "camdalf: control PTZ de baja latencia

Uso: camdalf [opciones]

  --config RUTA          fichero de cámaras (por defecto ~/.config/camdalf/cameras.json)
  --present MODO         auto | mailbox | fifo (presentación de la ventana)
  --selftest SEGUNDOS    prueba automática: conecta, reproduce, mueve y para, mide el
                         retardo y escribe un resumen JSON; sale con 1 si algo falla
  --lag-runs N           repeticiones de la prueba de retardo en --selftest (3; 0 = sin ella)
  --no-outputs           sin salida PipeWire, OBS ni mando
  --size ANCHOxALTO      tamaño inicial de la ventana (1280x720)
  -h, --help             esta ayuda

Variables: RUST_LOG (registro), CAM_HOST/CAM_PORT/CAM_USER/CAM_PASS (cámara por defecto).
";

struct Args {
    opts: AppOptions,
    size: [f32; 2],
}

fn parse_args() -> Result<Option<Args>> {
    let mut opts = AppOptions::new(camdalf_core::AppConfig::path());
    let mut size = [1280.0, 720.0];
    let mut it = std::env::args().skip(1);
    while let Some(a) = it.next() {
        let mut val = || it.next().ok_or_else(|| anyhow!("falta el valor de {a}"));
        match a.as_str() {
            "-h" | "--help" => {
                print!("{HELP}");
                return Ok(None);
            }
            "--config" => opts.config_path = PathBuf::from(val()?),
            "--present" => {
                opts.present = Some(match val()?.as_str() {
                    "auto" => PresentPref::Auto,
                    "mailbox" => PresentPref::Mailbox,
                    "fifo" => PresentPref::Fifo,
                    o => bail!("--present: «{o}» no es auto, mailbox ni fifo"),
                })
            }
            "--selftest" => opts.selftest = Some(val()?.parse().context("--selftest espera segundos")?),
            "--lag-runs" => opts.selftest_lag_runs = val()?.parse().context("--lag-runs espera un número")?,
            "--no-outputs" => opts.no_outputs = true,
            "--size" => {
                let v = val()?;
                let (w, h) = v.split_once('x').ok_or_else(|| anyhow!("--size espera ANCHOxALTO"))?;
                size = [w.parse()?, h.parse()?];
            }
            o => bail!("opción desconocida: {o} (usa --help)"),
        }
    }
    Ok(Some(Args { opts, size }))
}

fn main() {
    let code = match run() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("camdalf: {e:#}");
            2
        }
    };
    std::process::exit(code);
}

fn run() -> Result<i32> {
    let Some(args) = parse_args()? else { return Ok(0) };
    let filter = tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| {
        tracing_subscriber::EnvFilter::new("info,wgpu_core=warn,wgpu_hal=warn,naga=warn,egui_wgpu=warn,eframe=warn,winit=warn")
    });
    tracing_subscriber::registry()
        .with(filter)
        .with(tracing_subscriber::fmt::layer().with_writer(std::io::stderr))
        .with(camdalf_app::logbuf::CaptureLayer)
        .init();

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("camdalf-rt")
        .enable_all()
        .build()
        .context("no se pudo crear el runtime de tokio")?;
    let handle = rt.handle().clone();
    let exit = args.opts.exit_code.clone();
    let selftest = args.opts.selftest.is_some();

    let native = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Camdalf")
            .with_app_id("camdalf")
            .with_inner_size(args.size)
            .with_min_inner_size([900.0, 560.0]),
        renderer: eframe::Renderer::Wgpu,
        // Fifo al arrancar (siempre existe); la app pasa a Mailbox si la superficie lo admite.
        wgpu_options: egui_wgpu::WgpuConfiguration {
            surface: egui_wgpu::SurfaceConfig { present_mode: wgpu::PresentMode::Fifo, desired_maximum_frame_latency: Some(1) },
            ..Default::default()
        },
        multisampling: 0,
        depth_buffer: 0,
        ..Default::default()
    };
    let opts = args.opts;
    eframe::run_native("Camdalf", native, Box::new(move |cc| Ok(Box::new(CamdalfApp::new(cc, handle, opts)))))
        .map_err(|e| anyhow!("no se pudo abrir la ventana: {e}"))?;
    // Deja salir la última parada antes de cerrar las conexiones.
    std::thread::sleep(Duration::from_millis(300));
    rt.shutdown_timeout(Duration::from_secs(1));
    let code = exit.load(Ordering::SeqCst);
    if selftest {
        tracing::info!("autoprueba terminada con código {code}");
    }
    Ok(code)
}
