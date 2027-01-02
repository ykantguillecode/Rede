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
- [x] **5. Web** embebida, ya con auth; a partir de aquí se puede escuchar en la LAN.
      Aprendes: HTML/JS mínimo, MIME. Prueba: abrirla en el móvil y ver un vídeo.
- [x] **6. HTTPS propio** (`rustls` + `ring`, certificado autofirmado del hub; el agente fija la huella de su clave).
      Aprendes: TLS, certificados, fijar huellas (pinning). Prueba: `curl -k https://IP:7070/`.
- [x] **6b. Tailscale** (opcional, para entrar desde fuera de casa): guía y prueba con datos móviles.
      Rede no depende de él: solo hay que dar de alta su nombre con `rede hub --name`. El hub marca la IP `100.x` de Tailscale al arrancar. Guía: `docs/TAILSCALE.md` (probar con datos móviles queda por hacer).
- [x] **7. `notify`**: cambios al momento. Prueba: crear un archivo y verlo aparecer (~0,5 s).
      El agente vigila con inotify/FSEvents, espera 0,4 s a que se calme y reescanea. Se mantiene el reescaneo cada 10 s
      como red de seguridad (cambios de config, avisos perdidos). Sin probar en macOS (FSEvents) ni con más de ~8000 carpetas
      en Linux (límite `fs.inotify.max_user_watches`: avisa y sigue con el reescaneo de 10 s).
- [x] **7b. Windows (agente)**: `share`, `unshare`, `list`, `join`, `agent`. El hub sigue siendo Linux/macOS.
      Reglas de rutas propias de Windows en `rede-core/path.rs`. Solo comprobado que `rede-core` compila para Windows.
- [x] **8. Arranque automático**: `rede install-service agent|hub` (systemd de usuario, LaunchAgent, Programador de tareas),
      `--print` para ver el archivo sin instalar. Prueba: reiniciar el equipo. Registros: `journalctl --user -u rede-agent`,
      `~/Library/Logs/rede-agent.log`, `~/.rede/agent.log`. Sin probar la instalación real en ningún sistema.
- [x] **9. Descubrimiento automático** con mDNS (`mdns-sd`, en `rede-core/discover.rs`): `rede discover` enseña hubs y
      equipos esperando emparejarse; `rede join --fingerprint …` sin dirección busca el hub y solo
      manda el código al que tenga esa huella. Encontrar no es confiar: unirse sigue
      pidiendo código y huella. El agente solo se anuncia mientras dura `rede join`; el hub, solo si no escucha en
      127.0.0.1 (`--no-mdns` lo apaga). Probado en Linux (con `avahi-browse` y en la misma máquina).
      Límites: una búsqueda puede salir vacía (repetir); 32 anuncios falsos pueden tapar al bueno (escribir la
      dirección); mdns-sd no limita su caché, así que el hub recrea el anunciador cada 2 min (una inundación desde la
      red aún puede gastar memoria en ese intervalo; `--no-mdns` lo evita); si cambia la IP del hub el agente no la busca solo (usar
      `nombre.local:7070` o reservar la IP en el router). Por Tailscale no hay mDNS. Sin probar: entre dos equipos, las
      dos interfaces de la Raspberry, el aviso del cortafuegos de Windows y Big Sur.
- [x] **10. App con Tauri** (`crates/rede-app`): carpetas, encender/apagar agente y hub (instalan el arranque
      automático de la fase 8), emparejar, invitar y olvidar equipos, icono en la bandeja. La ventana es solo un panel:
      el agente y el hub corren aparte (`rede-app agent|hub`). Probar: `cargo run -p rede-app`.
      Sin probar: pulsar los botones en pantalla, instalar el servicio desde la app, bandeja, selector de carpetas,
      Big Sur, Windows y emparejar entre dos equipos. Pendiente: instaladores (necesitan `tauri-cli`), icono de verdad
      (el actual es provisional), traer la ventana al frente al abrirla otra vez, elegir puerto.
      Aceptado: la dirección de un hub listado, escrita a mano, admite 16 caracteres de huella (64 bits no se falsifican).
      El servicio apunta al binario de la app: si se borra `target/` (`cargo clean`), deja de arrancar.

## Versión 0.2.0 (hecho)

- [x] **Enviar archivos a otro equipo**: en el que recibe, `rede inbox <carpeta>` (o «Recibir archivos» en la app); desde
      otro, `rede send <equipo> <archivos>`, el botón «Enviar archivos…» de la app o el de la web. Pasa en directo por
      el hub, sin guardarse en él: los dos tienen que estar encendidos, y no hay envío de carpetas ni reanudación.
