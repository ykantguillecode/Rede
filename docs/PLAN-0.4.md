# Rede 0.4.0 → 0.10.0: plan

| Versión | Contenido | Depende de | Estado |
|---|---|---|---|
| 0.4.0 | BLAKE3, subidas reanudables, tests de Mac en CI | – | hecho (CI sin probar en GitHub) |
| 0.5.0 | Cola: envío con el receptor apagado | 0.4 | hecho |
| 0.6.0 | Monitor de estado; hub que también es agente | `proto` de 0.4 | hecho |
| 0.7.0 | Menús contextuales y panel de escritorio | 0.5, 0.6 | hecho (probado solo en Linux, sin instalar en un escritorio real) |
| 0.8.0 | Velocidad, midiendo antes | adelantable | hecho (sin medir entre dos máquinas) |
| 0.9.0 | Búsqueda en el contenido (mini-LSM + TF-IDF) | 0.4 | hecho (sin probar en la Pi ni entre dos máquinas) |
| 0.10.0 | Maletines (sincronizar carpetas) | 0.4, 0.5, 0.6 | hecho (sin probar entre dos máquinas, en Mac ni Windows) |

Cada fase termina con `cargo test`, `clippy -D warnings`, `fmt --check`, revisión de seguridad,
texto visible en `tr!`/`i18n.js` y `PLAN.md` al día.

**Compatibilidad**: el agente ignora un `HubMsg` desconocido, pero el hub corta ante un `AgentMsg` desconocido.
Un `AgentMsg` nuevo solo se manda como respuesta a un `HubMsg` nuevo. Campos nuevos: `#[serde(default)]`.

**No hacer**: hash de todo lo compartido al arrancar; HTTP/2, QUIC, iroh; Syncthing empaquetado; widgets
nativos (WidgetKit, Windows 11); `blake3` en `rede-core` (rompería el clippy cruzado a Windows).

## 0.4.0: integridad y subidas reanudables

Dependencia: `blake3 = "1"` solo en `rede-agent` (sin `rayon` ni `mmap`).

Reutilizar: `rede_core::incoming` (`clean_name`, `place`, `free_space`, `mark_downloaded`), `rede_core::path`
(`safe_open`, `rel_ok`), `rede_core::config` (`write_atomic`, `lock`), `rede_agent::upload` (`etag`, `prepare`,
`watcher`/`StillShared`, `body_of`), `rede_agent::inbox` (`decide`, `Reserved`, `write`), `rede_agent::web`
(`attempt`, `fetch_file`, `RETRIES`, `send_open`), patrón pedido + `oneshot` con `device` y `conn_id` de
`rede-hub/src/direct.rs`, pruebas `world()` de `crates/rede/tests/descarga.rs`.

### Protocolo (`rede-core/src/protocol.rs`)

```rust
pub const PROTO: u16 = 4;                  // 0 = 0.3.0 o anterior
pub const HASH_PATH: &str = "/api/hash";   // GET  {HASH_PATH}/{equipo}/{carpeta}/{ruta}
pub const OFFER_PATH: &str = "/api/offer"; // POST {OFFER_PATH}/{equipo}
pub const TRANSFER_HEADER: &str = "x-rede-transfer"; // id, 32 hex minúsculas
pub const OFFSET_HEADER: &str = "x-rede-offset";
pub const TOTAL_HEADER: &str = "x-rede-total";
pub const HASH_TAIL: u64 = 32;
// Hello y DeviceView: + #[serde(default, skip_serializing_if)] proto: u16
pub struct Offer  { pub id: String, pub name: String, pub size: u64, pub stamp: String } // stamp: etag del origen
pub struct Resume { pub id: String, pub offset: u64, pub total: u64 }
// Push: + #[serde(default, skip_serializing_if = "Option::is_none")] resume: Option<Resume>
// HubMsg:   Hash(Fetch), Offer { req_id: String, offer: Offer }
// AgentMsg: Answer { req_id: String, answer: Answer }
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Answer {
    Hash { status: u16, etag: String, blake3: String }, // 200|202|403|404|503
    Have { status: u16, offset: u64, name: String },    // 200|208|403|429|507
}
```
Ampliar el test `formato_en_el_cable`: los JSON de antes se siguen leyendo y `Hello` con `proto: 0` sale igual que hoy.

### Hub

- Nuevo `ask.rs`: `Hub.asking: HashMap<String, Asking{device, conn_id, reply}>` y
  `ask(state, device, min_proto, make) -> Result<Answer, StatusCode>`. Plazo 10 s, semáforo de 16.
  404 no existe, 503 apagado, 501 `proto < min_proto`. `Answer` solo vale si coinciden `device` y `conn_id`.
  Limpiar en `apply` (olvidar equipo) y al cerrarse la conexión.
