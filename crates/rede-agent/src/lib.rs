//! Agente: mantiene un WebSocket abierto con el hub, le dice que sigue aquí
//! y le manda la lista de archivos cuando el hub no la tiene.

mod scan;
mod upload;

use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use http_body_util::{BodyExt, Full, Limited};
use hyper_util::rt::TokioIo;
use rede_core::config::{self, Config, validate_name, write_atomic};
use rede_core::protocol::{AgentMsg, HubMsg, Shares};
use serde::{Deserialize, Serialize};
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpStream;
use tokio::sync::{Semaphore, watch};
use tokio::time::{Instant, MissedTickBehavior, timeout};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::{Error as WsError, Message};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async_with_config};

const EVERY: Duration = Duration::from_secs(10);
const DEAD_AFTER: Duration = Duration::from_secs(35);
/// Subidas a la vez. El hub ya limita el total; esto protege a este equipo.
const MAX_UPLOADS: usize = 4;

/// Lo que este equipo recibió al emparejarse. Vive en `agent.json` (permisos 0600).
#[derive(Serialize, Deserialize)]
struct Key {
    /// A este hub, y solo a este, se le manda el pase.
    hub: String,
    token: String,
}

fn read_key(home: &Path) -> io::Result<Key> {
    let missing = || {
        io::Error::new(
            ErrorKind::NotFound,
            "este equipo no está emparejado: en el hub `rede invite` y aquí `rede join <dirección-del-hub>`",
        )
    };
    let bytes = std::fs::read(home.join("agent.json")).map_err(|e| match e.kind() {
        ErrorKind::NotFound => missing(),
        _ => e,
    })?;
    serde_json::from_slice(&bytes)
        .map_err(|e| io::Error::new(ErrorKind::InvalidData, format!("agent.json: {e}")))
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

fn short_hostname(full: &str) -> &str {
    // macOS devuelve `equipo.local`.
    full.split('.').next().unwrap_or(full)
}

fn default_name() -> io::Result<String> {
    let mut buf = [0u8; 256];
    if unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len() - 1) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let len = buf.iter().position(|&b| b == 0).unwrap_or(0);
    Ok(short_hostname(&String::from_utf8_lossy(&buf[..len])).to_owned())
}

fn host_port(addr: &str) -> &str {
    let addr = addr.trim_end_matches('/');
    addr.strip_prefix("http://")
        .or_else(|| addr.strip_prefix("ws://"))
        .unwrap_or(addr)
}

fn ws_url(addr: &str) -> String {
    let addr = host_port(addr);
    let scheme = if addr.contains("://") { "" } else { "ws://" };
    format!("{scheme}{addr}/api/agent")
}

/// Empareja este equipo con un hub: cambia el código de `rede invite` por un pase y lo guarda.
/// Devuelve el nombre con el que ha quedado registrado.
pub async fn join(home: &Path, hub: &str, name: Option<String>, code: &str) -> io::Result<String> {
    let name = match name {
        Some(n) => n,
        None => default_name()?,
    };
    validate_name(&name)?;
    let host = host_port(hub).to_owned();
    let token = request_token(&host, &name, code).await?;
    // El bloqueo va después de la petición: si hub y agente comparten carpeta, el hub necesita el suyo.
    let _lock = config::lock(home)?;
    let key = serde_json::to_vec(&Key { hub: host, token })?;
    write_atomic(&home.join("agent.json"), &key)?;
    Ok(name)
}

async fn request_token(host: &str, name: &str, code: &str) -> io::Result<String> {
    let other = |e: &dyn std::fmt::Display| io::Error::other(e.to_string());
    let body = serde_json::to_vec(&serde_json::json!({ "name": name, "code": code }))?;
    let tcp = timeout(Duration::from_secs(10), TcpStream::connect(host))
        .await
        .map_err(|_| io::Error::new(ErrorKind::TimedOut, format!("el hub no responde en {host}")))?
        .map_err(|e| io::Error::new(e.kind(), format!("no puedo conectar con {host}: {e}")))?;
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
        .map_err(|_| io::Error::new(ErrorKind::TimedOut, "el hub no contesta"))?
        .map_err(|e| other(&e))?;
    let status = response.status().as_u16();
    let bytes = Limited::new(response.into_body(), 4096)
        .collect()
        .await
        .map_err(|e| other(&e))?
        .to_bytes();
    let fail = |msg: &str| Err(io::Error::new(ErrorKind::PermissionDenied, msg.to_owned()));
    match status {
        200 => {
            let json: serde_json::Value = serde_json::from_slice(&bytes)?;
            json["token"]
                .as_str()
                .map(str::to_owned)
                .ok_or_else(|| io::Error::new(ErrorKind::InvalidData, "respuesta del hub sin pase"))
        }
        400 => fail("el hub no acepta ese nombre; elige otro con --name"),
        403 => fail("código incorrecto o caducado: pide uno nuevo con `rede invite` en el hub"),
        409 => fail(
            "ya hay un equipo emparejado con ese nombre: elige otro con --name, o `rede forget` en el hub",
        ),
        s => fail(&format!("el hub contestó {s}")),
    }
}

fn snapshot(home: &Path, user_home: &Path) -> io::Result<Snapshot> {
    Ok(Snapshot::new(scan::scan(
        &Config::load(home, user_home)?.shares,
    )))
}

