//! Agente: mantiene un WebSocket abierto con el hub, le dice que sigue aquí
//! y le manda la lista de archivos cuando el hub no la tiene.

mod scan;
pub mod tls;
mod upload;

use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use http_body_util::{BodyExt, Full, Limited};
use hyper_util::rt::TokioIo;
use rede_core::auth::hex;
use rede_core::config::{self, Config, validate_name, write_atomic};
use rede_core::discover::Found;
use rede_core::protocol::{AgentMsg, HubMsg, Shares};
use rede_core::tr;
use serde::{Deserialize, Serialize};
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpStream;
use tokio::sync::{Notify, Semaphore, watch};
use tokio::time::{Instant, MissedTickBehavior, timeout};
use tokio_rustls::client::TlsStream;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::{Error as WsError, Message};
use tokio_tungstenite::{WebSocketStream, client_async_with_config};

const EVERY: Duration = Duration::from_secs(10);
const DEAD_AFTER: Duration = Duration::from_secs(35);
/// Silencio que se espera tras un aviso de cambio antes de reescanear.
const SETTLE: Duration = Duration::from_millis(400);
/// Subidas a la vez. El hub ya limita el total; esto protege a este equipo.
const MAX_UPLOADS: usize = 4;

/// Lo que este equipo recibió al emparejarse. Vive en `agent.json` (permisos 0600).
#[derive(Serialize, Deserialize)]
struct Key {
    /// A este hub, y solo a este, se le manda el pase.
    hub: String,
    token: String,
    /// Huella (hex) de la clave pública del hub, fijada al emparejar.
    hub_pin: String,
}

fn read_key(home: &Path) -> io::Result<Key> {
    let missing = || {
        io::Error::new(
            ErrorKind::NotFound,
            tr!(
                "this device is not paired: run `rede invite` on the hub and `rede join <hub-address>` here",
                "este equipo no está emparejado: en el hub `rede invite` y aquí `rede join <dirección-del-hub>`"
            ),
        )
    };
    let bytes = std::fs::read(home.join("agent.json")).map_err(|e| match e.kind() {
        ErrorKind::NotFound => missing(),
        _ => e,
    })?;
    serde_json::from_slice(&bytes).map_err(|e| {
        io::Error::new(
            ErrorKind::InvalidData,
            tr!("agent.json is invalid or predates HTTPS ({e}): pair again with `rede join`", "agent.json no es válido o es de antes de HTTPS ({e}): vuelve a emparejar con `rede join`"),
        )
    })
}

/// Lo último que se sabe de este equipo: qué comparte.
#[derive(Clone)]
struct Snapshot {
    hash: String,
    shares: Arc<Shares>,
}

impl Snapshot {
    fn new(shares: Shares) -> Self {
        Snapshot {
            hash: scan::index_hash(&shares),
            shares: Arc::new(shares),
        }
    }
}

fn host_port(addr: &str) -> &str {
    let addr = addr.trim_end_matches('/');
    ["https://", "http://", "wss://", "ws://"]
        .iter()
        .find_map(|p| addr.strip_prefix(p))
        .unwrap_or(addr)
}

fn ws_url(addr: &str) -> String {
    format!("wss://{}/api/agent", host_port(addr))
}

fn parse_pin(hex: &str) -> io::Result<[u8; 32]> {
    rede_core::auth::from_hex32(hex.trim()).ok_or_else(|| {
        io::Error::new(
            ErrorKind::InvalidData,
            tr!(
                "invalid fingerprint: it is 64 hexadecimal characters",
                "huella no válida: son 64 caracteres hexadecimales"
            ),
        )
    })
}

/// Empareja este equipo con un hub: cambia el código de `rede invite` por un pase y lo guarda.
/// Devuelve el nombre con el que ha quedado registrado.
pub async fn join(
    home: &Path,
    hub: &str,
    name: Option<String>,
    code: &str,
    confirm: impl FnOnce(&str) -> bool,
) -> io::Result<String> {
    let name = match name {
        Some(n) => n,
        None => config::hostname()?,
    };
    validate_name(&name)?;
    let host = host_port(hub).to_owned();
    // Primero se mira QUIÉN contesta, y solo si es el hub esperado se le manda el código.
    let (probe, seen) = tls::connect(&host, None).await?;
    drop(probe);
    if !confirm(&hex(&seen)) {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            tr!(
                "the fingerprint does not match: the code was not sent",
                "la huella no coincide: no se ha enviado el código"
            ),
        ));
    }
    let token = request_token(&host, seen, &name, code).await?;
    // El bloqueo va después de la petición: si hub y agente comparten carpeta, el hub necesita el suyo.
    let _lock = config::lock(home)?;
    let key = serde_json::to_vec(&Key {
        hub: host,
        token,
        hub_pin: hex(&seen),
    })?;
    write_atomic(&home.join("agent.json"), &key)?;
    Ok(name)
}

