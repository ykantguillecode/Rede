//! Agente: mantiene un WebSocket abierto con el hub, le dice que sigue aquí
//! y le manda la lista de archivos cuando el hub no la tiene.

mod scan;
mod upload;

use futures_util::{SinkExt, StreamExt};
use rede_core::config::{self, Config, validate_name};
use rede_core::protocol::{AgentMsg, HubMsg, Shares};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpStream;
use tokio::sync::watch;
use tokio::time::{Instant, MissedTickBehavior, timeout};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async_with_config};

const EVERY: Duration = Duration::from_secs(10);
const DEAD_AFTER: Duration = Duration::from_secs(35);

/// Lo último que se sabe de este equipo: a qué hub llamar y qué comparte.
#[derive(Clone)]
pub struct Snapshot {
    pub hub: String,
    pub hash: String,
    pub shares: Arc<Shares>,
}

impl Snapshot {
    pub fn new(hub: String, shares: Shares) -> Self {
        Snapshot {
            hub,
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

fn snapshot(home: &Path, user_home: &Path, hub: Option<&str>) -> io::Result<Snapshot> {
    let cfg = Config::load(home, user_home)?;
    let hub = hub.map(str::to_owned).or(cfg.hub);
    Ok(Snapshot::new(
        hub.unwrap_or_else(|| "127.0.0.1:7070".into()),
        scan::scan(&cfg.shares),
    ))
}

/// Relee la config y las carpetas cada 10 s, en su propia tarea: un disco lento no para el socket.
// shortcut: reescanea el árbol entero cada vez, la fase 7 (notify) lo cambia por eventos.
async fn scanner(
    home: PathBuf,
    user_home: PathBuf,
    hub: Option<String>,
    tx: watch::Sender<Snapshot>,
) {
    loop {
        tokio::time::sleep(EVERY).await;
        let (h, u, o) = (home.clone(), user_home.clone(), hub.clone());
        match tokio::task::spawn_blocking(move || snapshot(&h, &u, o.as_deref())).await {
            Ok(Ok(new)) => {
                tx.send_if_modified(|old| {
                    let changed = old.hash != new.hash || old.hub != new.hub;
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

pub async fn run(hub: Option<String>, name: Option<String>) -> io::Result<()> {
    let home = config::rede_home()?;
    let user_home = config::user_home()?;
    let name = match name.or(Config::load(&home, &user_home)?.name) {
        Some(n) => n,
        None => default_name()?,
    };
    validate_name(&name)?;
    println!("agente {name} en marcha (Ctrl-C para parar)");

    let work = async {
        let (h, u, o) = (home.clone(), user_home.clone(), hub.clone());
        let first = tokio::task::spawn_blocking(move || snapshot(&h, &u, o.as_deref()))
            .await
            .map_err(io::Error::other)??;
        let (tx, rx) = watch::channel(first);
        tokio::spawn(scanner(home.clone(), user_home.clone(), hub, tx));
        connect_loop(name, home, user_home, rx).await;
        Ok(())
    };
    tokio::select! {
        r = tokio::signal::ctrl_c() => r,
        r = work => r,
    }
}

/// Conecta con el hub y, cada vez que se corta, vuelve a intentarlo. No termina nunca.
pub async fn connect_loop(
    name: String,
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
    loop {
        let addr = snap.borrow().hub.clone();
        let url = ws_url(&addr);
        // El hub solo nos manda órdenes cortas: no hay por qué aceptar mensajes grandes.
        let limits = WebSocketConfig::default()
            .max_message_size(Some(1 << 20))
            .max_frame_size(Some(1 << 20));
        let attempt = connect_async_with_config(url.as_str(), Some(limits), false);
        match timeout(Duration::from_secs(5), attempt).await {
            Ok(Ok((ws, _))) => {
                say(format!("conectado a {url}"));
                let started = Instant::now();
                let reason = session(ws, &name, &addr, (&home, &user_home), &mut snap).await;
                say(format!("conexión cerrada: {reason}"));
                // Solo una conexión que aguantó cuenta como buena. Si no, dos agentes con el
                // mismo nombre se echarían el uno al otro cada segundo.
                if started.elapsed() > EVERY {
                    wait = 1;
                }
            }
            Ok(Err(e)) => say(format!(
                "el hub no responde en {url} ({e}). Sigo intentándolo"
            )),
            Err(_) => say(format!("el hub no responde en {url}. Sigo intentándolo")),
        }
        // Espera creciente (1, 2, 4, 8, 10 s), salvo que cambie la dirección del hub.
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(wait)) => wait = (wait * 2).min(10),
            Ok(_) = snap.wait_for(|s| s.hub != addr) => wait = 1,
        }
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
    name: &str,
    addr: &str,
    (home, user_home): (&Path, &Path),
    snap: &mut watch::Receiver<Snapshot>,
) -> String {
    let hello = AgentMsg::Hello {
        name: name.to_owned(),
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
                let (hub, hash) = {
                    let s = snap.borrow_and_update();
                    (s.hub.clone(), s.hash.clone())
                };
                if hub != addr {
                    return "ha cambiado la dirección del hub".into();
                }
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
                            // En su propia tarea: una descarga larga no puede parar los latidos.
                            tokio::spawn(upload::run(
                                host_port(addr).to_owned(),
                                home.to_owned(),
                                user_home.to_owned(),
                                fetch,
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
}
