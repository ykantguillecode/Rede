# Rede

Herramienta personal para ver y descargar desde una web los archivos compartidos por varios ordenadores.
Arquitectura, fases y decisiones: `docs/PLAN.md`. Léelo antes de implementar una fase y marca la fase al terminarla.

## Con quién trabajas

El usuario no sabe de servidores ni de programación de red y hace este proyecto para aprender.
Habla en español, explica cada concepto nuevo la primera vez que aparezca (qué es y por qué se usa)
y termina cada fase con un comando que pueda ejecutar para verla funcionar.

## Coordinación de modelos

Cuando haya que programar, el trabajo se reparte así (petición expresa del usuario):

| Tarea | Modelo | Cómo |
|---|---|---|
| Planificar una fase, decidir arquitectura, protocolo o dependencias, revisar seguridad | Opus | `Agent` con `subagent_type: "Plan"`, `model: "opus"` |
| Escribir y editar código y tests, arreglar errores | Sonnet | la sesión principal, o `Agent` con `model: "sonnet"` |
| Buscar, grep, localizar archivos, tareas mecánicas simples | Haiku | `Agent` con `subagent_type: "Explore"`, `model: "haiku"` |

- No uses `subagent_type: "fork"` para esto: un fork ignora `model`.
- Un subagente arranca sin contexto: pásale la tarea, los archivos relevantes y las reglas de seguridad de abajo.
- Flujo por fase: Opus planifica → Sonnet implementa → `cargo` en verde → explicar al usuario.

## Estructura

Workspace de Cargo, edición 2024. Un solo binario, `rede`.

- `crates/rede-core`: protocolo, config, seguridad de rutas. Lo usan hub y agente.
- `crates/rede-agent`: escaneo y conexión con el hub.
- `crates/rede-hub`: servidor axum y web.
- `crates/rede-index`: búsqueda en el contenido (mini-LSM, TF-IDF y el proceso hijo que lee documentos). Lo usa el agente.
- `crates/rede`: CLI.
- `crates/rede-app`: app de escritorio (Tauri, web sin node). Fuera de `default-members`.

`rede-agent` y `rede-hub` no dependen uno del otro; lo compartido va a `rede-core`.
Añade cada dependencia en la fase que la use.

## Comandos

```bash
cargo build
cargo test
cargo clippy --all-targets -- -D warnings
cargo fmt
cargo run -p rede -- <subcomando>
cargo run -p rede-app
./scripts/instalar.sh            # paquete con app y CLI (Windows: scripts\instalar.ps1)
cargo test -p rede-app && cargo clippy -p rede-app --all-targets -- -D warnings
cargo test --release -p rede --test descarga banco -- --ignored --nocapture   # banco de velocidad
systemctl --user start docker-desktop                                        # antes del paquete de la Pi
DOCKER_CONTEXT=desktop-linux ./scripts/paquete-rpi.sh                        # .deb en target/rpi/
```

El paquete de la Pi se construye solo cuando lo pide el usuario, no tras cada cambio.

Tras clonar, una vez: instalar `gitleaks` y ejecutar `git config core.hooksPath .githooks` (escaneo de secretos antes de cada commit).

## Reglas que no se negocian

- **Rutas**: canonicalizar, comprobar que siguen dentro de la carpeta compartida, rechazar symlinks y dotfiles. Con tests.
- **`unshare` es inmediato**: cada descarga se valida contra la config actual, nunca contra el índice.
- **Streaming siempre**: nunca cargar un archivo entero en memoria.
- **Auth en hub y agentes**: un pase por equipo (el hub solo guarda su hash; el nombre del equipo sale del pase, nunca del JSON). Un `req_id` de subida solo lo puede usar el equipo al que se le pidió. La web va con contraseña (Argon2) y cookie `HttpOnly; SameSite=Strict`.
- **El hub solo habla HTTPS** (certificado propio; los agentes fijan su huella) y por defecto escucha en `127.0.0.1`; `--bind 0.0.0.0` lo abre a la LAN. Nunca abrir puertos en el router: para salir de casa, Tailscale (fase 6b).
- **El agente no escucha en la red**, con dos excepciones: la bajada directa y el envío directo a la bandeja (solo
  con la bandeja encendida). Abre un puerto unos segundos, solo si se lo pide el hub, en la IP con la que habla con
  él, por TLS con huella que la app fija y un pedido de un solo uso. La sesión de la web nunca va al agente;
  `unshare` corta la bajada y apagar la bandeja corta el envío.
- **Los archivos compartidos no son de fiar en el navegador**: servirlos con `X-Content-Type-Options: nosniff` y sin ejecutar HTML/SVG en el origen del hub.
- **Un hub encontrado por mDNS no es de fiar**: se empareja con PAKE (`rede_core::pake`): el código no viaja nunca y
  la contraseña solo sale cuando el hub demuestra el código con la clave TLS que se está viendo. La vía sin
  contraseña (`/api/join`, `--fingerprint`) solo se acepta desde el propio equipo del hub.
- **Todo texto que vea el usuario va en inglés (por defecto) y español de España**: `tr!(en, es)` en Rust,
  `web/i18n.js` en la app. La ayuda de `--help` es solo en inglés.
- **Solo lectura, salvo la bandeja de entrada y los maletines**; los `shares` nunca se escriben desde fuera.
  Bandeja (enviar archivos entre equipos): apagada por defecto, la carpeta la elige quien recibe, quien envía nunca
  elige ruta, y no se sobrescribe, borra ni ejecuta nada.
  Maletines (`briefcases`, carpeta igual en dos equipos): se activan en los dos, cada dueño elige la suya, solo el
  equipo emparejado en ese maletín la toca (contraseña y pase), nada automático; lo sustituido o borrado va antes a
  `~/.rede/trash` (30 días), sin manifiesto común no se borra, sin marcador en la carpeta no se toca nada.
- **Nada de tokens ni claves en git.** Nada de abrir puertos en el router.

## Plataformas

- Linux x86_64 (máquina de desarrollo, Ubuntu) y macOS 11 Big Sur x86_64 (hackintosh).
- Windows 10/11 x86_64 solo como agente (el hub no). Se compila en el propio PC (MSVC). Desde Linux solo se puede
  comprobar `rede-core`: `cargo clippy -p rede-core --all-targets --target x86_64-pc-windows-gnu -- -D warnings`.
  Rutas en Windows: además, rechazar reparse points, ocultos/sistema, `:`, nombres de dispositivo y nombres que no sean el real.
- El hub acabará en una Raspberry Pi 4B (Linux aarch64, 4 GB de RAM): tiene que ser ligero.
- La versión de Mac se compila en el propio Mac; no intentes compilación cruzada desde Linux.
- Usa `rustls`, no OpenSSL. Web con HTML/CSS/JS sencillo: el WebKit de Big Sur es antiguo.
- macOS guarda nombres de archivo en Unicode NFD: prueba con tildes.