/// ¿La huella que ha dado la persona es la del hub que contesta? Entera, o (solo si la dirección la
/// puso ella) sus últimos 16 caracteres o más: con menos se puede fabricar una que coincida.
pub fn pin_matches(typed: &str, seen: &str, full_only: bool) -> bool {
    let typed = typed.trim().to_ascii_lowercase();
    if full_only {
        typed.len() == 64 && typed == seen
    } else {
        typed.len() >= 16 && seen.ends_with(&typed)
    }
}

/// Sin dirección: prueba los hubs encontrados en la red y solo el de la huella dada recibe el código.
/// Cualquiera puede anunciarse, así que aquí no vale dejar que alguien elija de una lista.
pub async fn join_found(
    home: &Path,
    hubs: &[Found],
    name: Option<String>,
    code: &str,
    pin: &str,
) -> io::Result<String> {
    let mut last = tr!(
        "none found (firewall?)",
        "no aparece ninguno (¿cortafuegos?)"
    );
    for hub in hubs {
        let addr = hub.addr.to_string();
        let mut ours = false;
        let confirm = |seen: &str| {
            ours = pin_matches(pin, seen, true);
            ours
        };
        let attempt = join(home, &addr, name.clone(), code, confirm);
        match timeout(Duration::from_secs(15), attempt).await {
            Ok(Ok(name)) => return Ok(name),
            // Era el hub bueno y ha fallado otra cosa (código caducado...): no seguir probando.
            Ok(Err(e)) if ours => return Err(e),
            Ok(Err(e)) => last = format!("{addr}: {e}"),
            Err(_) => last = tr!("{addr}: no answer", "{addr}: no contesta"),
        }
    }
    Err(io::Error::new(
        ErrorKind::NotFound,
        tr!(
            "no hub with that fingerprint; {last}. Try typing its address",
            "no encuentro el hub con esa huella; {last}. Prueba escribiendo su dirección"
        ),
    ))
}

async fn request_token(host: &str, pin: [u8; 32], name: &str, code: &str) -> io::Result<String> {
    let other = |e: &dyn std::fmt::Display| io::Error::other(e.to_string());
    let body = serde_json::to_vec(&serde_json::json!({ "name": name, "code": code }))?;
    let (tcp, _) = tls::connect(host, Some(pin)).await?;
    let (mut sender, connection) =
        hyper::client::conn::http1::handshake::<_, Full<Bytes>>(TokioIo::new(tcp))
            .await
            .map_err(|e| other(&e))?;
    tokio::spawn(connection);
    let request = hyper::Request::post("/api/join")
        .header("host", host)
        .header("content-type", "application/json")
        .header("content-length", body.len())
        .body(Full::new(Bytes::from(body)))
        .map_err(|e| other(&e))?;
    let response = timeout(Duration::from_secs(10), sender.send_request(request))
        .await
        .map_err(|_| {
            io::Error::new(
                ErrorKind::TimedOut,
                tr!("the hub does not answer", "el hub no contesta"),
            )
        })?
        .map_err(|e| other(&e))?;
    let status = response.status().as_u16();
    let bytes = Limited::new(response.into_body(), 4096)
        .collect()
        .await
        .map_err(|e| other(&e))?
        .to_bytes();
    let fail = |msg: String| Err(io::Error::new(ErrorKind::PermissionDenied, msg));
    match status {
        200 => {
            let json: serde_json::Value = serde_json::from_slice(&bytes)?;
            json["token"].as_str().map(str::to_owned).ok_or_else(|| {
                io::Error::new(
                    ErrorKind::InvalidData,
                    tr!(
                        "the hub answered without an access token",
                        "respuesta del hub sin pase"
                    ),
                )
            })
        }
        400 => fail(tr!(
            "the hub rejects that name; pick another with --name",
            "el hub no acepta ese nombre; elige otro con --name"
        )),
        403 => fail(tr!(
            "wrong or expired code: get a new one with `rede invite` on the hub",
            "código incorrecto o caducado: pide uno nuevo con `rede invite` en el hub"
        )),
        409 => fail(tr!(
            "a device with that name is already paired: pick another with --name, or run `rede forget` on the hub",
            "ya hay un equipo emparejado con ese nombre: elige otro con --name, o `rede forget` en el hub"
        )),
        s => fail(tr!("the hub answered {s}", "el hub contestó {s}")),
    }
}