- [x] **Buscador** en la app, en todos los equipos.
- [x] **Reanudar descargas** cortadas (ETag + If-Range): deja `archivo.part` y `archivo.part.etag` hasta terminar.
- [x] **Descargar varios archivos y carpetas** desde la app, de uno en uno. Los que ya están (mismo nombre y tamaño) se saltan.
- [x] **Recordar la contraseña del hub** en el llavero del sistema (solo la app). «Salir» la olvida.
- [x] **Interfaz renovada**: barra de ventana propia (sin la del sistema), paleta nueva (acento principal lima en el oscuro y
      púrpura en el claro, y el otro como acento pequeño), Bricolage Grotesque y JetBrains Mono junto a Inter, casillas
      alineadas, ordenar por columna, selección con Mayús/Ctrl y teclado, subir de nivel.
- [x] **Añadir varias carpetas a la vez** (selector, `rede share a b c` o soltándolas en «Este equipo»); los nombres de
      carpeta admiten espacios y tildes (`validate_share_name`). Soltar archivos sobre un equipo los envía a su bandeja
      (nunca dentro de una carpeta compartida: siguen siendo de solo lectura). Las rutas soltadas se quedan en Rust.
- Para recibir, el equipo necesita Rede 0.2.0; `~/Library` de macOS ya no se puede compartir (ni iCloud Drive, que vive dentro).
- Sin probar: la ventana sin barra del sistema (mover, redimensionar, maximizar) y el arrastrar y soltar en las ventanas reales de
  Linux, macOS y Windows; entre dos máquinas reales; el llavero (`cargo test -p rede-app -- --ignored`) en los tres sistemas; los
  diálogos de elegir archivos y carpetas en WebKitGTK y Big Sur; la marca de cuarentena en macOS y Windows; carpetas
  enormes; convivencia con binarios 0.1.0.

## Notas para fases futuras (de las revisiones de seguridad)

- `last_seen` se persiste cuando cambia el índice y, desde 0.6.0, al desconectar el agente. El índice vive en `~/.rede/devices/<equipo>.json`
  (el `hub.json` de la fase 1 ya no se usa).
- El `POST /upload` del agente usa `hyper` directamente (ya venía con axum), no `reqwest`.
- Fase 6 hecha: el hub solo habla HTTPS (sin HTTP en claro). `hub-key.pem` (0600) y `hub-cert.pem` se crean al primer
  arranque; el certificado se regenera con la MISMA clave si cambian las IPs/nombres o a los 700 días, así que las huellas
  fijadas siguen valiendo. `agent.json` lleva `hub_pin`. Los agentes de antes de la fase 6 hay que emparejarlos de nuevo
  (`rede forget` + `rede invite` + `rede join ... --fingerprint ...`).
- Fase 6, pendiente de probar: el navegador avisa una vez del certificado propio. Falta ver si el `<video>` de Safari/iOS
  funciona tras aceptar la excepción; si no, habrá que instalar el certificado como confiable, lo que exige `CA:TRUE`
  (hoy `curl --cacert` falla con KEYUSAGE_NO_CERTSIGN por ser un certificado de servidor). La clave no cambia, las huellas siguen.
- Fase 6, futuro: dominio propio + Let's Encrypt quitaría el aviso del navegador. Si cambia la IP con el hub encendido, solo los
  navegadores lo notan (certificado nuevo en el siguiente arranque).
- Fase 5 hecha: el hub escucha con `--bind` (0.0.0.0 para la LAN) y acepta `Host` que sean una IP o un nombre dado
  de alta (`--name`, `localhost`, `<hostname>.local`). La IP y el `.local` son orígenes distintos: cada uno pide login.
  Throttle de login y de `/api/join` por IP (IPv6 por /64). Bucle de aceptación propio: 64 conexiones, 10 s de cabeceras.
- Fase 5 pendiente de probar en el móvil y en Safari 14: que `<video>` mande la cookie `SameSite=Strict` y que reproduzca
  una respuesta con `Content-Disposition: attachment`. Si no, `SameSite=Lax` (el GET de `/dl` es de solo lectura) y/o
  `inline` solo para los tipos de `media_type`.