/// Relee la config y las carpetas cada 10 s, en su propia tarea: un disco lento no para el socket.
// shortcut: reescanea el árbol entero cada vez, la fase 7 (notify) lo cambia por eventos.
async fn scanner(home: PathBuf, user_home: PathBuf, tx: watch::Sender<Snapshot>) {
    loop {
        tokio::time::sleep(EVERY).await;
        let (h, u) = (home.clone(), user_home.clone());
        match tokio::task::spawn_blocking(move || snapshot(&h, &u)).await {
            Ok(Ok(new)) => {
                tx.send_if_modified(|old| {
                    let changed = old.hash != new.hash;
                    if changed {
                        *old = new;
                    }
                    changed
                });
            }
            Ok(Err(e)) => eprintln!("no puedo leer la config: {e}"),
            Err(e) => eprintln!("falló el escaneo: {e}"),
        }
    }
}

pub async fn run() -> io::Result<()> {
    run_in(config::rede_home()?, config::user_home()?).await
}

/// Como `run`, con las carpetas dadas (así se puede probar sin tocar el entorno).
pub async fn run_in(home: PathBuf, user_home: PathBuf) -> io::Result<()> {
    let key = read_key(&home)?;
    println!("agente en marcha, hub en {} (Ctrl-C para parar)", key.hub);

    let work = async {
        let (h, u) = (home.clone(), user_home.clone());
        let first = tokio::task::spawn_blocking(move || snapshot(&h, &u))
            .await
            .map_err(io::Error::other)??;
        let (tx, rx) = watch::channel(first);
        tokio::spawn(scanner(home.clone(), user_home.clone(), tx));
        connect_loop(key.hub, key.token, home, user_home, rx).await;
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
    home: PathBuf,
    user_home: PathBuf,
    mut snap: watch::Receiver<Snapshot>,
) {
    let mut wait = 1;
    let mut last_status = String::new();
    let mut say = |status: String| {
        if status != last_status {
            println!("{status}");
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
                say(format!("dirección del hub no válida ({url}): {e}"));
                tokio::time::sleep(Duration::from_secs(10)).await;
                continue;
            }
        };
        if let Ok(value) = HeaderValue::from_str(&format!("Bearer {token}")) {
            request.headers_mut().insert("authorization", value);
        }
        match timeout(
            Duration::from_secs(5),
            connect_async_with_config(request, Some(limits), false),
        )
        .await
        {
            Ok(Ok((ws, _))) => {
                say(format!("conectado a {url}"));
                let started = Instant::now();
                let reason =
                    session(ws, &hub, &token, (&home, &user_home), &uploads, &mut snap).await;
                say(format!("conexión cerrada: {reason}"));
                // Solo una conexión que aguantó cuenta como buena. Si no, dos agentes con el
                // mismo nombre se echarían el uno al otro cada segundo.
                if started.elapsed() > EVERY {
                    wait = 1;
                }
            }
            Ok(Err(WsError::Http(res))) if res.status() == 401 => {
                say("el hub no reconoce este equipo (¿lo olvidaste con `rede forget`?): vuelve a emparejarlo con `rede join`".into());
            }
            Ok(Err(e)) => say(format!(
                "el hub no responde en {url} ({e}). Sigo intentándolo"
            )),
            Err(_) => say(format!("el hub no responde en {url}. Sigo intentándolo")),
        }
        // Espera creciente (1, 2, 4, 8, 10 s).
        tokio::time::sleep(Duration::from_secs(wait)).await;
        wait = (wait * 2).min(10);
    }
}

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

async fn send(ws: &mut Socket, msg: Message) -> Result<(), String> {
    match timeout(DEAD_AFTER, ws.send(msg)).await {
        Ok(r) => r.map_err(|e| e.to_string()),
        Err(_) => Err("el envío se quedó atascado".into()),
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
    token: &str,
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
                    return "el hub lleva 35 s sin contestar".into();
                }
                let hash = snap.borrow_and_update().hash.clone();
                match say_to(&mut ws, &AgentMsg::Beat { hash }).await {
                    // El ping obliga al hub a contestar: así notamos una conexión muerta.
                    Ok(()) => send(&mut ws, Message::Ping(Default::default())).await,
                    e => e,
                }
            }
            Some(None) => return "el hub cerró la conexión".into(),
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
                                home.to_owned(),
                                user_home.to_owned(),
                                fetch,
                                permit,
                            ));
                            Ok(())
                        }
                        Err(e) => {
                            eprintln!("mensaje del hub que no entiendo: {e}");
                            Ok(())
                        }
                    },
                    Message::Close(Some(f)) if !f.reason.is_empty() => return f.reason.to_string(),
                    Message::Close(_) => return "el hub cerró la conexión".into(),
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
        assert_eq!(short_hostname("hackintosh.local"), "hackintosh");
        assert_eq!(short_hostname("portatil"), "portatil");
        for addr in [
            "10.42.0.1:7070",
            "http://10.42.0.1:7070/",
            "ws://10.42.0.1:7070",
        ] {
            assert_eq!(ws_url(addr), "ws://10.42.0.1:7070/api/agent");
        }
        assert_eq!(ws_url("https://pi"), "https://pi/api/agent");
    }

    #[test]
    fn sin_emparejar_dice_que_hacer() {
        let t = tempfile::tempdir().unwrap();
        let e = read_key(t.path()).err().unwrap();
        assert_eq!(e.kind(), ErrorKind::NotFound);
        assert!(e.to_string().contains("rede join"), "{e}");
    }
}