fn snapshot(home: &Path, user_home: &Path) -> io::Result<Snapshot> {
    Ok(Snapshot::new(scan::scan(
        &Config::load(home, user_home)?.shares,
    )))
}

/// Vigila las carpetas compartidas con los avisos del sistema (inotify en Linux, FSEvents en macOS).
/// Si falla (por ejemplo, demasiados archivos vigilados en Linux), el reescaneo periódico sigue valiendo.
struct Watch {
    roots: Vec<PathBuf>,
    _watcher: Option<notify::RecommendedWatcher>,
}

impl Watch {
    fn new(roots: Vec<PathBuf>, wake: Arc<Notify>) -> Self {
        use notify::{RecursiveMode, Watcher};
        let handler = move |_event: notify::Result<notify::Event>| wake.notify_one();
        let watcher = notify::recommended_watcher(handler).ok().map(|mut w| {
            for root in &roots {
                if let Err(e) = w.watch(root, RecursiveMode::Recursive) {
                    eprintln!(
                        "{}",
                        tr!(
                            "warning: cannot watch {}: {e} (checking every {EVERY:?})",
                            "aviso: no puedo vigilar {}: {e} (se mirará cada {EVERY:?})",
                            root.display()
                        )
                    );
                }
            }
            w
        });
        Watch {
            roots,
            _watcher: watcher,
        }
    }
}

/// Reescanea cuando el sistema avisa de un cambio (esperando a que se calme) y, de todos modos,
/// cada 10 s: así también se enteran los cambios de config y los avisos que se pierdan.
async fn scanner(home: PathBuf, user_home: PathBuf, tx: watch::Sender<Snapshot>) {
    let wake = Arc::new(Notify::new());
    let mut watch = Watch::new(Vec::new(), wake.clone());
    // La primera vuelta no espera: así se empieza a vigilar en el acto.
    let mut pause = Duration::ZERO;
    loop {
        tokio::select! {
            _ = tokio::time::sleep(pause) => {}
            _ = wake.notified() => {
                // Una copia grande manda miles de avisos: se espera a que pare para escanear una vez.
                while timeout(SETTLE, wake.notified()).await.is_ok() {}
            }
        }
        pause = EVERY;
        rede_core::i18n::reload();
        let (h, u) = (home.clone(), user_home.clone());
        match tokio::task::spawn_blocking(move || {
            let cfg = Config::load(&h, &u)?;
            Ok::<_, io::Error>((
                Snapshot::new(scan::scan(&cfg.shares)),
                cfg.shares.into_values().collect::<Vec<_>>(),
            ))
        })
        .await
        {
            Ok(Ok((new, roots))) => {
                if roots != watch.roots {
                    watch = Watch::new(roots, wake.clone());
                }
                tx.send_if_modified(|old| {
                    let changed = old.hash != new.hash;
                    if changed {
                        *old = new;
                    }
                    changed
                });
            }
            Ok(Err(e)) => eprintln!(
                "{}",
                tr!(
                    "cannot read the config: {e}",
                    "no puedo leer la config: {e}"
                )
            ),
            Err(e) => eprintln!("{}", tr!("scan failed: {e}", "falló el escaneo: {e}")),
        }
    }
}

pub async fn run() -> io::Result<()> {
    run_in(config::rede_home()?, config::user_home()?).await
}

/// Como `run`, con las carpetas dadas (así se puede probar sin tocar el entorno).
pub async fn run_in(home: PathBuf, user_home: PathBuf) -> io::Result<()> {
    let key = read_key(&home)?;
    let pin = parse_pin(&key.hub_pin)?;
    println!(
        "{}",
        tr!(
            "agent running, hub at {} (Ctrl-C to stop)",
            "agente en marcha, hub en {} (Ctrl-C para parar)",
            key.hub
        )
    );

    let work = async {
        let (h, u) = (home.clone(), user_home.clone());
        let first = tokio::task::spawn_blocking(move || snapshot(&h, &u))
            .await
            .map_err(io::Error::other)??;
        let (tx, rx) = watch::channel(first);
        tokio::spawn(scanner(home.clone(), user_home.clone(), tx));
        connect_loop(key.hub, key.token, pin, home, user_home, rx).await;
        Ok(())
    };
    tokio::select! {
        r = tokio::signal::ctrl_c() => r,
        r = work => r,
    }
}

