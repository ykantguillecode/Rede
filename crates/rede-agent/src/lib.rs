//! Agente: mantiene un WebSocket abierto con el hub, le dice que sigue aquí
//! y le manda la lista de archivos cuando el hub no la tiene.

pub mod batch;
mod direct;
mod inbox;
mod pair;
mod scan;
pub mod tls;
mod upload;
pub mod web;

pub use pair::{pair, pair_found};
pub use scan::list_folder;

use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use http_body_util::{BodyExt, Full, Limited};
use hyper_util::rt::TokioIo;
use rede_core::auth::hex;
use rede_core::config::{self, Config, validate_name, write_atomic};
use rede_core::device::{self, Key};
use rede_core::discover::{self, Found, Kind};
use rede_core::protocol::{self, AgentMsg, DEAD_AFTER, HubMsg, Shares};
use rede_core::tr;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpStream;
use tokio::sync::{Notify, Semaphore, mpsc, watch};
use tokio::task::JoinSet;
use tokio::time::{Instant, MissedTickBehavior, timeout};
use tokio_rustls::client::TlsStream;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::{Error as WsError, Message};
use tokio_tungstenite::{WebSocketStream, client_async_with_config};

const EVERY: Duration = Duration::from_secs(10);
/// Silencio que se espera tras un aviso de cambio antes de reescanear.
const SETTLE: Duration = Duration::from_millis(400);
/// Subidas a la vez. El hub ya limita el total; esto protege a este equipo.
const MAX_UPLOADS: usize = 4;
/// Bajadas directas ofrecidas a la vez (un puerto abierto cada una).
const MAX_OFFERS: usize = 8;

/// Lo último que se sabe de este equipo: qué comparte.
#[derive(Clone)]
struct Snapshot {
    hash: String,
    shares: Arc<Shares>,
    /// ¿Se admiten archivos ahora mismo?
    inbox: bool,
}

