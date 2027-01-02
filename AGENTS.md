# Rede

Personal tool to browse and download, from one web page, the files shared by several computers (hub + agents, CLI and Tauri app). GPL-3.0-or-later.
Architecture, phases and decisions: `docs/PLAN.md` (read it before implementing a phase and tick the phase when done). Ideas: `docs/ROADMAP.md`.

## Working with this user

The user does not know servers or network programming and does this project to learn. Talk in Spanish, explain each new concept the first time (what it is and why), and end each phase with a command they can run to see it work.

## Model split (Claude Code; ignore with other assistants)

- Opus plans phases, decides architecture, protocol and dependencies, reviews security (`Agent`, `subagent_type: "Plan"`, `model: "opus"`).
- Sonnet writes code and tests (main session or `Agent` with `model: "sonnet"`). Haiku searches and does mechanical tasks (`Explore`, `model: "haiku"`).
- Do not use `subagent_type: "fork"` (it ignores `model`). Subagents start with no context: give them the task, files and the security rules below.
- Per phase: Opus plans, Sonnet implements, cargo green, explain to the user.

## Commands

```bash
cargo build
cargo test                       # CI: cargo test --locked --no-fail-fast
cargo clippy --all-targets -- -D warnings
cargo fmt
cargo test -p rede-app && cargo clippy -p rede-app --all-targets -- -D warnings
cargo run -p rede -- <subcommand>
cargo run -p rede-app
./scripts/instalar.sh            # package with app and CLI (Windows: scripts\instalar.ps1)
cargo test --release -p rede --test descarga banco -- --ignored --nocapture   # speed benchmark
systemctl --user start docker-desktop                                          # before the Pi package
DOCKER_CONTEXT=desktop-linux ./scripts/paquete-rpi.sh                          # .deb in target/rpi/
```

Build the Pi package only when the user asks. Once after cloning: install `gitleaks` and run `git config core.hooksPath .githooks`.

## Layout

Cargo workspace, 2024 edition, one binary `rede`.

- `rede-core`: protocol, config, path safety (used by hub and agent).
- `rede-agent`: scanning and hub connection. `rede-hub`: axum server and web.
- `rede-index`: content search (mini-LSM, TF-IDF, document-reading child process), used by the agent.
- `rede`: CLI. `rede-app`: Tauri desktop app (web without node), outside `default-members`.
- `rede-agent` and `rede-hub` do not depend on each other; shared code goes in `rede-core`. Add each dependency in the phase that uses it.

## Non-negotiable security rules

- Paths: canonicalize, check they stay inside the shared folder, reject symlinks and dotfiles. With tests.
- `unshare` is immediate: every download is validated against the current config, never against the index.
- Always stream: never load a whole file into memory.
- Auth on hub and agents: one pass per device (the hub stores only its hash; the device name comes from the pass, never from JSON). An upload `req_id` is usable only by the device it was asked of. Web uses a password (Argon2) and an `HttpOnly; SameSite=Strict` cookie.
- The hub speaks only HTTPS (own certificate; agents pin its fingerprint) and listens on `127.0.0.1` by default; `--bind 0.0.0.0` opens it to the LAN. Never open router ports: away from home, use Tailscale.
- The agent does not listen on the network, except direct download and direct send to the inbox (only with the inbox on): a port for a few seconds, only if the hub asks, on the IP used to talk to it, TLS with a fingerprint the app pins and a single-use request. The web session never goes to the agent; `unshare` cuts the download and turning the inbox off cuts the send.
- Shared files are untrusted in the browser: serve with `X-Content-Type-Options: nosniff`, never execute HTML/SVG in the hub's origin.
- A hub found by mDNS is untrusted: pair with PAKE (`rede_core::pake`): the code never travels and the password is sent only after the hub proves the code with the TLS key being seen. The password-less path (`/api/join`, `--fingerprint`) is accepted only from the hub's own machine.
- Read-only except the inbox and briefcases; `shares` are never written from outside.
  - Inbox: off by default, the receiver picks the folder, the sender never picks a path, nothing is overwritten, deleted or executed.
  - Briefcases (same folder on two devices): enabled on both, each owner picks theirs, only the paired device touches it (password and pass), nothing automatic; replaced or deleted files go first to `~/.rede/trash` (30 days), no deletion without a common manifest, nothing touched if the folder marker is missing.
- No tokens or keys in git.

## Protocol and design decisions

- Compatibility: the agent ignores an unknown `HubMsg`, but the hub drops the connection on an unknown `AgentMsg`. Send a new `AgentMsg` only as a reply to a new `HubMsg`. New fields are `#[serde(default)]`. Update the hub first.
- Do not: hash everything shared at start-up; add HTTP/2, QUIC or iroh; bundle Syncthing; native widgets; `blake3` in `rede-core` (breaks the Windows cross-clippy).
- The send queue lives in the sender (the hub stores no files); a file changed while queued is sent in its current version.
- Multi-range download is off by default until `rede bench` between two real machines shows at least 25 % gain to disk.
- Content indexing is off by default; the index is a cache.

## Languages

- All user-visible text: English (default) and Spanish (Spain): `tr!(en, es)` in Rust, `web/i18n.js` in the app. `--help` is English only.
- Code comments and plan: Spanish. README: English. Commits: Spanish, recent `docs:`/`ci:`/`test:` also.

## Git

- Commit with the globally configured git identity (GitHub noreply address). Do not override it.
- `git pull --rebase` before every push: several agents work on these repos.
- Never commit secrets (tokens, keys, cookies, `.env`).
- Commit or push only when the user asks.

## Platforms and traps

- Linux x86_64 (dev machine) and macOS 11 Big Sur x86_64 (hackintosh). Build the Mac version on the Mac; no cross-compilation from Linux.
- Windows 10/11: agent only, built on the PC with MSVC. From Linux only `cargo clippy -p rede-core --all-targets --target x86_64-pc-windows-gnu -- -D warnings`. On Windows also reject reparse points, hidden/system files, `:`, device names and names that are not the real one.
- The hub will run on a Raspberry Pi 4B (aarch64, 4 GB): keep it light.
- Use `rustls`, not OpenSSL. Keep web HTML/CSS/JS simple: Big Sur's WebKit is old.
- macOS stores file names in Unicode NFD: test with accents.
- `rede-app` is not built by plain `cargo build`/`test`: test it explicitly.
