//! Cámara PTZ simulada con vídeo: el mismo simulador que camdalf-mock (ONVIF,
//! DVRIP, /form, GET /state) más una escena renderizada publicada por RTSP.
//!
//!   camdalf-sim [--onvif-port 8899] [--rtsp-port 8554] [--latency-ms 20] ...  (--help)

use anyhow::{bail, Context, Result};
use camdalf_sim::{SimCamera, SimConfig};
use std::time::Duration;

const HELP: &str = "camdalf-sim: cámara PTZ simulada con vídeo real

Opciones:
  --bind IP                 dirección de escucha (127.0.0.1)
  --onvif-port N            puerto ONVIF/HTTP (8899)
  --dvrip-port N            puerto DVRIP (34567) · --no-dvrip para quitarlo
  --rtsp-port N             puerto RTSP de mediamtx (8554)
  --mediamtx RUTA           binario de mediamtx ($CAMDALF_MEDIAMTX o PATH)
  --no-mediamtx             publicar en un servidor RTSP que ya escucha
  --ffmpeg RUTA             (ffmpeg)
  --encoder E               libopenh264 | libx264 | h264_vaapi (libopenh264)
  --bitrate-kbps N          (6000)
  --size ANCHOxALTO         (1280x720; ancho múltiplo de 64)
  --fps N                   (30)
  --latency-ms N            latencia de respuesta ONVIF/HTTP y DVRIP (20)
  --camera-delay-ms N       retardo de imagen de la cámara: ISP/codificador/motor (0)
  --focus-travel-ms N       recorrido completo del foco (20000)
  --focus-backlash-ms N     holgura al invertir (600)
  --no-focus-readback       GetStatus sin posición (como XM)
  --no-camera-af            sin AF propio de la cámara
  --ignore-timeout          ignorar el Timeout de ContinuousMove (como XM)
  --noise S                 ruido de sensor (1.5)
  --user U / --pass P       credenciales (admin/admin)
  --attach HOST:PUERTO      no simular aquí: pintar el estado de un camdalf-mock externo (GET /state)
";

fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info,camdalf_mock=warn")),
        )
        .with_writer(std::io::stderr)
        .init();
    if let Err(e) = run() {
        eprintln!("camdalf-sim: {e:#}");
        std::process::exit(2);
    }
}

fn run() -> Result<()> {
    let mut cfg = SimConfig::default();
    cfg.mock.onvif_port = 8899;
    cfg.mock.dvrip_port = Some(34567);
    cfg.mock.latency = Duration::from_millis(20);
    cfg.mock.dvrip_latency = Duration::from_millis(20);
    let mut it = std::env::args().skip(1);
    while let Some(k) = it.next() {
        let mut v = || it.next().with_context(|| format!("falta el valor de {k}"));
        match k.as_str() {
            "-h" | "--help" => {
                print!("{HELP}");
                return Ok(());
            }
            "--bind" => {
                let b = v()?;
                cfg.mock.bind = b.clone();
                cfg.stream.bind = b;
            }
            "--onvif-port" => cfg.mock.onvif_port = v()?.parse()?,
            "--dvrip-port" => cfg.mock.dvrip_port = Some(v()?.parse()?),
            "--no-dvrip" => cfg.mock.dvrip_port = None,
            "--rtsp-port" => cfg.stream.rtsp_port = v()?.parse()?,
            "--mediamtx" => cfg.stream.mediamtx = Some(v()?.into()),
            "--no-mediamtx" => cfg.stream.mediamtx = None,
            "--ffmpeg" => cfg.stream.ffmpeg = v()?,
            "--encoder" => cfg.stream.encoder = v()?,
            "--bitrate-kbps" => cfg.stream.bitrate_kbps = v()?.parse()?,
            "--size" => {
                let s = v()?;
                let (w, h) = s.split_once('x').context("--size ANCHOxALTO")?;
                cfg.stream.width = w.parse()?;
                cfg.stream.height = h.parse()?;
            }
            "--fps" => cfg.stream.fps = v()?.parse()?,
            "--latency-ms" => {
                let ms = Duration::from_millis(v()?.parse()?);
                cfg.mock.latency = ms;
                cfg.mock.dvrip_latency = ms;
            }
            "--camera-delay-ms" => cfg.camera_delay = Duration::from_millis(v()?.parse()?),
            "--focus-travel-ms" => cfg.mock.focus.travel_s = v()?.parse::<f64>()? / 1000.0,
            "--focus-backlash-ms" => cfg.mock.focus.backlash_s = v()?.parse::<f64>()? / 1000.0,
            "--no-focus-readback" => {
                cfg.mock.focus.readback = false;
                cfg.mock.focus.absolute = false;
            }
            "--no-camera-af" => cfg.mock.focus.af_modes.clear(),
            "--ignore-timeout" => cfg.mock.honour_timeout = false,
            "--noise" => cfg.scene.noise = v()?.parse()?,
            "--user" => cfg.mock.user = v()?,
            "--pass" => cfg.mock.pass = v()?,
            "--attach" => cfg.attach = Some(v()?),
            o => bail!("opción desconocida: {o} (usa --help)"),
        }
    }
    if cfg.stream.mediamtx.is_none() && std::env::args().all(|a| a != "--no-mediamtx") {
        bail!("no encuentro mediamtx: usa --mediamtx RUTA, CAMDALF_MEDIAMTX o ponlo en el PATH (https://github.com/bluenviron/mediamtx/releases)");
    }
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().worker_threads(2).build()?;
    rt.block_on(async move {
        let cam = SimCamera::start(cfg.clone()).await?;
        let c = cam.stream_config();
        if let Some(a) = cam.onvif_addr() {
            println!("ONVIF       http://{a}/onvif/device_service   (en la app: host {}, puerto ONVIF {})", a.ip(), a.port());
            println!("estado      http://{a}/state");
        }
        if let Some(d) = cam.dvrip_addr() {
            println!("DVRIP       {d}");
        }
        println!("RTSP        {}   (en la app: ruta RTSP principal)", cam.rtsp_url());
        if let Some(s) = cam.rtsp_sub_url() {
            println!("RTSP sub    {s}   (reenvío de la principal)");
        }
        println!("usuario/contraseña: {}/{}", cfg.mock.user, cfg.mock.pass);
        println!("vídeo {}x{}@{} con {}", c.width, c.height, c.fps, c.encoder);
        if let Err(e) = tokio::task::block_in_place(|| cam.wait_publishing(Duration::from_secs(15))) {
            tracing::warn!("{e:#}");
        }
        let mut tick = tokio::time::interval(Duration::from_secs(10));
        loop {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => break,
                _ = tick.tick() => {
                    let s = cam.stream_stats();
                    let l = cam.lens();
                    tracing::info!(
                        "fotogramas {} (tarde {}), render {:.1} ms · pan {:+.3} tilt {:+.3} zoom {:.3} foco {:.3} (nítido {:.3}){}",
                        s.frames, s.late_frames, s.render_ms_avg, l.pan, l.tilt, l.zoom, l.focus, l.sharp,
                        s.last_error.map(|e| format!(" · último error: {e}")).unwrap_or_default()
                    );
                }
            }
        }
        drop(cam);
        Ok::<(), anyhow::Error>(())
    })
}
