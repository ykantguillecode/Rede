#!/bin/sh
# Paquete .deb (app y `rede`) para Raspberry Pi OS de 64 bits, Bookworm o posterior.
# Se compila desde un PC dentro de un Debian Bookworm desechable: solo necesita Docker en marcha.
set -eu
cd "$(dirname "$0")/.."
mkdir -p target/rpi

# Las librerías ARM (el «sysroot»): se instalan una vez en un Debian ARM emulado y se guardan.
if ! docker run --rm -v rede-rpi-sysroot:/s debian:bookworm-slim test -f /s/.listo; then
  docker rm -f rede-sysroot >/dev/null 2>&1 || true
  docker run --platform linux/arm64 --name rede-sysroot debian:bookworm-slim sh -c \
    'apt-get update -qq && DEBIAN_FRONTEND=noninteractive apt-get install -y -qq libc6-dev libwebkit2gtk-4.1-dev libgtk-3-dev libayatana-appindicator3-dev >/dev/null'
  docker export rede-sysroot | docker run --rm -i -v rede-rpi-sysroot:/s debian:bookworm-slim \
    sh -c 'tar -x -C /s --exclude=dev --exclude=proc --exclude=sys &&
      # Los enlaces absolutos apuntarían fuera del sysroot (y se enlazaría la librería estática).
      find /s -type l -lname "/*" | while read -r l; do ln -sfn "$(realpath -m --relative-to="$(dirname "$l")" "/s$(readlink "$l")")" "$l"; done &&
      touch /s/.listo'
  docker rm rede-sysroot >/dev/null
fi

# tauri-build escribe en gen/, que no existe en un clon recién hecho; el resto va en solo lectura.
mkdir -p crates/rede-app/gen
docker run --rm -i -v rede-rpi-sysroot:/sysroot:ro -v "$PWD":/src:ro -v "$PWD/target/rpi":/out --tmpfs /src/crates/rede-app/gen \
  -v rede-rpi-cargo:/usr/local/cargo/registry -e OWNER="$(id -u):$(id -g)" \
  rust:1-bookworm bash -s <<'CONTAINER'
set -euo pipefail
apt-get update -qq
DEBIAN_FRONTEND=noninteractive apt-get install -y -qq gcc-aarch64-linux-gnu pkg-config >/dev/null
rustup target add aarch64-unknown-linux-gnu

export CARGO_TARGET_DIR=/out/build
export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-linux-gnu-gcc
export CC_aarch64_unknown_linux_gnu=aarch64-linux-gnu-gcc
export PKG_CONFIG_ALLOW_CROSS=1 PKG_CONFIG_SYSROOT_DIR=/sysroot
export PKG_CONFIG_LIBDIR=/sysroot/usr/lib/aarch64-linux-gnu/pkgconfig:/sysroot/usr/share/pkgconfig
export CFLAGS_aarch64_unknown_linux_gnu=--sysroot=/sysroot
export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUSTFLAGS="-C link-arg=--sysroot=/sysroot"
cd /src
# shortcut: 4 tareas a la vez para caber en 3 GB de RAM; subirlo si Docker tiene más.
cargo build --release --locked -j4 --target aarch64-unknown-linux-gnu -p rede -p rede-app

version=$(cargo pkgid -p rede | sed 's/.*[#@]//')
bin=$CARGO_TARGET_DIR/aarch64-unknown-linux-gnu/release
root=$(mktemp -d)
chmod 755 "$root"
install -Dm755 "$bin/rede" "$root/usr/bin/rede"
install -Dm755 "$bin/rede-app" "$root/usr/bin/rede-app"
install -Dm644 crates/rede-app/icons/32x32.png "$root/usr/share/icons/hicolor/32x32/apps/rede-app.png"
install -Dm644 crates/rede-app/icons/128x128.png "$root/usr/share/icons/hicolor/128x128/apps/rede-app.png"
install -Dm644 crates/rede-app/web/logo.svg "$root/usr/share/icons/hicolor/scalable/apps/rede-app.svg"
# El icono de la bandeja: Tauri lo escribe en /run/user/… y lo pide por nombre (tray-icon-rede-0).
# Algunos paneles (el de Raspberry Pi OS) ignoran esa carpeta y lo buscan en el tema del sistema.
install -Dm644 crates/rede-app/icons/tray.png "$root/usr/share/icons/hicolor/64x64/apps/tray-icon-rede-0.png"
install -Dm644 crates/rede-app/icons/32x32.png "$root/usr/share/icons/hicolor/32x32/apps/tray-icon-rede-0.png"
mkdir -p "$root/DEBIAN" "$root/usr/share/applications"
cat > "$root/usr/share/applications/rede-app.desktop" <<DESKTOP
[Desktop Entry]
Type=Application
Name=Rede
Exec=rede-app
Icon=rede-app
StartupWMClass=rede-app
Categories=Network;
Terminal=false
DESKTOP
cat > "$root/DEBIAN/control" <<CONTROL
Package: rede
Version: $version
Architecture: arm64
Maintainer: Rede <rede@localhost>
Depends: libc6 (>= 2.36), libwebkit2gtk-4.1-0, libgtk-3-0, libayatana-appindicator3-1
Conflicts: rede-cli
Replaces: rede-cli
Description: See and download your computers' files from a web page
 Desktop app and command line.
CONTROL
dpkg-deb --root-owner-group --build "$root" "/out/rede_${version}_arm64.deb"
chown -R "$OWNER" /out
CONTAINER
ls -lh target/rpi/*.deb