impl Snapshot {
    fn new(shares: Shares, inbox: bool) -> Self {
        Snapshot {
            hash: scan::index_hash(&shares),
            shares: Arc::new(shares),
            inbox,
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

/// El nombre con el que presentarse (por defecto, el del equipo) y el `host:puerto` del hub.
fn target(hub: &str, name: Option<String>) -> io::Result<(String, String)> {
    let name = match name {
        Some(n) => n,
        None => config::hostname()?,
    };
    validate_name(&name)?;
    Ok((name, host_port(hub).to_owned()))
}

fn ws_url(addr: &str) -> String {
    format!("wss://{}{}", host_port(addr), protocol::AGENT_PATH)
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
    let (name, host) = target(hub, name)?;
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
    save_key(home, host, token, &seen)?;
    Ok(name)
}

fn save_key(home: &Path, hub: String, token: String, pin: &[u8; 32]) -> io::Result<()> {
    // El bloqueo va después de la petición: si hub y agente comparten carpeta, el hub necesita el suyo.
    Key {
        hub,
        token,
        hub_pin: hex(pin),
    }
    .save(home)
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
    let request = hyper::Request::post(protocol::JOIN_PATH)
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
    let cfg = Config::load(home, user_home)?;
    Ok(Snapshot::new(scan::scan(&cfg.shares), cfg.inbox.is_some()))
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
                // Con tope: alguien escribiendo sin parar no puede dejar el índice viejo para siempre.
                let limit = Instant::now() + EVERY;
                while Instant::now() < limit && timeout(SETTLE, wake.notified()).await.is_ok() {}
            }
        }
        pause = EVERY;
        rede_core::i18n::reload(&home);
        let (h, u) = (home.clone(), user_home.clone());
        match tokio::task::spawn_blocking(move || {
            let cfg = Config::load(&h, &u)?;
            Ok::<_, io::Error>((
                Snapshot::new(scan::scan(&cfg.shares), cfg.inbox.is_some()),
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
                    let changed = old.hash != new.hash || old.inbox != new.inbox;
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
    let key = Key::load(&home)?;
    let pin = key.pin()?;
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
        if let Some(dir) = Config::load(&home, &user_home)?.inbox {
            inbox::sweep(&dir);
        }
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
    let status_file = device::status_file(&home);
    let mut say = |status: String| {
        if status != last_status {
            println!("{status}");
            let _ = write_atomic(&status_file, status.as_bytes());
            last_status = status;
        }
    };
    // Uno para todas las conexiones: una reconexión no reinicia la cuenta de subidas.
    let uploads = Arc::new(Semaphore::new(MAX_UPLOADS));
    let receiving = Arc::new(Semaphore::new(inbox::MAX_RECEIVING));
    let offers = Arc::new(Semaphore::new(MAX_OFFERS));
    // La dirección guardada no se toca: si el hub cambia de IP se le busca, pero quien emparejó por
    // Tailscale no debe quedarse con la de casa.
    let saved = hub;
    let mut hub = saved.clone();
    let mut failures = 0u32;
    loop {
        let url = ws_url(&hub);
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
                failures = 0;
                say(tr!("connected to {url}", "conectado a {url}"));
                let started = Instant::now();
                let reason = session(
                    ws,
                    &hub,
                    (&token, pin),
                    (&home, &user_home),
                    (&uploads, &receiving, &offers),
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
        // Tres fallos seguidos: se prueba otra dirección (la de la red, o de vuelta la guardada).
        failures += 1;
        if failures >= 3 {
            failures = 0;
            hub = match find(pin).await {
                Some(found) if hub == saved => found,
                _ => saved.clone(),
            };
        }
        // Espera creciente (1, 2, 4, 8, 10 s).
        tokio::time::sleep(Duration::from_secs(wait)).await;
        wait = (wait * 2).min(10);
    }
}

async fn find(pin: [u8; 32]) -> Option<String> {
    let found = tokio::task::spawn_blocking(|| discover::browse(Kind::Hub, Duration::from_secs(3)))
        .await
        .ok()?
        .ok()?;
    relocate(&found, pin).await
}

/// De los hubs anunciados, el que tenga la clave fijada al emparejar. Ningún otro vale.
pub async fn relocate(hubs: &[Found], pin: [u8; 32]) -> Option<String> {
    for hub in hubs {
        let addr = hub.addr.to_string();
        let tried = timeout(Duration::from_secs(5), tls::connect(&addr, Some(pin))).await;
        if matches!(tried, Ok(Ok(_))) {
            return Some(addr);
        }
    }
    None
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
    (uploads, receiving, offers): (&Arc<Semaphore>, &Arc<Semaphore>, &Arc<Semaphore>),
    snap: &mut watch::Receiver<Snapshot>,
) -> String {
    let hello = {
        let now = snap.borrow();
        AgentMsg::Hello {
            hash: now.hash.clone(),
            inbox: now.inbox,
            // En Windows el cortafuegos sacaría un aviso al abrir un puerto.
            direct: !cfg!(windows),
        }
    };
    // Las bajadas directas se ofrecen en la IP con la que se habla con el hub.
    let local_ip = ws.get_ref().get_ref().0.local_addr().ok().map(|a| a.ip());
    let (replies, mut answers) = mpsc::channel::<AgentMsg>(8);
    if let Err(e) = say_to(&mut ws, &hello).await {
        return e;
    }
    let mut tick = tokio::time::interval(EVERY);
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    // shortcut: con la tapa cerrada el reloj puede no avanzar, al despertar tarda hasta 35 s en notarlo.
    let mut last_heard = Instant::now();
    // Las subidas son de esta conexión: si se corta, se abortan y sueltan su plaza en el acto.
    let mut sending = JoinSet::new();
    // Igual con lo que se está recibiendo; al terminar cada uno se le cuenta al hub.
    let mut arriving: JoinSet<AgentMsg> = JoinSet::new();
    loop {
        while sending.try_join_next().is_some() {}
        let incoming = tokio::select! {
            msg = ws.next() => Some(msg),
            _ = tick.tick() => None,
            // Un índice nuevo se anuncia en el acto, sin esperar al siguiente latido.
            Ok(()) = snap.changed() => None,
            Some(answer) = answers.recv() => {
                if let Err(e) = say_to(&mut ws, &answer).await {
                    return e;
                }
                continue;
            }
            Some(done) = arriving.join_next() => {
                if let Ok(done) = done
                    && let Err(e) = say_to(&mut ws, &done).await
                {
                    return e;
                }
                continue;
            }
        };
        let result = match incoming {
            None => {
                if last_heard.elapsed() > DEAD_AFTER {
                    return tr!(
                        "the hub has been silent for 35 s",
                        "el hub lleva 35 s sin contestar"
                    );
                }
                let beat = {
                    let now = snap.borrow_and_update();
                    AgentMsg::Beat {
                        hash: now.hash.clone(),
                        inbox: now.inbox,
                    }
                };
                match say_to(&mut ws, &beat).await {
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
                            sending.spawn(upload::run(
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
                        Ok(HubMsg::Direct(fetch)) => {
                            sending.spawn(direct::run(
                                local_ip,
                                home.to_owned(),
                                user_home.to_owned(),
                                fetch,
                                offers.clone().try_acquire_owned().ok(),
                                uploads.clone(),
                                replies.clone(),
                            ));
                            Ok(())
                        }
                        Ok(HubMsg::Push(push)) => {
                            let link = inbox::Link {
                                host: host_port(hub).to_owned(),
                                token: token.to_owned(),
                                pin,
                            };
                            arriving.spawn(inbox::receive(
                                link,
                                home.to_owned(),
                                user_home.to_owned(),
                                push,
                                receiving.clone().try_acquire_owned().ok(),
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
        let e = Key::load(t.path()).err().unwrap();
        assert_eq!(e.kind(), ErrorKind::NotFound);
        assert!(e.to_string().contains("rede join"), "{e}");
    }
}