- ETag e `If-Range` (fase 5, aplazado): hoy no mandamos validador, así que un `If-Range` recibe 200 entero, que es correcto.
  Hacerlo bien exige un campo en el protocolo y que el agente calcule el ETag.
- Fase 5, mejoras de la web (no urgentes): ordenar y filtrar por tipo, paginar si algún equipo pasa de ~100 000 archivos
  (hoy `/api/files/{device}` manda la lista entera, ~100 B por archivo).

- Si algún día el hub corre en macOS: APFS no distingue mayúsculas y `Mac` / `mac` compartirían archivo en `devices/`.

## Descartado para la v1

- **QUIC (`quinn`)**: demasiados conceptos a la vez para empezar.
- **iroh**: muy interesante para agente↔hub, pero el navegador del móvil no lo habla. Candidato a v2.
- **Go**: encajaría bien, pero desde Go 1.25 no funciona en Big Sur. Rust sí.

## Sin comprobar

- Que todo compile y funcione en el hackintosh. Se compila allí mismo con rustup.
- WebKit y Tauri 2 en Big Sur.
- En el hackintosh: que `canonicalize` devuelva las mayúsculas reales (APFS no distingue mayúsculas
  y la validación de carpetas prohibidas sí). Probar `rede share` con la ruta en otras mayúsculas.

## Sin comprobar (Windows y arranque automático)

- En un Windows real: compilar (rustup con MSVC + Visual Studio Build Tools, «Desarrollo de escritorio con C++», que `ring`
  necesita), `cargo test`, los tests `cfg(windows)`, que `schtasks /Create /XML` funcione sin administrador, que
  `FreeConsole` cierre la ventana con Windows Terminal, que las carpetas OneDrive se rechacen y que `notify` no impida renombrar.
- Límite conocido en Windows: entre comprobar y abrir un archivo, un cambio no se detecta (no hay identificador estable en std).
- macOS: `launchctl bootstrap` en Big Sur y que TCC deje leer `~/Documents` (puede pedir Acceso total al disco).
- Raspberry: `loginctl enable-linger` y que tras reiniciar el certificado incluya la IP de la LAN (la unidad de usuario no
  espera a la red).
- Windows, mejora pendiente (revisión de seguridad): cambiar una carpeta intermedia por una junction entre la comprobación y
  la apertura sacaría la lectura de la carpeta compartida (exige poder escribir en ella). Arreglo: `GetFinalPathNameByHandleW`
  tras abrir (`windows-sys`, feature `Win32_Storage_FileSystem`).
- Los registros del agente (`agent.log` en Windows, `StandardOutPath` en macOS) solo rotan al arrancar en Windows y nunca en
  macOS; un bucle de errores puede llenarlos.

## Instalación y primera ejecución

- `scripts/instalar.sh` (Linux: paquete `.deb`; macOS: copia `Rede.app` a Aplicaciones y enlaza `rede` en `/usr/local/bin`)
  y `scripts/instalar.ps1` (Windows: instalador NSIS que añade `rede` al PATH). Cada uno incluye la app y el comando.
- Arranque automático sin pedirlo: el agente al emparejar; el hub la primera vez que se ejecuta a mano (desde el próximo
  inicio de sesión) o al elegirlo en la app (solo en 127.0.0.1). «Apagar» o `uninstall-service` se recuerdan en
  `~/.rede/autostart.json`. No se registran binarios de `target/` ni rutas temporales. `--no-autostart` lo evita.
- Al desinstalar el `.deb` o borrar la app en macOS, el servicio de usuario queda: antes, «Apagar».
- Sin probar: instalar el `.deb` de verdad, todo lo de macOS y Windows (incluidos los scripts y el gancho de PATH), y la
  interfaz en WebKitGTK o Big Sur (las capturas se hicieron con Chromium).
- En la Raspberry no se usa el `.deb` (arrastra WebKit y GTK y compilar Tauri allí es lento): `cargo install --path crates/rede`.
- Pendientes de la revisión: un `autostart.json` corrupto cuenta como «sin decidir»; un servicio borrado a mano se
  reinstala; `elegir` se puede llamar fuera de la primera vez; `ln -sf` pisa un `/usr/local/bin/rede` previo; tras
  actualizar en Windows el agente vuelve a encenderse al abrir la app.

## Idioma, ajustes y aspecto (hecho)

- Inglés por defecto, español de España opcional. Se elige en la app (Configuración) o con `rede language es`;
  queda en `~/.rede/settings.json` y lo releen agente, hub y app.
