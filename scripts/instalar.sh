#!/bin/sh
# Construye e instala Rede: la app (ventana) y la herramienta de terminal `rede`.
# Linux: deja un paquete .deb. macOS: copia Rede.app a Aplicaciones y enlaza `rede`.
set -eu
cd "$(dirname "$0")/.."

cargo tauri --version >/dev/null 2>&1 || cargo install tauri-cli --version '^2' --locked

triple=$(rustc -vV | sed -n 's/^host: //p')
cargo build --release --locked -p rede
mkdir -p crates/rede-app/binaries
cp target/release/rede "crates/rede-app/binaries/rede-$triple"

case "$(uname -s)" in
  Linux) kind=deb ;;
  Darwin) kind=app ;;
  *) echo "En Windows usa scripts\\instalar.ps1" >&2; exit 1 ;;
esac
(cd crates/rede-app && cargo tauri build --bundles "$kind" --config tauri.bundle.conf.json)

if [ "$kind" = deb ]; then
  deb=$(ls -t target/release/bundle/deb/*.deb | head -1)
  echo "Paquete: $deb"
  echo "Instálalo con: sudo apt install ./$deb"
else
  app=target/release/bundle/macos/Rede.app
  rm -rf /Applications/Rede.app
  cp -R "$app" /Applications/
  dir=/usr/local/bin
  if [ -w "$dir" ]; then
    ln -sf /Applications/Rede.app/Contents/MacOS/rede "$dir/rede"
  else
    echo "Falta el comando de terminal. Ejecuta:"
    echo "  sudo mkdir -p $dir && sudo ln -sf /Applications/Rede.app/Contents/MacOS/rede $dir/rede"
  fi
  echo "Listo: abre Rede desde Aplicaciones."
fi