- `GET /api/hash/…`: tras `require_login`, mismas comprobaciones de nombre y ruta que `download`.
- `POST /api/offer/{device}`: tras login, exige `SEND_HEADER`, cuerpo ≤ 4 KiB, id de 32 hex exactos.
- `send.rs`: con `TRANSFER_HEADER`, leer offset y total, exigir `content_length == total - offset + 32`
  (aritmética comprobada) y rellenar `Push.resume`. `Push.size` sigue siendo el `Content-Length`.
  422 (hash distinto) es estado final.

Los 32 bytes de BLAKE3 van al final del cuerpo: el emisor lee una sola vez y el receptor comprueba antes de colocar.
El hub no calcula nada.

### Receptor (`rede-agent/src/inbox.rs`)

- En la bandeja: `.rede-{id}.part` (0600) y `.rede-{id}.json` = `{"v":1,"name","total","stamp","created"}`.
- `~/.rede/received.json`: últimos 1000 `{id,name}` con `write_atomic`; un reintento tras perder la respuesta da 208.
- `Offer`: en `received` → 208. `.part` normal (`symlink_metadata`), JSON coherente (mismos `total` y `stamp`) y
  longitud ≤ total → 200 con `offset = len`; si no, 200 con 0. Espacio libre: `total - offset + MARGIN`.
- `Push` con `resume`: conjunto `ACTIVE` (mismo id a la vez → 429); abrir en añadir con `O_NOFOLLOW`, o
  `create_new` si offset 0; longitud distinta de `offset` → error; alimentar el hash con lo que ya había en
  `spawn_blocking`; escribir exactamente `total - offset` y leer los 32 de cola. Distinto: borrar y 422.
  Igual: `sync_all`, `mark_downloaded`, `place`, apuntar en `received`, borrar el JSON, 201.
- Corte: `flush` y conservar el `.part`. `Leftover` queda solo para envíos sin `resume`.
- Bandeja apagada o cambiada a mitad: cortar y borrar el `.part`.
- `sweep` al arrancar y cada hora: solo `.rede-{32hex}.{part,json}` con > 7 días, `.part` sin JSON y, si hay
  más de 32, los inactivos más viejos. Nunca los activos.

### Emisor (`rede-agent/src/web.rs`)

- `send_open` mantiene la firma: genera id y prueba `offer`; con 404 o 501 usa el camino actual (versiones 0.3.0).
- Bucle con `RETRIES`: oferta → hash de `[0, offset)` → cuerpo + cola. Antes de cada intento comparar tamaño,
  fecha e inodo; si cambió, id nuevo y desde cero. 422: un reintento completo con id nuevo, luego error.
- `progress` recibe `offset + movido`.
- El envío equipo a equipo y la web del navegador siguen sin reanudar.

### Bajadas comprobadas

- Nuevo `rede-agent/src/hash.rs`: caché en memoria `(raíz, ruta) → (etag, hash)`, tope 10 000, un cálculo a la vez.
  `HubMsg::Hash`: `Config::load` + `safe_open` como `prepare`; en caché con el mismo etag → 200, si no lanza el
  cálculo y contesta 202. Mientras calcula mira `StillShared` cada segundo; al acabar compara el etag otra vez.
- Cliente: hash mientras escribe (al reanudar, primero lo que había). Antes del `rename`, pedir `/api/hash` y
  repetir cada 2 s mientras dé 202. Iguales: colocar. Hash distinto con mismo etag: `discard()` y bajar una vez
  más. Etag distinto: volver a bajar. 404/501/sin respuesta: colocar y avisar «sin comprobar».
  `download` devuelve `{bytes, verified}`.
- `fetch_into`: mismo nombre y tamaño → comparar hashes antes de saltarlo; si difiere, «nombre (2)».

### CI

- Nuevo `.github/workflows/ci.yml` (push a main y PR, `contents: read`): Linux fmt+clippy+test; macOS
  `cargo test --locked` y `cargo clippy -p rede-app --all-targets`.
- `release.yml`: `MACOSX_DEPLOYMENT_TARGET=11.0` en Mac, tests también en Mac, y tras empaquetar comprobar con
  `vtool -show-build` que `minos` de `rede` y `rede-app` no supera 11.0.

### Tests (`crates/rede/tests/reanuda.rs` y unitarios)

Corte a mitad y reintento con offset > 0 y contenido idéntico; byte cambiado en el `.part` → 422, nada en la
bandeja, luego llega bien; respuesta final perdida → un solo archivo; mismo id a la vez → 429; `.part` cambiado
por symlink no escribe fuera; ids `../x`, cortos o con mayúsculas rechazados; otro equipo no contesta un `Answer`
ajeno; hash sin sesión 401 y tras `unshare` 404; `proto: 0` en cualquier lado usa el envío antiguo; `sweep` no
toca archivos ajenos ni activos.

