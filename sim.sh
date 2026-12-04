#!/usr/bin/env bash
# Cámara PTZ simulada con vídeo para probar Camdalf sin cámara real.
#
#   ./sim.sh up [opciones de camdalf-sim]   la arranca en segundo plano
#   ./sim.sh down                           la para
#   ./sim.sh status                         ¿está en marcha? (y últimas líneas del registro)
#   ./sim.sh fg [opciones]                  en primer plano (Ctrl+C para parar)
#   ./sim.sh e2e [opciones de camdalf-e2e]  pruebas extremo a extremo
#
# Opciones útiles: --latency-ms 150, --camera-delay-ms 100, --focus-backlash-ms 600,
# --no-focus-readback, --no-camera-af, --ignore-timeout, --size 1920x1080 (ver --help).
#
# Necesita mediamtx: CAMDALF_MEDIAMTX=/ruta/mediamtx, en el PATH o en ~/.local/bin
# (https://github.com/bluenviron/mediamtx/releases, linux_amd64).
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
RUN="${XDG_RUNTIME_DIR:-/tmp}/camdalf-sim"
PIDF="$RUN/pid"
LOG="$RUN/sim.log"
mkdir -p "$RUN"

find_mediamtx() {
  if [[ -n "${CAMDALF_MEDIAMTX:-}" ]]; then echo "$CAMDALF_MEDIAMTX"; return; fi
  if command -v mediamtx >/dev/null 2>&1; then command -v mediamtx; return; fi
  for c in "$HOME/.local/bin/mediamtx" "$ROOT/tools/mediamtx/mediamtx"; do
    if [[ -x "$c" ]]; then echo "$c"; return; fi
  done
  echo "sim.sh: no encuentro mediamtx (CAMDALF_MEDIAMTX, PATH o ~/.local/bin)" >&2
  exit 1
}

cargo_() {
  if command -v cargo >/dev/null 2>&1; then
    (cd "$ROOT" && cargo "$@")
  else
    (cd "$ROOT" && toolbox run -c camdalf-dev cargo "$@")
  fi
}

build() {
  cargo_ build --release -q -p camdalf-sim --bin "$1" >&2
  echo "$ROOT/target/release/$1"
}

running() {
  [[ -f "$PIDF" ]] && kill -0 "$(cat "$PIDF")" 2>/dev/null
}

cmd="${1:-status}"
shift || true
case "$cmd" in
  up)
    if running; then echo "ya está en marcha (pid $(cat "$PIDF"))"; exit 0; fi
    BIN="$(build camdalf-sim)"
    MTX="$(find_mediamtx)"
    : > "$LOG"
    nohup "$BIN" --mediamtx "$MTX" "$@" >>"$LOG" 2>&1 &
    echo $! > "$PIDF"
    for _ in $(seq 1 50); do
      grep -q '^RTSP ' "$LOG" 2>/dev/null && break
      running || { cat "$LOG"; rm -f "$PIDF"; exit 1; }
      sleep 0.1
    done
    grep -E '^(ONVIF|estado|DVRIP|RTSP|usuario|vídeo)' "$LOG" || true
    echo
    echo "En Camdalf: host 127.0.0.1, puerto ONVIF el de arriba, usuario/contraseña admin/admin,"
    echo "y la URL RTSP de arriba como ruta principal (el simulador anuncia :554 por ONVIF)."
    echo "Parar con: $0 down"
    ;;
  down)
    if running; then
      kill "$(cat "$PIDF")"
      for _ in $(seq 1 30); do running || break; sleep 0.1; done
      running && kill -9 "$(cat "$PIDF")" || true
      echo "parada"
    else
      echo "no estaba en marcha"
    fi
    rm -f "$PIDF"
    ;;
  status)
    if running; then echo "en marcha (pid $(cat "$PIDF"))"; tail -n 5 "$LOG"; else echo "parada"; fi
    ;;
  fg)
    BIN="$(build camdalf-sim)"
    exec "$BIN" --mediamtx "$(find_mediamtx)" "$@"
    ;;
  e2e)
    BIN="$(build camdalf-e2e)"
    exec "$BIN" --mediamtx "$(find_mediamtx)" "$@"
    ;;
  *)
    sed -n '2,15p' "$0"
    exit 1
    ;;
esac
