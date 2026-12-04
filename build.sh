#!/usr/bin/env bash
# Compila Camdalf en modo release dentro del contenedor toolbox camdalf-dev
# (Fedora 44 con Rust y los paquetes -devel). No instala nada en el sistema.
#
#   ./build.sh            compila target/release/camdalf (+ camdalf-mock)
#   ./build.sh --test     además pasa las pruebas
set -euo pipefail
cd "$(dirname "$(readlink -f "$0")")"
BOX="${CAMDALF_TOOLBOX:-camdalf-dev}"
if ! toolbox list --containers 2>/dev/null | grep -qw "$BOX"; then
    echo "No existe el contenedor toolbox «$BOX». Créalo con:" >&2
    echo "  toolbox create -c $BOX --distro fedora --release 44" >&2
    echo "  toolbox run -c $BOX sudo dnf install -y rust cargo clang pkgconf-pkg-config \\" >&2
    echo "      ffmpeg-free-devel pipewire-devel systemd-devel libva-devel" >&2
    exit 1
fi
toolbox run -c "$BOX" cargo build --release -p camdalf-app -p camdalf-ptz --bins
if [ "${1:-}" = "--test" ]; then
    toolbox run -c "$BOX" cargo test --workspace
fi
echo "Listo: ./camdalf para arrancar."