## 0.5.0: cola de envío

La cola vive en quien envía; el hub autoriza y avisa, no guarda archivos. Los dos equipos deben coincidir
encendidos en algún momento. Desde el navegador no hay cola.

- Al encolar, la petición lleva la cookie (el dueño autoriza) y el `Bearer` (qué equipo es). El pase de agente
  sigue sin valer para `/api/send`.
- `PROTO = 5`, `HubMsg::Ready { device }`. `POST /api/queue/{device}` `{ids}`, `DELETE /api/queue/{id}`,
  `POST /agent/offer/{device}` y `/agent/send/{device}/{name}` (id registrado para ese emisor y destino).
- Hub: `~/.rede/queue.json` 0600, tope 5000, 30 días; se borra al terminar, cancelar, olvidar o cambiar contraseña.
- Agente: `outbox.rs`, un `~/.rede/outbox/{id}.json` por envío (guarda la ruta, no una copia). Reintenta al llegar
  `Ready` o cada 5 min. Reabre con `safe_open`/`O_NOFOLLOW`. Si el archivo cambió, el `stamp` no casa y el
  receptor empieza de cero. `hub_pin` distinto: no enviar.
- CLI `rede send` encola si está apagado; `rede outbox [--cancel id]`. App: «En espera» en transferencias.
- Al hacerlo: un envío reanudable va por `/api/resume` (un hub antiguo contesta 404 en vez de guardar la huella
  dentro del archivo); `DELETE /api/queue/{id}` pide solo el pase de quien encoló (cancelar no pide contraseña);
  cada entrada de `queue.json` lleva un sello de contraseña y pases, así caducan aunque cambien con el hub parado.

## 0.6.0: monitor

`DeviceView.on_hub = same_machine(ip)` y un solo nodo central en el mapa; `Hello` con versión/SO/arquitectura,
`Beat` con espacio libre, tiempo encendido y cola; `GET /api/status`; `last_seen` al desconectar; `rede status`.

Hecho así: el "tiempo encendido" es el del agente, no el del sistema (no exige dependencias). El agente deja
`~/.rede/agent-status.json` (0600) solo cuando algo cambia; `rede status` sabe si sigue vivo por el cerrojo
`agent.lock`. Estados: `online`, `silent` (más de 25 s sin nada), `old` (agente sin `info`) y `off`.
`on_hub` se guarda con el índice para que el equipo del hub siga siendo el nodo central con su agente apagado.

## 0.7.0: escritorio

`rede-app send <rutas>` y `share <carpetas>` vía `single_instance`, siempre confirmando en la ventana. KDE
(servicemenu, primero: es el escritorio de desarrollo), GNOME (extensión Python), Nemo, Windows (`HKCU` + «Enviar
a»), macOS (Acción rápida). «Compartir» solo en carpetas. Widget: ventana Tauri pequeña; después, plasmoide KDE.
Rutas nunca pasan por una shell.

Hecho: `rede_core::desktop` escribe las integraciones (Ajustes de la app y `rede integrate`), `rede-app send|share`
retiene las rutas hasta confirmarlas en la ventana, `panel.html` (bandeja) y plasmoide de KDE. Sin probar: menús en
un escritorio real, GNOME, Nemo, Windows, macOS, plasmoide cargado en Plasma, arrastrar sobre el panel.

## 0.8.0: velocidad

Medir primero con dos máquinas. Candidatos: reanudación TLS, reutilizar conexiones en archivos pequeños, coste del
agente en el hub. Varios rangos activados solo si la mediana mejora ≥ 25 % (archivos > 64 MiB, máximo 4).

Hecho:

- `rede bench <equipo> <carpeta/archivo> [--runs 5] [--dir .]`: 1, 2 y 4 trozos, por el hub y directo, solo red y
  escribiendo con huella, alternando el orden; mediana.
- `rede-agent/src/pool.rs`: conexiones HTTP reutilizadas (app↔hub y agente↔hub), por dirección y huella, 4 por
  destino, 5 s sin usar como mucho (el hub corta a los 10 s). Sesión, pase y `unshare` se comprueban en cada petición.
- `rede-agent/src/web/ranges.rs`: bajada en trozos, reanudable con `.part.map`, misma etiqueta en todos, huella del
  archivo entero al final. Ante algo raro (cambia, no entiende rangos) se baja de un tirón; con «ocupado», menos
  trozos. **Apagada por defecto** (Ajustes de la app): aquí no llega al 25 %. La app usa 3 trozos para dejar una
  plaza del agente libre, y solo al bajar un archivo suelto.