/// Conecta con el hub y, cada vez que se corta, vuelve a intentarlo. No termina nunca.
async fn connect_loop(
    hub: String,
    token: String,
    pin: [u8; 32],
    home: PathBuf,
    user_home: PathBuf,
    mut snap: watch::Receiver<Snapshot>,
) {
    let mut wait = 1;
    let mut last_status = String::new();
    // Para que la app enseñe en qué está el agente, que corre en otro proceso.
    let status_file = home.join("agent-status.txt");
    let mut say = |status: String| {
        if status != last_status {
            println!("{status}");
            let _ = write_atomic(&status_file, status.as_bytes());
            last_status = status;
        }
    };
    // Uno para todas las conexiones: una reconexión no reinicia la cuenta de subidas.
    let uploads = Arc::new(Semaphore::new(MAX_UPLOADS));
    let url = ws_url(&hub);
    loop {
        // El hub solo nos manda órdenes cortas: no hay por qué aceptar mensajes grandes.
        let limits = WebSocketConfig::default()
            .max_message_size(Some(1 << 20))
            .max_frame_size(Some(1 << 20));
        let mut request = match url.as_str().into_client_request() {
            Ok(r) => r,
            Err(e) => {
                say(tr!(
                    "invalid hub address ({url}): {e}",
                    "dirección del hub no válida ({url}): {e}"
                ));
                tokio::time::sleep(Duration::from_secs(10)).await;
                continue;
            }
        };
        if let Ok(value) = HeaderValue::from_str(&format!("Bearer {token}")) {
            request.headers_mut().insert("authorization", value);
        }
        let connected = async {
            let (stream, _) = tls::connect(host_port(&hub), Some(pin)).await?;
            client_async_with_config(request, stream, Some(limits))
                .await
                .map_err(Fail::Ws)
        };
        match timeout(Duration::from_secs(10), connected).await {
            Ok(Ok((ws, _))) => {
                say(tr!("connected to {url}", "conectado a {url}"));
                let started = Instant::now();
                let reason = session(
                    ws,
                    &hub,
                    (&token, pin),
                    (&home, &user_home),
                    &uploads,
                    &mut snap,
                )
                .await;
                say(tr!(
                    "connection closed: {reason}",
                    "conexión cerrada: {reason}"
                ));
                // Solo una conexión que aguantó cuenta como buena. Si no, dos agentes con el
                // mismo nombre se echarían el uno al otro cada segundo.
                if started.elapsed() > EVERY {
                    wait = 1;
                }
            }
            Ok(Err(Fail::Ws(WsError::Http(res)))) if res.status() == 401 => {
                say(tr!(
                    "the hub does not recognise this device (did you `rede forget` it?): pair it again with `rede join`",
                    "el hub no reconoce este equipo (¿lo olvidaste con `rede forget`?): vuelve a emparejarlo con `rede join`"
                ));
            }
            // Una huella distinta no se reintenta en silencio: se dice claro, y no se envía el pase.
            Ok(Err(Fail::Io(e))) if e.kind() == ErrorKind::PermissionDenied => say(e.to_string()),
            Ok(Err(Fail::Io(e))) => say(tr!(
                "the hub is not responding at {url} ({e}). Still trying",
                "el hub no responde en {url} ({e}). Sigo intentándolo"
            )),
            Ok(Err(Fail::Ws(e))) => say(tr!(
                "the hub is not responding at {url} ({e}). Still trying",
                "el hub no responde en {url} ({e}). Sigo intentándolo"
            )),
            Err(_) => say(tr!(
                "the hub is not responding at {url}. Still trying",
                "el hub no responde en {url}. Sigo intentándolo"
            )),
        }
        // Espera creciente (1, 2, 4, 8, 10 s).
        tokio::time::sleep(Duration::from_secs(wait)).await;
        wait = (wait * 2).min(10);
    }
}

type Socket = WebSocketStream<TlsStream<TcpStream>>;

enum Fail {
    Io(io::Error),
    Ws(WsError),
}

impl From<io::Error> for Fail {
    fn from(e: io::Error) -> Self {
        Fail::Io(e)
    }
}

async fn send(ws: &mut Socket, msg: Message) -> Result<(), String> {
    match timeout(DEAD_AFTER, ws.send(msg)).await {
        Ok(r) => r.map_err(|e| e.to_string()),
        Err(_) => Err(tr!("the upload got stuck", "el envío se quedó atascado")),
    }
}

async fn say_to(ws: &mut Socket, msg: &AgentMsg) -> Result<(), String> {
    let json = serde_json::to_string(msg).map_err(|e| e.to_string())?;
    send(ws, Message::text(json)).await
}

