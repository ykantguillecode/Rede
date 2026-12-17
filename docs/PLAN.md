# Rede: plan

Ver y descargar desde una sola web los archivos que comparten todos tus ordenadores.

## Arquitectura

```
   Mac              Linux            portátil
 [agente]          [agente]          [agente]
    │                 │                 │
    └──── cada agente llama al hub ─────┘
          y deja un WebSocket abierto
                      ▼
                    [hub]   Raspberry Pi 4B
                      ▲
                      │  web + descargas
              navegador / móvil
```

- **Los agentes llaman al hub, nunca al revés.** Un router deja salir conexiones y bloquea las
  que entran (NAT), así que un portátil en la uni puede llamar al hub pero el hub no puede llamarle.
- **Control por WebSocket**: heartbeat, hash del índice y órdenes del hub ("mándame este archivo").
- **Datos por una petición HTTP aparte por descarga**, para que un vídeo de 4 GB no bloquee el control.
- **Índice**: el heartbeat lleva un hash; el índice completo solo se envía si el hash cambia.
- **Fuera de casa**: Tailscale en el hub, el móvil y el portátil. El Tailscale actual pide macOS 12,
  así que el hackintosh (Big Sur) se queda en la LAN.

### La red de casa

La Raspberry (4B, 4 GB) hace de router para el hackintosh: `wlan0` va a la wifi de casa y `eth0`
por cable al hackintosh. El hub tiene que escuchar en las dos interfaces, y la dirección del hub
se configura por agente (el hackintosh usa la IP de `eth0`, el resto la de `wlan0`).
Se desarrolla en el Linux y el hub se muda a la Pi más adelante.

### Una descarga, paso a paso

1. Navegador → hub: `GET /dl/{equipo}/{share}/{ruta}` (con `Range` si salta dentro de un vídeo).
2. Hub → agente, por el WebSocket: `{req_id, share, ruta, range}`.
3. El agente valida el share contra su config actual y valida la ruta.
4. Agente → hub: `POST /upload/{req_id}` con el archivo en streaming (200 o 206).
5. El hub conecta ese cuerpo con la respuesta al navegador. No guarda nada. Sin agente en 10 s: 504.

## Crates

| Crate | Contiene |
|---|---|
| `rede-core` | mensajes del protocolo, config (`~/.rede/config.toml`), `safe_join`, tokens |
| `rede-agent` | escaneo, cliente WebSocket, subida de archivos con Range |
| `rede-hub` | servidor axum, estado de equipos, índice persistido, web embebida |
| `rede` | el binario: CLI `hub`, `join`, `agent`, `share`, `unshare`, `list` |

## Librerías (se añaden en la fase que las use)

`clap` CLI · `serde` + `serde_json` + `toml` datos y config · `tokio` async · `axum` (ws) servidor ·
`tokio-tungstenite` cliente WebSocket · `hyper` cliente HTTP · `tokio-util` streaming ·
`walkdir` recorrer carpetas · `getrandom` + `sha2` + `subtle` tokens · `tracing` logs · `notify` vigilar carpetas

## Fases

- [x] **0. Local**: config, `share` / `unshare` / `list`, `safe_join` con tests.
      Aprendes: crates, serde, path traversal. Prueba: `cargo test`, `rede share ~/Música && rede list`.
- [x] **1. Hub y heartbeat** (solo en `127.0.0.1`): lista de equipos, gris a los 35 s.
      Aprendes: cliente/servidor, HTTP, JSON. Prueba: `curl localhost:7070/api/devices`, matar el agente.
- [x] **2. WebSocket de control** + hash del índice.
      Aprendes: conexiones persistentes, reconexión. Prueba: reiniciar el hub y ver volver al agente.
- [x] **3. Descargas** en streaming con Range.
      Aprendes: streaming, códigos 206 y 504. Prueba: `curl -r 0-99 -i ...`; `curl --path-as-is .../../../etc/passwd` debe dar 403.
