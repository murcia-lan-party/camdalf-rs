//! Cámara PTZ simulada: ONVIF + DVRIP + /form + GET /state.
//!
//!   camdalf-mock --onvif-port 8899 --dvrip-port 34567 --latency-ms 40
//!
//! El estado simulado (pan/tilt/zoom, foco, nitidez) se lee en
//! http://127.0.0.1:<onvif-port>/state y el registro en /log.

use camdalf_ptz::mock::{MockConfig, MockFocus};
use std::time::Duration;

const HELP: &str = "camdalf-mock: cámara PTZ simulada

Opciones:
  --bind IP                 dirección de escucha (127.0.0.1)
  --onvif-port N            puerto ONVIF/HTTP (8899)
  --dvrip-port N            puerto DVRIP (34567); 0 = efímero
  --no-dvrip                sin DVRIP
  --ws-discovery-port N     responder WS-Discovery en ese puerto UDP
  --user U / --pass P       credenciales (admin/admin)
  --latency-ms N            latencia de toda respuesta ONVIF/HTTP (20)
  --op-latency OP=MS        latencia de una operación (repetible), p. ej. GotoPreset=3000
  --dvrip-latency-ms N      latencia DVRIP (10)
  --clock-offset-s N        desfase del reloj de la cámara (0)
  --no-stale-xaddr          anunciar XAddrs correctas (por defecto, IP vieja)
  --ignore-timeout          ignorar Timeout de ContinuousMove (como XM)
  --stop-faults             tptz:Stop devuelve fallo
  --model M / --manufacturer M
  --focus-travel-ms N       recorrido completo del foco (20000)
  --focus-backlash-ms N     holgura al invertir (600)
  --no-focus-readback       GetStatus sin posición (como XM)
  --no-focus-absolute       sin Move Absolute
  --no-camera-af            sin AutoFocusModes
";

fn main() {
    if let Err(e) = run() {
        eprintln!("camdalf-mock: {e:#}");
        std::process::exit(2);
    }
}

fn run() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("camdalf_mock=info")),
        )
        .init();
    let mut cfg = MockConfig {
        onvif_port: 8899,
        dvrip_port: Some(34567),
        latency: Duration::from_millis(20),
        dvrip_latency: Duration::from_millis(10),
        focus: MockFocus::default(),
        ..Default::default()
    };
    let mut args = std::env::args().skip(1);
    let num = |v: Option<String>, k: &str| -> anyhow::Result<i64> {
        v.ok_or_else(|| anyhow::anyhow!("falta el valor de {k}"))?
            .parse::<i64>()
            .map_err(|e| anyhow::anyhow!("{k}: {e}"))
    };
    while let Some(a) = args.next() {
        match a.as_str() {
            "-h" | "--help" => {
                print!("{HELP}");
                return Ok(());
            }
            "--bind" => cfg.bind = args.next().unwrap_or_default(),
            "--onvif-port" => cfg.onvif_port = num(args.next(), &a)? as u16,
            "--dvrip-port" => cfg.dvrip_port = Some(num(args.next(), &a)? as u16),
            "--no-dvrip" => cfg.dvrip_port = None,
            "--ws-discovery-port" => cfg.ws_discovery_port = Some(num(args.next(), &a)? as u16),
            "--user" => cfg.user = args.next().unwrap_or_default(),
            "--pass" => cfg.pass = args.next().unwrap_or_default(),
            "--latency-ms" => cfg.latency = Duration::from_millis(num(args.next(), &a)? as u64),
            "--dvrip-latency-ms" => cfg.dvrip_latency = Duration::from_millis(num(args.next(), &a)? as u64),
            "--op-latency" => {
                let v = args.next().unwrap_or_default();
                let (op, ms) = v.split_once('=').ok_or_else(|| anyhow::anyhow!("--op-latency espera OP=MS"))?;
                cfg.op_latency.insert(op.to_string(), Duration::from_millis(ms.parse()?));
            }
            "--clock-offset-s" => cfg.clock_offset_s = num(args.next(), &a)?,
            "--no-stale-xaddr" => cfg.stale_xaddr = false,
            "--ignore-timeout" => cfg.honour_timeout = false,
            "--stop-faults" => cfg.stop_faults = true,
            "--model" => cfg.model = args.next().unwrap_or_default(),
            "--manufacturer" => cfg.manufacturer = args.next().unwrap_or_default(),
            "--focus-travel-ms" => cfg.focus.travel_s = num(args.next(), &a)? as f64 / 1000.0,
            "--focus-backlash-ms" => cfg.focus.backlash_s = num(args.next(), &a)? as f64 / 1000.0,
            "--no-focus-readback" => cfg.focus.readback = false,
            "--no-focus-absolute" => cfg.focus.absolute = false,
            "--no-camera-af" => cfg.focus.af_modes.clear(),
            other => anyhow::bail!("opción desconocida: {other} (usa --help)"),
        }
    }
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
    rt.block_on(async move {
        let cam = camdalf_ptz::mock::MockCamera::start(cfg).await?;
        println!("ONVIF/HTTP en http://{}/onvif/device_service", cam.onvif_addr);
        println!("estado en    http://{}/state  (registro en /log)", cam.onvif_addr);
        if let Some(d) = cam.dvrip_addr {
            println!("DVRIP en     {d}");
        }
        if let Some(w) = cam.ws_discovery_addr {
            println!("WS-Discovery en udp://{w}");
        }
        std::future::pending::<()>().await;
        #[allow(unreachable_code)]
        Ok::<(), anyhow::Error>(())
    })
}