/// Atiende una conexión hasta que se corta. Devuelve el motivo.
async fn session(
    mut ws: Socket,
    hub: &str,
    (token, pin): (&str, [u8; 32]),
    (home, user_home): (&Path, &Path),
    uploads: &Arc<Semaphore>,
    snap: &mut watch::Receiver<Snapshot>,
) -> String {
    let hello = AgentMsg::Hello {
        hash: snap.borrow().hash.clone(),
    };
    if let Err(e) = say_to(&mut ws, &hello).await {
        return e;
    }
    let mut tick = tokio::time::interval(EVERY);
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    // shortcut: con la tapa cerrada el reloj puede no avanzar, al despertar tarda hasta 35 s en notarlo.
    let mut last_heard = Instant::now();
    loop {
        let incoming = tokio::select! {
            msg = ws.next() => Some(msg),
            _ = tick.tick() => None,
            // Un índice nuevo se anuncia en el acto, sin esperar al siguiente latido.
            Ok(()) = snap.changed() => None,
        };
        let result = match incoming {
            None => {
                if last_heard.elapsed() > DEAD_AFTER {
                    return tr!(
                        "the hub has been silent for 35 s",
                        "el hub lleva 35 s sin contestar"
                    );
                }
                let hash = snap.borrow_and_update().hash.clone();
                match say_to(&mut ws, &AgentMsg::Beat { hash }).await {
                    // El ping obliga al hub a contestar: así notamos una conexión muerta.
                    Ok(()) => send(&mut ws, Message::Ping(Default::default())).await,
                    e => e,
                }
            }
            Some(None) => return tr!("the hub closed the connection", "el hub cerró la conexión"),
            Some(Some(Err(e))) => return e.to_string(),
            Some(Some(Ok(msg))) => {
                last_heard = Instant::now();
                match msg {
                    Message::Text(text) => match serde_json::from_str::<HubMsg>(&text) {
                        Ok(HubMsg::NeedIndex) => {
                            let s = snap.borrow().clone();
                            let index = AgentMsg::Index {
                                hash: s.hash,
                                shares: (*s.shares).clone(),
                            };
                            say_to(&mut ws, &index).await
                        }
                        Ok(HubMsg::Fetch(fetch)) => {
                            // Sin plaza libre se contesta 503 en vez de abrir otro archivo.
                            let permit = uploads.clone().try_acquire_owned().ok();
                            // En su propia tarea: una descarga larga no puede parar los latidos.
                            tokio::spawn(upload::run(
                                host_port(hub).to_owned(),
                                token.to_owned(),
                                pin,
                                home.to_owned(),
                                user_home.to_owned(),
                                fetch,
                                permit,
                            ));
                            Ok(())
                        }
                        Err(e) => {
                            eprintln!(
                                "{}",
                                tr!(
                                    "unknown message from the hub: {e}",
                                    "mensaje del hub que no entiendo: {e}"
                                )
                            );
                            Ok(())
                        }
                    },
                    Message::Close(Some(f)) if !f.reason.is_empty() => return f.reason.to_string(),
                    Message::Close(_) => {
                        return tr!("the hub closed the connection", "el hub cerró la conexión");
                    }
                    _ => Ok(()),
                }
            }
        };
        if let Err(e) = result {
            return e;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nombre_y_direccion() {
        for addr in [
            "10.42.0.1:7070",
            "http://10.42.0.1:7070/",
            "https://10.42.0.1:7070",
            "ws://10.42.0.1:7070",
        ] {
            assert_eq!(ws_url(addr), "wss://10.42.0.1:7070/api/agent");
        }
    }

    #[test]
    fn sin_emparejar_dice_que_hacer() {
        let t = tempfile::tempdir().unwrap();
        let e = read_key(t.path()).err().unwrap();
        assert_eq!(e.kind(), ErrorKind::NotFound);
        assert!(e.to_string().contains("rede join"), "{e}");
    }
}

#[cfg(test)]
mod pin_tests {
    use super::pin_matches;

    #[test]
    fn la_huella_se_acepta_entera_o_por_su_final_largo() {
        let seen = format!("{}{}", "a".repeat(48), "0123456789abcdef");
        assert!(pin_matches(&seen.to_uppercase(), &seen, true));
        assert!(!pin_matches("0123456789abcdef", &seen, true));
        assert!(pin_matches(" 0123456789ABCDEF ", &seen, false));
        assert!(
            !pin_matches("123456789abcdef", &seen, false),
            "15 no bastan"
        );
        assert!(!pin_matches("0123456789abcdee", &seen, false));
        assert!(!pin_matches("", &seen, false));
    }
}