- [x] **4. Auth**: token por equipo (`rede join`) y login en la web.
      Aprendes: tokens, hashing, cookies. Prueba: `curl` sin token da 401.
- [ ] **5. Web** embebida, ya con auth; a partir de aquí se puede escuchar en la LAN.
      Aprendes: HTML/JS mínimo, MIME. Prueba: abrirla en el móvil y ver un vídeo.
- [ ] **6. Tailscale.** Aprendes: VPN, NAT. Prueba: abrir la web con datos móviles.
- [ ] **7. `notify`**: cambios al momento. Prueba: crear un archivo y verlo aparecer.
- [ ] **8. Arranque automático**: systemd y launchd. Prueba: reiniciar el equipo.
- [ ] **9. Descubrimiento automático** con mDNS (`mdns-sd`): el agente encuentra hubs en su red y el hub ve
      equipos con Rede sin emparejar. Encontrar no es confiar: unirse sigue pidiendo un código. Por Tailscale
      no hay mDNS, así que la dirección a mano se queda. Aprendes: multicast, DNS.
- [ ] **10. App con Tauri**: elegir desde la GUI si este equipo es hub, agente o ambos, emparejar con un hub
      encontrado, elegir carpetas, icono en la bandeja. Aprendes: apps de escritorio.

## Notas para fases futuras (de las revisiones de seguridad)

- `last_seen` solo se persiste cuando cambia el índice. El índice vive en `~/.rede/devices/<equipo>.json`
  (el `hub.json` de la fase 1 ya no se usa).
- El `POST /upload` del agente usa `hyper` directamente (ya venía con axum), no `reqwest`.
- Fase 4: guardar el equipo en `download::Pending` y compararlo con el del token en `/upload`.
- Fase 5 (hecho en la 4: cookie `SameSite=Strict`). Pendiente al escuchar en la LAN: el bloqueo de login
  es global (cualquiera puede bloquear al dueño) y el código de emparejamiento se quema por intentos sin
  mirar la IP: contar por IP. `/logout` debería rechazar un `Origin` ajeno (Safari 14 no manda `Sec-Fetch-Site`).
- Fase 6: el pase y la contraseña viajan en claro por HTTP; el agente no comprueba la identidad del hub.
- Fase 4/5: límite propio de subidas simultáneas en el agente; hoy solo limita el hub.
- Fase 5: tipos MIME reales e `inline` para ver vídeo (manteniendo CSP `sandbox` en `/dl`). ETag e `If-Range`.
- Fase 4: el nombre del equipo sale del token, no del JSON. Auth como middleware, antes de leer el cuerpo.
  Falta un comando para olvidar un equipo.
- Fase 5: al escuchar en la LAN, ampliar a la vez la lista de `Host` permitidos y limitar peticiones simultáneas.
  Pintar nombres con `textContent`, nunca `innerHTML`. Nombres NFC (Linux) frente a NFD (macOS).

- Si algún día el hub corre en macOS: APFS no distingue mayúsculas y `Mac` / `mac` compartirían archivo en `devices/`.
- Fase 5: `/api/devices` copia todos los índices en cada GET; usar `Arc<Shares>` antes de que la web lo consulte a menudo.

## Descartado para la v1

- **QUIC (`quinn`)**: demasiados conceptos a la vez para empezar.
- **iroh**: muy interesante para agente↔hub, pero el navegador del móvil no lo habla. Candidato a v2.
- **Go**: encajaría bien, pero desde Go 1.25 no funciona en Big Sur. Rust sí.
- **Enviar archivos de un equipo a otro**: exige que los agentes escriban en disco. La v1 es solo lectura.

## Sin comprobar

- Que todo compile y funcione en el hackintosh. Se compila allí mismo con rustup.
- WebKit y Tauri 2 en Big Sur.
- En el hackintosh: que `canonicalize` devuelva las mayúsculas reales (APFS no distingue mayúsculas
  y la validación de carpetas prohibidas sí). Probar `rede share` con la ruta en otras mayúsculas.