- Tema claro, oscuro o el del sistema en la app. La web del hub sigue el tema del dispositivo que la mira.
- Paleta #5603AD / #8367C7 / #B3E9C7 / #C2F8CB / #F0FFF1, fuente Inter incluida (OFL), logo en
  `crates/rede-app/web/logo.svg` (los iconos salen de él con `cargo tauri icon`).


## Unirse con código y contraseña (hecho)

- `rede join` (o el formulario de la app) pide el código de `rede invite` y la contraseña del hub. Sin huella.
  Por debajo es PAKE (SPAKE2, `/api/pair`). `spake2` 0.4 no tiene auditoría externa.
- La vía antigua (`--fingerprint`, `/api/join`), solo código, se acepta únicamente desde el propio equipo del hub.
- En la app: elegir «hub» pide la contraseña y lo abre a la red de casa; «Ver archivos» abre la web; añadir una
  carpeta en el equipo del hub lo empareja solo. Se conserva el `--bind` que ya tuviera.
- El agente, tras tres fallos, busca el hub por mDNS (solo vale la clave fijada) sin reescribir `agent.json`.
- Sin probar: emparejar entre dos máquinas reales, el icono en la Raspberry, «Ver archivos» en macOS.

## Explorador de archivos en la app (hecho)

- Barra lateral de secciones (Archivos, Este equipo, Hub, Ajustes), panel de equipos con su estado y
  explorador con migas y descargas. Ventana de 1100×720.
- La app entra en el hub con la contraseña de la web (`rede_agent::web`), por TLS con la huella fijada;
  la cookie vive solo en memoria. El pase de agente no sirve para mirar archivos.
- Sin probar: el diálogo de guardar en WebKitGTK real, carpetas enormes, macOS y Windows.

## Interfaz compacta, red, visor y Tailscale (hecho)

- Diseño plano y compacto: sin tarjetas, márgenes iguales en todas las pestañas (`.pagina`), botones finos.
  «Este equipo» pasa a llamarse **Agente** (el hub es otra sección). Botones de ventana a la izquierda en macOS.
- El botón de recargar y el estado de los equipos se actualizan en todas las pestañas (antes solo en Archivos).
- Pestaña **Red**: esquema SVG con el hub en el centro y los equipos alrededor; al elegir uno, su estado,
  carpetas, si recibe archivos, «Ver archivos» y «Enviar archivos…».
- **Visor embebido** (fotos, PDF, audio, vídeo, texto/Markdown): protocolo `rede://` de Tauri (`visor.rs`) que pide
  al hub trozos con `Range` (2 MiB); la cookie nunca sale de Rust. Imágenes y texto se sirven enteros hasta 48 MiB
  (atajo: en memoria), texto con `ver_texto` (256 KiB). PDF con pdf.js 3.11.174 (`web/vendor/pdfjs`, Apache-2.0,
  `isEvalSupported:false`) dibujado en canvas (sin selección de texto). Markdown se ve como texto plano.
- **Tailscale** en Ajustes («Fuera de casa»): estado (instalado, conectado, hub abierto a la red, contraseña,
  nombre en el certificado), botón «Configurar automáticamente» (`expose_hub`: bind a la red + nombre MagicDNS +
  reinicio del servicio) y las órdenes manuales en «Opciones avanzadas». Ajustes también recoge la contraseña
  de la web y «visible en la red de casa».
- Una sola instancia (`tauri-plugin-single-instance`): abrir Rede de nuevo trae la ventana al frente.
- Web del hub con la misma paleta (solo CSS; sigue usando solo Inter).
- Icono de la bandeja en la Pi: el .deb instala `tray-icon-rede-0.png` en el tema `hicolor`.
- Sin probar: macOS (botones, estado, `rede://` y pdf.js en WKWebView), Windows, el icono en una Pi real,
  Tailscale en equipos reales, audio y vídeo (el WebKit de pruebas no tiene sonido; el protocolo sí contestó
  206 correcto), instancia única sin D-Bus, imágenes de más de 48 MiB.

## Velocidad, transferencias y asistente (0.3.0, hecho)

Medido en localhost con `cargo test --release -p rede --test descarga banco -- --ignored --nocapture`
(hub, agente y cliente comparten máquina: sirve para comparar, no como velocidad real).