- La reanudación TLS ya estaba (0.4.0); `TCP_NODELAY` ya está en todas las conexiones.
- Agente en el equipo del hub: cada byte se cifra dos veces (agente→hub por loopback y hub→cliente). Solo se anota:
  quitarlo exigiría otro camino sin TLS dentro del hub.

Medido en localhost con `banco` (`TMPDIR=/dev/shm`; hub, agente y cliente en la misma máquina):

| Caso | Sin reutilizar | Reutilizando |
|---|---|---|
| Bajar 500 archivos de 64 KiB, de uno en uno | 2,22 s | 1,29 s |
| Lo mismo, 3 a la vez | 0,82 s | 0,49 s |
| Enviar 500 archivos de 64 KiB, 1 a la vez | 2,37 s | 2,07 s |
| Lo mismo, 2 a la vez | 1,30 s | 1,02 s |

| 512 MiB a disco con huella, por el hub (mediana de 5) | 1 trozo | 2 trozos | 4 trozos |
|---|---|---|---|
| MB/s | 983 | 914 | 901 |

Sin comprobar: dos máquinas reales (Wi-Fi, Tailscale, Pi), la bajada directa en trozos, latencia simulada y Windows.
Para activarla por defecto: `rede bench` entre dos equipos con ≥ 25 % a disco sin empeorar los demás casos.

## 0.9.0: búsqueda en el contenido

Cada agente indexa lo suyo (crate `rede-index`, mini-LSM propio sin WAL), el hub reparte la consulta y combina con
IDF global. Apagado por defecto. Primero texto/Markdown/CSV/JSON/código ≤ 8 MiB; luego docx/odt/PDF en un proceso
hijo con límites. Todo resultado se valida contra la config actual.

Hecho así (`PROTO = 6`, `HubMsg::Search`, `GET /api/search`):

- Las claves del índice usan la ruta de la carpeta, no su nombre: `unshare` oculta los resultados en el acto y el
  agente purga sus datos del disco en segundos (si el agente está parado, al volver a arrancar).
- Un segmento o manifiesto roto borra el índice entero y se vuelve a indexar: es una caché.
- Documentos (docx, odt, PDF con `pdf-extract`) hasta 32 MiB, en `rede __extract` / `rede-app __extract`: 20 s,
  512 MiB (solo se respeta de verdad en Linux; Windows no tiene límite de memoria), 2 MiB de salida.
- La prioridad baja (`nice`) solo se pone en Linux.

## 0.10.0: maletines

Enfoque recomendado: original + copia entre dos equipos, botón «Actualizar» con vista previa, comparación a tres
bandas contra un manifiesto base (BLAKE3). Conflicto: se guardan ambos. Nada se borra sin confirmar y va a una
papelera (30 días como mínimo, y 720 barridos horarios: la Pi no tiene reloj). Marcador obligatorio y parada si desaparece > 20 % o 50 archivos. Rompe la regla de «solo
lectura»: no se empieza sin que el usuario la cambie en `CLAUDE.md`.

Hecho así (`PROTO = 7`, `HubMsg::Briefcase`, `POST /api/briefcase/{equipo}`, `rede briefcase`, sección en la app):

- `rede-core/briefcase.rs` decide (puro y con tests); `rede-agent/briefcase.rs` lee, aplica y atiende al otro equipo.
- El hub es un tubo: no entiende ni guarda lo que pasa. Cada mensaje es JSON y, si toca, el archivo detrás.
- La base es lo que coincide en los dos manifiestos: si uno falta o se quedó atrás, no se borra por él.
- `add` en el original y `accept` en la copia, sin red: el código va a mano.
- Sin hacer: carpetas vacías (ni se crean ni se borran), fechas de modificación (no se copian), permisos de
  archivos nuevos, renombrados (son borrar y copiar), ver o recuperar la papelera desde la app.
- Límites: 100 000 archivos, y todas las huellas se calculan en cada vistazo (sin caché).

## Decisiones del usuario (aceptadas el 2027-01-01)

El usuario aceptó todas las recomendaciones y pidió implementar todas las fases seguidas.

1. La cola vive en quien envía.
2. Archivo cambiado mientras espera: se manda la versión actual.
3. Widget: panel propio y después plasmoide de KDE.
4. Motor de búsqueda propio; indexado apagado por defecto.
5. Maletines: original + copia con «Actualizar». Acepta cambiar la regla de solo lectura para los maletines
   (actualizar `CLAUDE.md` al empezar la 0.10.0, solo para ellos; `shares` sigue sin escritura).
