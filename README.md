# Rede

See and download, from one web page, the files shared by your own computers.

Each computer runs an **agent** that shares the folders you choose. One always-on machine (a Raspberry Pi, for
example) runs the **hub**: it knows which computers are on and shows their files on a web page, in the desktop app
or from your phone. Files never leave the computers that own them; the hub only passes them through.

- **Browse and search** every device's shared folders, in the desktop app or in any browser.
- **Download** files, whole folders or a selection, several at once, with progress, speed and time left.
  Interrupted downloads resume where they stopped. Large ones go straight from the owning computer when possible.
- **Send files and folders** from one device to another's inbox (off by default; the receiver picks the folder).
- **Safe by design**: the hub only speaks HTTPS with a certificate the agents pin, devices pair with a short
  code plus the hub password (PAKE), and shared files are never executed or trusted by the browser.
- **No port forwarding, no cloud**: it works on your home network, and from outside with [Tailscale](docs/TAILSCALE.md).
- English and Spanish (Spain).

## Platforms

| System | Agent | Hub | App |
|---|---|---|---|
| Linux (x86_64, aarch64) | yes | yes | yes |
| macOS 11+ (x86_64) | yes | yes | yes |
| Windows 10/11 (x86_64) | yes | no | yes |

The Raspberry Pi 4B is the intended hub. Build each package on its own system (see below).

## Install

```sh
./scripts/instalar.sh            # Linux: .deb with app and CLI. macOS: installs Rede.app and links `rede`
scripts\instalar.ps1             # Windows
DOCKER_CONTEXT=desktop-linux ./scripts/paquete-rpi.sh   # Raspberry Pi .deb, built on a PC with Docker
```

You need [Rust](https://rustup.rs) (the scripts install `tauri-cli` if it is missing). Open the app and follow
the setup wizard.

## Command line

```sh
rede share ~/Music               # share a folder
rede hub --help                  # run the hub (the app can do it for you)
rede invite                      # on the hub: a single-use pairing code
rede join                        # on another device: asks for that code and the hub password
rede inbox ~/Received            # receive files sent from your other devices (off by default)
rede send laptop photo.jpg       # send a file to another device
rede --help                      # everything else
```

## Develop

```sh
cargo build
cargo test
cargo clippy --all-targets -- -D warnings
cargo run -p rede-app            # desktop app (excluded from the default build: it is slow to compile)
```

Layout: `rede-core` (protocol, config, path safety), `rede-agent`, `rede-hub`, `rede` (CLI), `rede-app` (Tauri).
Architecture, phases and decisions are in [docs/PLAN.md](docs/PLAN.md); future ideas in [docs/ROADMAP.md](docs/ROADMAP.md).
Run `git config core.hooksPath .githooks` once after cloning (secret scanning with `gitleaks`).

## License

Rede is free software under the [GNU General Public License, version 3 or (at your option) any later version](LICENSE).

Third-party code: the viewer bundles [PDF.js](https://github.com/mozilla/pdf.js) 3.11.174 (Apache-2.0, see
`crates/rede-app/web/vendor/pdfjs/`).