| Caso | Antes | Después |
|---|---|---|
| Bajar 1 archivo de 512 MiB | 0,49 s | 0,40 s |
| Bajar 500 archivos de 64 KiB, de uno en uno | 23,7 s | 2,1 s |
| Lo mismo, 3 a la vez | 7,7 s | 0,8 s |
| Enviar 500 archivos de 64 KiB (1 / 2 a la vez) | 24 s / 12 s | 2,1 s / 1,2 s |

- Casi toda la mejora en archivos pequeños es `TCP_NODELAY`. Además: hub y agente con 4 hilos, búferes de 256 KiB,
  ChaCha20 primero si la CPU no tiene AES (Raspberry Pi 4), y la lista de archivos solo se pide cuando cambia.
- Bajadas de 3 en 3 y envíos de 2 en 2 (`rede_agent::batch`): si el otro lado contesta «ocupado», baja el ancho.
- Panel de transferencias (barra, bytes, velocidad, tiempo restante, flujos, cancelar). Envío de carpetas: la ruta
  viaja en el nombre (`Fotos - 2024 - a.jpg`) porque quien envía nunca elige ruta. «Enviar al equipo» pasa lo
  marcado de un equipo a otro sin guardarlo aquí (los bytes sí pasan por la app).
- **Bajada directa** (desde 16 MiB, solo la app): `POST /api/direct/…` → el agente abre unos segundos un puerto
  en la IP con la que habla con el hub, con TLS y huella que la app fija y un pedido de un solo uso. Es el único
  momento en que un agente escucha. Si falla, va por el hub. No la ofrece el agente de Windows.
- Descartado con motivo: varios rangos por archivo por defecto (ver 0.8.0, abajo: están, pero apagados),
  HTTP/2 (todo por una sola conexión TCP) y QUIC (entre redes ya está Tailscale).
- Asistente paso a paso en el primer arranque.
- Sin probar: la bajada directa y el rendimiento entre dos máquinas reales, la Raspberry, Wi-Fi, Tailscale,
  Big Sur, Windows y los diálogos de elegir carpetas.

## Integridad y subidas reanudables (0.4.0, hecho)

Detalle en `PLAN-0.4.md`. Un envío cortado sigue por donde iba y cada archivo enviado o bajado desde la app se
comprueba con su huella BLAKE3 (un resumen de 32 bytes: si cambia un byte, cambia entera). Para verlo:
`cargo test -p rede --test reanuda`.

Dos diferencias con el plan:

- Al reanudar, quien recibe calcula la huella al final, leyendo el archivo del disco, y no antes de seguir:
  antes pararía el envío más de lo que el hub aguarda.
- Una bajada solo se repite una vez: si el archivo sigue cambiando, se queda «sin comprobar».

Para que los archivos pequeños no vayan más lentos que en 0.3.0 (medido con `banco`):

- Hasta 1 MiB, la huella viaja con el propio archivo (`x-rede-blake3`) y no se pregunta aparte.
- Hasta 8 MiB, si quien recibe ya contestó a una oferta, se envía sin preguntar antes; tras un corte sí.
- Las conexiones TLS reanudan la sesión anterior (se ahorran el certificado). Hay una configuración por huella,
  nunca compartida: al reanudar no se vuelve a mirar la huella.

Sin comprobar: el flujo de CI en GitHub y la compilación en Windows y macOS.

## Cola de envío (0.5.0, hecho)

Detalle en `PLAN-0.4.md`. Si el otro equipo está apagado, `rede send` y la app apuntan el envío y el agente de
este equipo lo manda cuando aquel aparece (`rede outbox` para verlos o cancelarlos). Se guarda la ruta, no una
copia. Los dos tienen que coincidir encendidos alguna vez. Desde el navegador no hay cola. Para verlo:
`cargo test -p rede --test cola`. Sin probar entre dos máquinas reales ni la lista «En espera» en la ventana.

## Monitor de estado (0.6.0, hecho)

Detalle en `PLAN-0.4.md`. El mapa de la app y la web muestran versión, sistema, latencia, espacio libre, cola y
los cambios de las últimas 24 h de cada equipo; el equipo que además es el hub sale una sola vez, en el centro
(se sabe por la IP de su conexión, nunca por el nombre). `GET /api/status` da lo mismo en JSON y `rede status`
(o `--json`) el estado del agente de este equipo. Para verlo: `cargo run -p rede -- status` con el agente en marcha. Sin probar a ojo en la
ventana ni en el navegador, ni entre dos máquinas reales.

## Velocidad (0.8.0, hecho)

