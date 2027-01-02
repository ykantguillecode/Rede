<div align="center">

<img src="crates/rede-app/web/logo.svg" alt="Rede logo" width="128">

<h1 align="center">Rede</h1>

<p>Browse and download the files on all your computers from one web page, through a hub you run yourself (a Raspberry Pi is enough): no cloud.</p>

<p>
<a href="https://github.com/ykantguillecode/Rede/actions/workflows/ci.yml"><img src="https://github.com/ykantguillecode/Rede/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
<a href="https://github.com/ykantguillecode/Rede/releases"><img src="https://img.shields.io/github/v/release/ykantguillecode/Rede?include_prereleases" alt="Latest release"></a>
<a href="LICENSE"><img src="https://img.shields.io/github/license/ykantguillecode/Rede" alt="License"></a>
</p>

</div>

<p align="center"><img src="docs/screenshot.png" alt="Rede listing the files shared by a laptop" width="800"></p>

## Features

Each computer runs an **agent** that shares the folders you choose. One always-on machine (a Raspberry Pi, for
example) runs the **hub**: it knows which computers are on and shows their files on a web page, in the desktop app
or from your phone.

- **Browse and search** every device's shared folders, in the desktop app or in any browser.
- **Download** files, whole folders or a selection, several at once, with progress, speed and time left.
  Interrupted downloads resume where they stopped. Large ones go straight from the owning computer when possible.
- **Send files and folders** from one device to another's inbox (off by default; the receiver picks the folder).
  Large files go straight to the receiving computer when possible, through the hub otherwise.
- **From your phone**: add the web page to the home screen, download a whole folder as a `.zip`, and browse
  photos as thumbnails (JPEG, PNG, WebP; not HEIC).
- **Text and links** shared between devices through the hub, kept in memory for 24 hours.
- **Wake-on-LAN**: wake a sleeping computer from the web page (Linux hub, same network, wired works best).
- **Safe by design**: the hub only speaks HTTPS with a certificate the agents pin, devices pair with a short
  code plus the hub password (PAKE), and shared files are never executed or trusted by the browser.
- **Direct downloads**: for files of 16 MiB or more, the app tries to fetch from the owning computer, which opens a
  temporary port for that one request. If a firewall blocks it, the download goes through the hub.
- **No port forwarding, no cloud**: it works on your home network, and from outside with [Tailscale](docs/TAILSCALE.md).
- English and Spanish (Spain).

### Platforms

| System | Agent | Hub | App |
|---|---|---|---|
| Linux (x86_64, aarch64) | yes | yes | yes |
| macOS 11+ (x86_64) | yes | yes | yes |
| Windows 10/11 (x86_64) | yes | no | yes |

The Raspberry Pi 4B is the intended hub. Build each package on its own system (see below).

## Install

Packages for Linux, Raspberry Pi, Windows and macOS are on the [releases page](https://github.com/ykantguillecode/Rede/releases). To build them yourself:

```sh
./scripts/instalar.sh            # Linux: .deb with app and CLI. macOS: installs Rede.app and links `rede`
scripts\instalar.ps1             # Windows
DOCKER_CONTEXT=desktop-linux ./scripts/paquete-rpi.sh   # Raspberry Pi .deb, built on a PC with Docker
```

To build the Raspberry Pi package, start Docker first (`systemctl --user start docker-desktop` for Docker Desktop).
The first run downloads the ARM libraries and takes much longer. Copy `target/rpi/rede_*_arm64.deb` to the Pi and
run `sudo apt install ./rede_*_arm64.deb`. Update the hub and the agents together.

You need [Rust](https://rustup.rs) (the scripts install `tauri-cli` if it is missing). Open the app and follow
the setup wizard.

## Usage

```sh
rede share ~/Music               # share a folder
rede hub --help                  # run the hub (the app can do it for you)
rede invite                      # on the hub: a single-use pairing code
rede join                        # on another device: asks for that code and the hub password
rede inbox ~/Received            # receive files sent from your other devices (off by default)
rede send laptop photo.jpg       # send a file to another device
rede --help                      # everything else
```

## Build from source

```sh
cargo build
cargo test
cargo clippy --all-targets -- -D warnings
cargo run -p rede-app            # desktop app (excluded from the default build: it is slow to compile)
cargo test --release -p rede --test descarga banco -- --ignored --nocapture   # speed benchmark
```

Layout: `rede-core` (protocol, config, path safety), `rede-agent`, `rede-hub`, `rede` (CLI), `rede-app` (Tauri).
Architecture, phases and decisions are in [docs/PLAN.md](docs/PLAN.md); future ideas in [docs/ROADMAP.md](docs/ROADMAP.md) (the plan is in Spanish).
Run `git config core.hooksPath .githooks` once after cloning (secret scanning with `gitleaks`).

## Privacy

Files never leave the computers that own them; the hub only passes them through. There is no cloud. Text and links shared through the hub are kept in memory for 24 hours.

## License

Rede is free software under the [GNU General Public License, version 3 or (at your option) any later version](LICENSE).

Third-party code: the viewer bundles [PDF.js](https://github.com/mozilla/pdf.js) 3.11.174 (Apache-2.0, see
`crates/rede-app/web/vendor/pdfjs/`).