Detalle y tablas en `PLAN-0.4.md`. Las conexiones se reutilizan (500 archivos pequeños: de 2,22 s a 1,29 s) y los
archivos grandes pueden bajar en varios trozos a la vez, apagado de fábrica porque en localhost no gana
(512 MiB a disco: 983 MB/s con 1 trozo, 901 con 4). Para medirlo entre tus dos equipos:

```bash
rede bench <equipo> <carpeta/archivo>
```

## Búsqueda en el contenido (0.9.0, hecho)

Detalle en `PLAN-0.4.md`. Con `rede index on` (o en los ajustes de la app) el agente indexa en segundo plano el texto
de lo que comparte; `rede search <palabras>`, la casilla «En el contenido» de la app y de la web preguntan a los
equipos encendidos. Apagado de fábrica; al apagarlo se borra el índice. Para verlo:

```bash
cargo test -p rede --test busca
```

## Maletines (0.10.0, hecho)

Original en un equipo y copia en otro, igualadas al pulsar «Actualizar», que enseña antes qué va a pasar. Tres
bandas por huella BLAKE3 contra el último manifiesto; conflicto: se guardan los dos; lo sustituido y lo borrado, a
`~/.rede/trash` 30 días. Detalle en `docs/PLAN-0.4.md`. Sin probar entre dos máquinas, en Mac ni en Windows.

## Comparado con otros proyectos

- **Lo propio de Rede**: catálogo permanente de varios equipos con buscador, bajar sin que nadie acepte al otro
  lado, uso desde el móvil sin instalar nada, contraseña más huella fijada, solo lectura con bandeja opcional.
  LocalSend, croc y magic-wormhole son para envíos puntuales; Syncthing copia carpetas en cada equipo; dufs,
  miniserve y copyparty sirven un solo ordenador.
- **Lo que no tiene**: apps móviles, sincronización,
  conexión entre redes sin Tailscale.

## Escritorio (0.7.0, hecho)

Detalle en `PLAN-0.4.md`. «Enviar con Rede» y «Compartir en Rede» en el menú del gestor de archivos (se instalan
desde Ajustes o con `rede integrate kde`), siempre confirmando en la ventana; panel pequeño en la bandeja y widget de
Plasma.

Revisión de seguridad de la cola (0.5.0), corregido: el identificador deja de valer aunque quien envía corte tras el
último byte; quitar, olvidar o cambiar la contraseña cortan el envío en curso; se autoriza también el nombre; tres
huellas distintas seguidas dejan el envío como fallido.

## 0.11 (hecho)

En este orden; compilar de una en una. Ningún `AgentMsg` nuevo (un hub antiguo cortaría); actualizar primero el hub.

- [x] 0. Reutilizar conexiones: `close` en la subida solo si se paró a medias (`download.rs`), `pool::send` en
      `inbox::pick_up`; `rede send` imprime MB/s.
- [x] 1. Icono y manifest de la web (rutas públicas, `manifest-src 'self'` en las CSP).
- [x] 2. Carpeta en `.zip` desde la web (`rede-hub/src/zip.rs`, sin comprimir, en streaming, máx. 2 a la vez,
      cada archivo validado al momento, corte = error; lo que no entra, en `NOT-INCLUDED.txt`).
- [x] 3. Tablón de texto y enlaces en el hub (memoria, 50 × 16 KiB, 24 h; `textContent`; solo http/https son enlace).
- [x] 4. Wake-on-LAN desde el hub (MAC por `/proc/net/arp`, no sale del hub).
- [x] 5. «Enviar al equipo» copiado por el hub (`POST /api/copy/...`), sin pasar por la app.
- [x] 6. Miniaturas: `HubMsg::Thumb` (PROTO 8), proceso hijo de `rede-index` con `image`; web sin `loading=lazy`
      ni `aspect-ratio` (Safari de Big Sur).
- [x] 7. Envío directo a la bandeja (aprobado): `POST /api/direct-send/...` y `HubMsg::Accept` (hub ≥ 0.11);
      el receptor abre el puerto solo con la bandeja encendida y guarda con el mismo código que por el hub. Solo
      archivos de más de 8 MiB enviados desde la app o `rede send`; un intento y, si falla, por el hub. La cola
      (`--queue` y reintentos) sigue por el hub.

Sin probar en equipos reales: el icono y las descargas en el iPhone con el certificado propio, Wake-on-LAN,
`.zip` de más de 4 GB y la ganancia de velocidad entre dos máquinas.
