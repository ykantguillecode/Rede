//! Hub: acepta el WebSocket de cada agente, recuerda qué comparte y sabe quién está conectado.
//! Nadie entra sin pase: los agentes con el suyo, la web con contraseña y cookie.

mod ask;
pub mod auth;
mod briefcase;
mod copy;
#[doc(hidden)]
pub mod direct;
mod download;
mod folder;
mod notes;
mod pair;
mod queue;
mod send;
pub mod tls;
mod wake;

use auth::{AuthFile, now};
use auth::{devices_dir, index_file};
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::{
    ConnectInfo, DefaultBodyLimit, FromRequestParts, Path as UrlPath, Request, State,
};
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{delete, get, post};
use axum::{Form, Json, Router};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::{TokioIo, TokioTimer};
use rede_core::auth::{from_hex32, hex, random_hex32, same, sha256};
use rede_core::config::{self, validate_name, validate_share_name, write_atomic};
use rede_core::discover::{self, Kind};
use rede_core::path::rel_ok;
use rede_core::protocol::{
    self, AgentInfo, AgentMsg, AgentStats, DEAD_AFTER, DeviceStatus, DeviceView, HubMsg, HubStatus,
    MAX_MESSAGE, Presence, Shares, Status,
};
use rede_core::service::HubArgs;
use rede_core::tr;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::future::Future;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::{Mutex, Semaphore, mpsc, watch};
use tokio::time::{Instant, timeout};
use tower_service::Service;

const SESSION_LIFE: u64 = 7 * 24 * 3600;
const COOKIE: &str = "rede_session";
/// Conexiones abiertas a la vez (los WebSockets de los agentes no cuentan: se sueltan al conectar).
const MAX_CONNS: usize = 64;
/// Lo que se espera a que un cliente termine de mandar las cabeceras (Slowloris).
const HEADER_WAIT: Duration = if cfg!(test) {
    Duration::from_secs(1)
} else {
    Duration::from_secs(10)
};
/// Direcciones que el throttle recuerda a la vez; si se llena, las desconocidas se rechazan.
const MAX_THROTTLED: usize = 1024;
/// Conexiones abiertas a la vez desde una misma dirección: una sola no puede llenar las 64.
const MAX_CONNS_PER_IP: usize = 16;
/// Tiempo máximo de `/login` y `/api/join` completos, cuerpo incluido (cuerpo lento = Slowloris).
const FORM_WAIT: Duration = Duration::from_secs(15);
/// Un agente late cada 10 s: sin nada durante este tiempo, se ha perdido algún latido.
const SILENT_AFTER: Duration = Duration::from_secs(25);
/// Cambios de estado que se recuerdan por equipo, y durante cuánto.
const MAX_HISTORY: usize = 100;
const HISTORY_LIFE: u64 = 24 * 3600;
/// Lo más largo que se guarda de un texto que manda un agente.
const MAX_TEXT: usize = 32;

#[derive(Serialize, Deserialize, Clone)]
struct Device {
    hash: String,
    last_seen: u64,
    shares: Arc<Shares>,
    /// De su última conexión.
    #[serde(default)]
    on_hub: bool,
}

struct Conn {
    id: u64,
    /// Por aquí se le mandan órdenes al agente. Soltarlo cierra su conexión.
    orders: mpsc::Sender<HubMsg>,
    /// ¿Admite archivos de otros equipos?
    inbox: bool,
    /// Versión del protocolo que habla.
    proto: u16,
    /// Sabe atender bajadas directas, en esta dirección.
    direct: Option<IpAddr>,
    /// Llega desde este mismo equipo.
    on_hub: bool,
    /// Lo último que se ha oído de él.
    heard: Instant,
    latency_ms: Option<u32>,
    info: Option<AgentInfo>,
    stats: Option<AgentStats>,
}

#[derive(Default)]
struct Throttle {
    failures: u32,
    last_failure: u64,
    locked_until: u64,
}

/// Fallos por dirección: quien se equivoca se bloquea él, no el dueño desde otro equipo.
#[derive(Default)]
struct Throttles(HashMap<IpAddr, Throttle>);

impl Throttles {
    /// Los equipos de una misma red IPv6 (/64) cuentan como uno: cambiar de dirección dentro de ella es gratis.
    fn key(ip: IpAddr) -> IpAddr {
        match ip.to_canonical() {
            IpAddr::V6(v6) => {
                let [a, b, c, d, ..] = v6.segments();
                IpAddr::V6(Ipv6Addr::new(a, b, c, d, 0, 0, 0, 0))
            }
            v4 => v4,
        }
    }

    fn locked(&mut self, ip: IpAddr, t: u64) -> bool {
        let ip = Self::key(ip);
        if self.0.len() >= MAX_THROTTLED {
            self.0
                .retain(|_, th| th.last_failure.max(th.locked_until) + 900 >= t);
        }
        match self.0.get(&ip) {
            Some(th) => th.locked_until > t,
            // Tabla llena de direcciones recientes: más vale rechazar que crecer sin límite.
            None => self.0.len() >= MAX_THROTTLED,
        }
    }

    fn fail(&mut self, ip: IpAddr, t: u64) {
        let th = self.0.entry(Self::key(ip)).or_default();
        // Fallos de hace más de 15 minutos no cuentan: no se acumulan durante días.
        if th.last_failure.max(th.locked_until) + 900 < t {
            th.failures = 0;
        }
        th.last_failure = t;
        th.failures += 1;
        if th.failures >= 5 {
            // 30 s, 60 s, 2 min... hasta 15 minutos.
            th.locked_until = t + (30u64 << (th.failures - 5).min(5)).min(900);
        }
    }

    fn forget(&mut self, ip: IpAddr) {
        self.0.remove(&Self::key(ip));
    }
}

struct Hub {
    devices: BTreeMap<String, Device>,
    /// Quién está conectado ahora mismo. Solo en memoria.
    conns: HashMap<String, Conn>,
    next_id: u64,
    started: Instant,
    /// Cuándo se ha conectado o desconectado cada equipo. Solo en memoria.
    history: HashMap<String, VecDeque<(u64, bool)>>,
    home: PathBuf,
    dir: PathBuf,
    /// Descargas pedidas a un agente que todavía no ha empezado a subirlas, por `req_id`.
    pending: HashMap<String, download::Pending>,
    /// Bajadas directas esperando a que el agente diga en qué puerto.
    direct: HashMap<String, direct::Pending>,
    slots: Arc<Semaphore>,
    zip_slots: Arc<Semaphore>,
    thumb_gate: Arc<Semaphore>,
    thumb_slots: Arc<Semaphore>,
    board: notes::Board,
    wake: wake::Wake,
    /// Envíos en curso hacia un equipo, por `req_id`.
    sending: HashMap<String, send::Sending>,
    send_slots: Arc<Semaphore>,
    /// Preguntas a un agente esperando respuesta, por `req_id`.
    asking: HashMap<String, ask::Asking>,
    ask_slots: Arc<Semaphore>,
    /// Maletines: peticiones de un equipo a otro que están pasando, por `req_id`.
    tunnels: HashMap<String, briefcase::Tunnel>,
    tunnel_slots: Arc<Semaphore>,
    /// Envíos que esperan a que su destino se encienda (en disco, `queue.json`).
    queue: queue::Queue,
    queue_gate: Arc<Mutex<()>>,
    /// Lo último leído de `hub-auth.json`.
    auth: AuthFile,
    /// Huella del pase de cada equipo emparejado.
    tokens: Vec<(String, [u8; 32])>,
    /// Sesiones de la web: huella de la cookie -> cuándo caduca. Se pierden al reiniciar.
    sessions: HashMap<[u8; 32], u64>,
    /// Que dos recargas de `hub-auth.json` no se solapen y una lectura vieja no pise a una nueva.
    refresh_gate: Arc<Mutex<()>>,
    /// Los índices se guardan de uno en uno, fuera del cerrojo principal: en una SD tarda.
    save_gate: Arc<Mutex<()>>,
    /// Emparejamientos a la vez: sus WebSockets no cuentan en `MAX_CONNS`.
    pairs: Arc<Semaphore>,
    /// Fuera del cerrojo principal: mientras se comprueba una contraseña, los logins van de uno en uno.
    throttle: Arc<Mutex<Throttles>>,
    /// Intentos fallidos de `/api/join`, por dirección.
    joins: Throttles,
}

type Shared = Arc<Mutex<Hub>>;

fn tokens_of(auth: &AuthFile) -> Vec<(String, [u8; 32])> {
    auth.devices
        .iter()
        .filter_map(|(n, d)| Some((n.clone(), from_hex32(&d.token_sha256)?)))
        .collect()
}

fn load(home: PathBuf) -> io::Result<Shared> {
    let dir = devices_dir(&home);
    config::create_home(&dir)?;
    let auth = auth::read(&home)?;
    let mut devices = BTreeMap::new();
    for entry in std::fs::read_dir(&dir)? {
        let path = entry?.path();
        let name = path.file_stem().and_then(|n| n.to_str()).unwrap_or("");
        // Los índices de equipos que ya no están emparejados se quedan en disco, pero no se ven.
        if path.extension().is_none_or(|e| e != "json") || !auth.devices.contains_key(name) {
            continue;
        }
        let read = std::fs::read(&path).map_err(|e| e.to_string());
        match read.and_then(|b| serde_json::from_slice::<Device>(&b).map_err(|e| e.to_string())) {
            Ok(device) => {
                devices.insert(name.to_owned(), device);
            }
            // No es grave: cuando ese agente conecte, se le vuelve a pedir el índice.
            Err(e) => eprintln!(
                "{}",
                tr!(
                    "warning: ignoring {}: {e}",
                    "aviso: ignoro {}: {e}",
                    path.display()
                )
            ),
        }
    }
    let queue = queue::load(&home, &auth);
    Ok(Arc::new(Mutex::new(Hub {
        queue,
        queue_gate: Arc::default(),
        devices,
        conns: HashMap::new(),
        next_id: 0,
        started: Instant::now(),
        history: HashMap::new(),
        wake: wake::Wake::load(&home),
        home,
        dir,
        pending: HashMap::new(),
        direct: HashMap::new(),
        slots: Arc::new(Semaphore::new(download::MAX_DOWNLOADS)),
        zip_slots: Arc::new(Semaphore::new(folder::MAX_ZIPS)),
        thumb_gate: Arc::new(Semaphore::new(4)),
        // Más que turnos: la plaza se suelta un pelo después que el turno.
        thumb_slots: Arc::new(Semaphore::new(8)),
        board: Default::default(),
        sending: HashMap::new(),
        send_slots: Arc::new(Semaphore::new(send::MAX_SENDS)),
        asking: HashMap::new(),
        ask_slots: Arc::new(Semaphore::new(ask::MAX_ASKS)),
        tunnels: HashMap::new(),
        tunnel_slots: Arc::new(Semaphore::new(briefcase::MAX_TUNNELS)),
        tokens: tokens_of(&auth),
        auth,
        sessions: HashMap::new(),
        refresh_gate: Arc::default(),
        save_gate: Arc::default(),
        pairs: Arc::new(Semaphore::new(16)),
        throttle: Arc::default(),
        joins: Throttles::default(),
    })))
}

/// Aplica un cambio de `hub-auth.json`: lo que se ha olvidado, se corta en el acto.
/// `true`: la cola ha cambiado y hay que guardarla.
fn apply(hub: &mut Hub, new: AuthFile) -> bool {
    // Olvidado = ya no está, o está con otro pase (se olvidó y se volvió a emparejar enseguida).
    let forgotten: Vec<String> = hub
        .auth
        .devices
        .iter()
        .filter(|(name, old)| {
            new.devices
                .get(*name)
                .is_none_or(|n| n.token_sha256 != old.token_sha256)
        })
        .map(|(name, _)| name.clone())
        .collect();
    for name in &forgotten {
        hub.conns.remove(name); // soltar `orders` cierra su WebSocket
        hub.pending.retain(|_, p| p.device != *name);
        hub.sending.retain(|_, s| s.device != *name);
        hub.asking.retain(|_, a| a.device != *name);
        hub.tunnels.retain(|_, t| t.device != *name);
        hub.devices.remove(name);
        hub.history.remove(name);
        hub.wake.forget(name);
        let _ = std::fs::remove_file(index_file(&hub.dir, name));
    }
    if hub.auth.password != new.password {
        hub.sessions.clear();
    }
    hub.tokens = tokens_of(&new);
    // Olvidar un equipo o cambiar la contraseña también retira lo que estaba autorizado.
    let pruned = queue::prune(&mut hub.queue, &new);
    // Y lo que ya se estuviera mandando con ello.
    hub.sending
        .retain(|_, s| s.queue.as_ref().is_none_or(|id| hub.queue.contains_key(id)));
    hub.auth = new;
    pruned
}

async fn refresh(state: &Shared) {
    let (home, gate) = {
        let hub = state.lock().await;
        (hub.home.clone(), hub.refresh_gate.clone())
    };
    let _in_turn = gate.lock().await;
    match tokio::task::spawn_blocking(move || auth::read(&home)).await {
        Ok(Ok(new)) => {
            let pruned = {
                let mut hub = state.lock().await;
                hub.auth != new && apply(&mut hub, new)
            };
            if pruned && let Err(e) = queue::persist(state).await {
                eprintln!("queue.json: {e}");
            }
        }
        Ok(Err(e)) => eprintln!(
            "{}",
            tr!(
                "cannot read hub-auth.json: {e}",
                "no puedo leer hub-auth.json: {e}"
            )
        ),
        Err(e) => eprintln!(
            "{}",
            tr!(
                "reading hub-auth.json failed: {e}",
                "falló la lectura de hub-auth.json: {e}"
            )
        ),
    }
}

fn valid(shares: &Shares) -> bool {
    shares.iter().all(|(name, files)| {
        validate_share_name(name).is_ok() && files.iter().all(|f| rel_ok(&f.path))
    })
}

fn save(dir: &Path, name: &str, device: &Device) -> io::Result<()> {
    write_atomic(&index_file(dir, name), &serde_json::to_vec(device)?)
}

async fn send(ws: &mut WebSocket, msg: Message) -> bool {
    matches!(
        timeout(Duration::from_secs(10), ws.send(msg)).await,
        Ok(Ok(()))
    )
}

async fn order(ws: &mut WebSocket, msg: &HubMsg) -> bool {
    match serde_json::to_string(msg) {
        Ok(json) => send(ws, Message::text(json)).await,
        Err(_) => false,
    }
}

/// Un texto de un agente, sin caracteres de control y con tope.
fn short(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control())
        .take(MAX_TEXT)
        .collect()
}

/// Apunta que `name` se ha conectado o desconectado.
fn note(hub: &mut Hub, name: &str, online: bool) {
    let t = now();
    let history = hub.history.entry(name.to_owned()).or_default();
    history.push_back((t, online));
    while history.len() > MAX_HISTORY || history.front().is_some_and(|h| h.0 + HISTORY_LIFE < t) {
        history.pop_front();
    }
}

struct Hello {
    hash: String,
    inbox: bool,
    direct: bool,
    proto: u16,
    info: Option<AgentInfo>,
}

async fn read_hello(ws: &mut WebSocket) -> Option<Hello> {
    let first = async {
        loop {
            match ws.recv().await?.ok()? {
                Message::Ping(_) | Message::Pong(_) => continue,
                Message::Text(t) => return serde_json::from_str::<AgentMsg>(&t).ok(),
                _ => return None,
            }
        }
    };
    match timeout(Duration::from_secs(10), first).await.ok()?? {
        AgentMsg::Hello {
            hash,
            inbox,
            direct,
            proto,
            info,
        } if hash.len() <= 64 => Some(Hello {
            hash,
            inbox,
            direct,
            proto,
            info: info.map(|i| AgentInfo {
                version: short(&i.version),
                os: short(&i.os),
                arch: short(&i.arch),
            }),
        }),
        _ => None,
    }
}

async fn conn(state: Shared, mut ws: WebSocket, name: String, token: [u8; 32], ip: IpAddr) {
    let Some(Hello {
        hash,
        inbox,
        direct,
        proto,
        info,
    }) = read_hello(&mut ws).await
    else {
        return;
    };
    let on_hub = same_machine(ip);
    let (tx, mut orders) = mpsc::channel(16);
    let (id, mut need) = {
        let mut hub = state.lock().await;
        // Se pudo olvidar este equipo (o cambiar su pase) mientras llegaba el hello.
        if !hub.tokens.iter().any(|(n, t)| *n == name && *t == token) {
            return;
        }
        let id = hub.next_id;
        hub.next_id += 1;
        if !hub.conns.contains_key(&name) {
            note(&mut hub, &name, true);
        }
        // Si ya había una conexión con este nombre, esto suelta su `orders` y la cierra.
        hub.conns.insert(
            name.clone(),
            Conn {
                id,
                orders: tx,
                inbox,
                proto,
                direct: direct.then_some(ip),
                on_hub,
                heard: Instant::now(),
                latency_ms: None,
                info,
                stats: None,
            },
        );
        queue::ready(&hub, Some(&name), None);
        if inbox {
            queue::ready(&hub, None, Some(&name));
        }
        let need = match hub.devices.get_mut(&name) {
            Some(d) => {
                d.last_seen = now();
                d.on_hub = on_hub;
                d.hash != hash
            }
            None => true,
        };
        (id, need)
    };
    // La huella que ya hemos pedido, para no pedir el mismo índice en cada latido.
    let mut asked = hash;
    // Cuándo salió el último ping, para medir lo que tarda en volver.
    let mut pinged: Option<Instant> = None;
    // shortcut: un índice de 30 MB por una wifi muy lenta puede tardar más que este plazo.
    let mut deadline = Instant::now() + DEAD_AFTER;
    loop {
        if need && !order(&mut ws, &HubMsg::NeedIndex).await {
            break;
        }
        need = false;
        let incoming = tokio::select! {
            msg = ws.recv() => msg,
            cmd = orders.recv() => match cmd {
                Some(cmd) => {
                    if !order(&mut ws, &cmd).await {
                        break;
                    }
                    continue;
                }
                None => {
                    let frame = CloseFrame {
                        code: 4000,
                        reason: tr!("the hub closed the connection (it stopped, this device was forgotten, or another one uses this name)", "el hub cerró la conexión (se ha parado, se ha olvidado este equipo, o otro usa este nombre)").into(),
                    };
                    send(&mut ws, Message::Close(Some(frame))).await;
                    break;
                }
            },
            _ = tokio::time::sleep_until(deadline) => break,
        };
        deadline = Instant::now() + DEAD_AFTER;
        if let Some(c) = state
            .lock()
            .await
            .conns
            .get_mut(&name)
            .filter(|c| c.id == id)
        {
            c.heard = Instant::now();
            if matches!(incoming, Some(Ok(Message::Pong(_))))
                && let Some(sent) = pinged.take()
            {
                c.latency_ms = Some(sent.elapsed().as_millis().try_into().unwrap_or(u32::MAX));
            }
        }
        let text = match incoming {
            Some(Ok(Message::Text(t))) => t,
            Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
            _ => break,
        };
        match serde_json::from_str::<AgentMsg>(&text) {
            Ok(AgentMsg::Received {
                req_id,
                status,
                name: saved,
            }) if saved.len() <= 255 => {
                let mut hub = state.lock().await;
                // Solo quien tenía el pedido, por la misma conexión.
                if hub
                    .sending
                    .get(&req_id)
                    .is_some_and(|s| s.device == name && s.conn_id == id)
                    && let Some(sending) = hub.sending.remove(&req_id)
                {
                    sending.finish(status, saved);
                }
            }
            Ok(AgentMsg::Answer { req_id, answer }) => {
                ask::answered(&mut *state.lock().await, &req_id, &name, id, answer);
            }
            Ok(AgentMsg::Direct { req_id, port, pin }) if pin.len() <= 64 => {
                let mut hub = state.lock().await;
                // Solo a quien se le preguntó, por la misma conexión.
                if hub
                    .direct
                    .get(&req_id)
                    .is_some_and(|p| p.device == name && p.conn_id == id)
                    && let Some(pending) = hub.direct.remove(&req_id)
                {
                    let _ = pending.reply.send((port, pin));
                }
            }
            Ok(AgentMsg::Beat { hash, inbox, stats }) if hash.len() <= 64 => {
                let mut hub = state.lock().await;
                if let Some(c) = hub.conns.get_mut(&name).filter(|c| c.id == id) {
                    let turned_on = inbox && !c.inbox;
                    c.inbox = inbox;
                    c.stats = stats;
                    if turned_on {
                        queue::ready(&hub, None, Some(&name));
                    }
                }
                let stale = match hub.devices.get_mut(&name) {
                    Some(d) => {
                        d.last_seen = now();
                        d.hash != hash
                    }
                    None => true,
                };
                need = stale && asked != hash;
                asked = hash;
                drop(hub);
                // Con un índice por pedir no se mide: primero va la orden.
                if !need {
                    pinged = Some(Instant::now());
                    if !send(&mut ws, Message::Ping(Default::default())).await {
                        break;
                    }
                }
            }
            Ok(AgentMsg::Index { hash, shares }) if hash.len() <= 64 && valid(&shares) => {
                let (gate, dir) = {
                    let hub = state.lock().await;
                    (hub.save_gate.clone(), hub.dir.clone())
                };
                let _saving = gate.lock().await;
                let current = |hub: &Hub| hub.conns.get(&name).is_some_and(|c| c.id == id);
                if !current(&*state.lock().await) {
                    continue; // otra conexión nos ha sustituido (o se ha olvidado el equipo)
                }
                let device = Device {
                    hash,
                    last_seen: now(),
                    shares: Arc::new(shares),
                    on_hub,
                };
                let n = name.clone();
                let saved = tokio::task::spawn_blocking(move || {
                    save(&dir, &n, &device)?;
                    Ok::<_, io::Error>(device)
                })
                .await
                .map_err(io::Error::other)
                .and_then(|r| r);
                let mut hub = state.lock().await;
                if !current(&hub) {
                    continue;
                }
                match saved {
                    // Primero a disco y luego a memoria.
                    Ok(device) => {
                        hub.devices.insert(name.clone(), device);
                        println!(
                            "{}",
                            tr!("{name}'s file list updated", "índice de {name} actualizado")
                        );
                    }
                    Err(e) => {
                        // `asked` se queda como está: con la SD llena, volver a pedirlo en cada
                        // latido sería un bucle. Se reintentará al cambiar la huella o reconectar.
                        eprintln!(
                            "{}",
                            tr!(
                                "cannot save {name}'s file list: {e}",
                                "no puedo guardar el índice de {name}: {e}"
                            )
                        );
                    }
                }
            }
            _ => break,
        }
    }
    let mut hub = state.lock().await;
    // Lo que se le estaba mandando por esta conexión ya no va a llegar.
    hub.sending.retain(|_, s| s.conn_id != id);
    hub.asking.retain(|_, a| a.conn_id != id);
    hub.tunnels.retain(|_, t| t.conn_id != id);
    // Solo si seguimos siendo nosotros: una conexión vieja no debe apagar a la nueva.
    if hub.conns.get(&name).is_none_or(|c| c.id != id) {
        return;
    }
    hub.conns.remove(&name);
    note(&mut hub, &name, false);
    let (gate, dir) = (hub.save_gate.clone(), hub.dir.clone());
    drop(hub);
    // Para que tras reiniciar el hub se sepa cuándo se le vio por última vez.
    let _saving = gate.lock().await;
    let device = {
        let mut hub = state.lock().await;
        hub.devices.get_mut(&name).map(|d| {
            d.last_seen = now();
            d.clone()
        })
    };
    if let Some(device) = device {
        let saved = tokio::task::spawn_blocking(move || save(&dir, &name, &device)).await;
        if let Ok(Err(e)) = saved {
            eprintln!("last_seen: {e}");
        }
    }
}

/// El equipo que habla, sacado de su pase. Se resuelve antes de leer el cuerpo de la petición.
pub(crate) struct AgentName(pub String, pub [u8; 32]);

impl FromRequestParts<Shared> for AgentName {
    type Rejection = StatusCode;

    async fn from_request_parts(parts: &mut Parts, state: &Shared) -> Result<Self, StatusCode> {
        let token = parts
            .headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .ok_or(StatusCode::UNAUTHORIZED)?;
        let given = sha256(token);
        let hub = state.lock().await;
        let mut found = None;
        // Se recorren todos, sin parar al acertar, para que el tiempo no delate cuál era.
        for (name, stored) in &hub.tokens {
            if same(&given, stored) {
                found = Some(name.clone());
            }
        }
        found
            .map(|name| AgentName(name, given))
            .ok_or(StatusCode::UNAUTHORIZED)
    }
}

async fn agent_ws(
    State(state): State<Shared>,
    AgentName(name, token): AgentName,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Response {
    // Cualquier web puede abrir un WebSocket a 127.0.0.1, y aquí no hay preflight que lo pare.
    // Pero el navegador siempre manda Origin, y nuestro agente nunca.
    if headers.contains_key(header::ORIGIN) {
        return StatusCode::FORBIDDEN.into_response();
    }
    upgrade
        .max_message_size(MAX_MESSAGE)
        .max_frame_size(MAX_MESSAGE)
        .on_upgrade(move |ws| async move {
            let ip = peer.ip().to_canonical();
            state.lock().await.wake.learn(&name, ip);
            conn(state, ws, name, token, ip).await
        })
}

#[derive(Deserialize)]
struct JoinRequest {
    name: String,
    code: String,
}

/// Un equipo nuevo cambia el código de `rede invite` por su pase.
fn same_machine(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(v4) => v4.is_loopback() || rede_core::config::local_ipv4s().contains(&v4),
        ip => ip.is_loopback(),
    }
}

async fn join(
    State(state): State<Shared>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(req): Json<JoinRequest>,
) -> Response {
    // Sin contraseña solo se une el propio equipo del hub; desde la red, por `/api/pair`.
    if headers.contains_key(header::ORIGIN) || !same_machine(peer.ip()) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let home = {
        let mut hub = state.lock().await;
        if hub.joins.locked(peer.ip(), now()) {
            return StatusCode::TOO_MANY_REQUESTS.into_response();
        }
        hub.home.clone()
    };
    let redeemed =
        tokio::task::spawn_blocking(move || auth::redeem(&home, &req.name, &req.code)).await;
    match redeemed {
        Ok(Ok(Ok(token))) => {
            state.lock().await.joins.forget(peer.ip());
            refresh(&state).await;
            Json(serde_json::json!({ "token": token })).into_response()
        }
        Ok(Ok(Err(status))) => {
            if status == StatusCode::FORBIDDEN {
                state.lock().await.joins.fail(peer.ip(), now());
            }
            status.into_response()
        }
        _ => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

fn session_id(headers: &HeaderMap) -> Option<String> {
    let cookies = headers.get(header::COOKIE)?.to_str().ok()?;
    cookies
        .split(';')
        .find_map(|c| c.trim().strip_prefix(&format!("{COOKIE}=")))
        .map(str::to_owned)
}

async fn require_login(State(state): State<Shared>, req: Request, next: Next) -> Response {
    let ok = {
        let hub = state.lock().await;
        if hub.auth.password.is_none() {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                tr!(
                    "no password set; on the hub run: rede password",
                    "no hay contraseña; en el hub: rede password"
                ),
            )
                .into_response();
        }
        session_id(req.headers()).is_some_and(|id| {
            hub.sessions
                .get(&sha256(&id))
                .is_some_and(|expires| *expires > now())
        })
    };
    if ok {
        next.run(req).await
    } else {
        (
            StatusCode::UNAUTHORIZED,
            tr!("sign in at /login", "inicia sesión en /login"),
        )
            .into_response()
    }
}

const LOGIN_PAGE: &str = include_str!("../web/login.html");

/// Las páginas se sirven en el idioma del hub: se rellenan los huecos `{{...}}` con texto propio.
fn page(template: &str) -> String {
    [
        ("{{lang}}", tr!("en", "es-ES")),
        ("{{search}}", tr!("Search files…", "Buscar archivos…")),
        ("{{contents}}", tr!("In contents", "En el contenido")),
        ("{{logout}}", tr!("Sign out", "Salir")),
        ("{{password}}", tr!("Password", "Contraseña")),
        ("{{enter}}", tr!("Sign in", "Entrar")),
    ]
    .iter()
    .fold(template.to_owned(), |page, (hole, text)| {
        page.replace(hole, text)
    })
}

/// Una página con un mensaje fijo: lo que escribe el usuario nunca se devuelve.
fn login_html(status: StatusCode, msg: &str) -> Response {
    (
        status,
        [
            (
                header::CONTENT_SECURITY_POLICY,
                "default-src 'none'; style-src 'self'; img-src 'self'; manifest-src 'self'; font-src 'self'; form-action 'self'; base-uri 'none'; frame-ancestors 'none'",
            ),
            (header::CACHE_CONTROL, "no-store"),
        ],
        axum::response::Html(page(LOGIN_PAGE).replace("{{msg}}", msg)),
    )
        .into_response()
}

async fn login_page(State(state): State<Shared>) -> Response {
    if state.lock().await.auth.password.is_none() {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            tr!(
                "no password set; on the hub run: rede password",
                "no hay contraseña; en el hub: rede password"
            ),
        )
            .into_response();
    }
    login_html(StatusCode::OK, "")
}

#[derive(Deserialize)]
struct LoginForm {
    password: String,
}

async fn login(
    State(state): State<Shared>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Form(form): Form<LoginForm>,
) -> Response {
    let (throttle, phc) = {
        let hub = state.lock().await;
        (hub.throttle.clone(), hub.auth.password.clone())
    };
    let Some(phc) = phc else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    // Se mantiene mientras se comprueba la contraseña: en la Pi, un Argon2 a la vez.
    let mut throttle = throttle.lock().await;
    if throttle.locked(peer.ip(), now()) {
        return login_html(
            StatusCode::TOO_MANY_REQUESTS,
            &tr!(
                "Too many attempts, wait a moment.",
                "Demasiados intentos, espera un poco."
            ),
        );
    }
    let attempt = form.password;
    let ok = tokio::task::spawn_blocking(move || auth::verify(&phc, &attempt))
        .await
        .unwrap_or(false);
    if !ok {
        throttle.fail(peer.ip(), now());
        return login_html(
            StatusCode::UNAUTHORIZED,
            &tr!("Wrong password.", "Contraseña incorrecta."),
        );
    }
    throttle.forget(peer.ip());
    let Ok(id) = random_hex32() else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    {
        let mut hub = state.lock().await;
        let t = now();
        hub.sessions.retain(|_, expires| *expires > t);
        hub.sessions.insert(sha256(&id), t + SESSION_LIFE);
    }
    // `Secure`: solo viaja por HTTPS. SameSite=Strict impide que otra web use la sesión.
    let cookie =
        format!("{COOKIE}={id}; HttpOnly; Secure; SameSite=Strict; Path=/; Max-Age={SESSION_LIFE}");
    let mut res = Redirect::to("/").into_response();
    if let Ok(value) = HeaderValue::from_str(&cookie) {
        res.headers_mut().insert(header::SET_COOKIE, value);
    }
    res
}

async fn logout(State(state): State<Shared>, headers: HeaderMap) -> Response {
    if let Some(id) = session_id(&headers) {
        state.lock().await.sessions.remove(&sha256(&id));
    }
    let mut res = Redirect::to("/login").into_response();
    let gone = format!("{COOKIE}=; HttpOnly; Secure; SameSite=Strict; Path=/; Max-Age=0");
    if let Ok(value) = HeaderValue::from_str(&gone) {
        res.headers_mut().insert(header::SET_COOKIE, value);
    }
    res
}

fn no_store<T: IntoResponse>(body: T) -> Response {
    ([(header::CACHE_CONTROL, "no-store")], body).into_response()
}

fn view(hub: &Hub, name: &str, d: &Device) -> DeviceView {
    let conn = hub.conns.get(name);
    DeviceView {
        name: name.to_owned(),
        online: conn.is_some(),
        inbox: conn.is_some_and(|c| c.inbox),
        proto: conn.map_or(0, |c| c.proto),
        last_seen: d.last_seen,
        hash: d.hash.clone(),
        shares: d.shares.iter().map(|(k, v)| (k.clone(), v.len())).collect(),
        on_hub: conn.map_or(d.on_hub, |c| c.on_hub),
    }
}

async fn devices(State(state): State<Shared>) -> Response {
    let hub = state.lock().await;
    no_store(Json(
        hub.devices
            .iter()
            .map(|(name, d)| view(&hub, name, d))
            .collect::<Vec<_>>(),
    ))
}

fn presence(conn: Option<&Conn>) -> Presence {
    match conn {
        None => Presence::Off,
        Some(c) if c.heard.elapsed() > SILENT_AFTER => Presence::Silent,
        Some(c) if c.info.is_none() => Presence::Old,
        Some(_) => Presence::Online,
    }
}

async fn status(State(state): State<Shared>) -> Response {
    let (home, mut status) = {
        let hub = state.lock().await;
        let since = now().saturating_sub(HISTORY_LIFE);
        let devices = hub
            .devices
            .iter()
            .map(|(name, d)| {
                let conn = hub.conns.get(name);
                DeviceStatus {
                    device: view(&hub, name, d),
                    state: presence(conn),
                    info: conn.and_then(|c| c.info.clone()),
                    stats: conn.and_then(|c| c.stats.clone()),
                    latency_ms: conn.and_then(|c| c.latency_ms),
                    wake: conn.is_none() && hub.wake.macs.contains_key(name),
                    history: hub.history.get(name).map_or_else(Vec::new, |h| {
                        h.iter().copied().filter(|h| h.0 >= since).collect()
                    }),
                }
            })
            .collect();
        let this = HubStatus {
            version: env!("CARGO_PKG_VERSION").into(),
            uptime: hub.started.elapsed().as_secs(),
            free: None,
            transfers: download::MAX_DOWNLOADS - hub.slots.available_permits()
                + (send::MAX_SENDS - hub.send_slots.available_permits()),
        };
        (hub.home.clone(), Status { hub: this, devices })
    };
    status.hub.free =
        tokio::task::spawn_blocking(move || rede_core::incoming::free_space(&home).ok())
            .await
            .ok()
            .flatten();
    no_store(Json(status))
}

async fn files(State(state): State<Shared>, UrlPath(device): UrlPath<String>) -> Response {
    // Se copia el Arc y se suelta el cerrojo: serializar 100 000 archivos no debe parar al hub.
    let shares = state
        .lock()
        .await
        .devices
        .get(&device)
        .map(|d| d.shares.clone());
    match shares {
        Some(shares) => no_store(Json(shares)),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

fn asset(body: impl IntoResponse, kind: &'static str, csp: Option<&'static str>) -> Response {
    let mut res = (
        [
            (header::CONTENT_TYPE, kind),
            (header::CACHE_CONTROL, "no-cache"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        body,
    )
        .into_response();
    if let Some(csp) = csp {
        res.headers_mut().insert(
            header::CONTENT_SECURITY_POLICY,
            HeaderValue::from_static(csp),
        );
    }
    res
}

/// Ni scripts ni estilos en línea, nada externo, y solo se habla con este mismo hub.
const PAGE_CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self'; manifest-src 'self'; font-src 'self'; media-src 'self'; connect-src 'self'; form-action 'self'; base-uri 'none'; frame-ancestors 'none'";

/// ¿Este `Host` es una dirección por la que de verdad se llega al hub?
/// Una IP escrita tal cual no puede ser un dominio del atacante apuntado aquí (DNS rebinding);
/// un nombre solo vale si el dueño lo ha dado de alta.
fn host_ok(host: &str, port: u16, names: &[String]) -> bool {
    let Some(rest) = host.strip_suffix(&format!(":{port}")) else {
        return false;
    };
    rest.parse::<Ipv4Addr>().is_ok()
        || rest
            .strip_prefix('[')
            .and_then(|r| r.strip_suffix(']'))
            .is_some_and(|r| r.parse::<Ipv6Addr>().is_ok())
        || names.iter().any(|n| n.eq_ignore_ascii_case(rest))
}

fn request_ok(req: &Request, port: u16, names: &[String]) -> bool {
    let host = req
        .headers()
        .get(header::HOST)
        .and_then(|h| h.to_str().ok());
    let Some(host) = host.filter(|h| host_ok(h, port, names)) else {
        return false;
    };
    // Si el navegador dice que la petición la provoca otra web, fuera.
    let site_ok = req
        .headers()
        .get("sec-fetch-site")
        .is_none_or(|v| v == "same-origin" || v == "none");
    // Safari 14 no manda Sec-Fetch-Site, pero sí Origin en los POST.
    let origin_ok = matches!(
        *req.method(),
        axum::http::Method::GET | axum::http::Method::HEAD
    ) || req
        .headers()
        .get(header::ORIGIN)
        .is_none_or(|o| o.to_str().is_ok_and(|o| o == format!("https://{host}")));
    site_ok && origin_ok
}

async fn form_timeout(req: Request, next: Next) -> Response {
    timeout(FORM_WAIT, next.run(req))
        .await
        .unwrap_or_else(|_| StatusCode::REQUEST_TIMEOUT.into_response())
}

fn router(state: Shared, port: u16, names: Vec<String>) -> Router {
    // Lo que ve el usuario va detrás de la contraseña.
    let web = Router::new()
        .route(protocol::DEVICES_PATH, get(devices))
        .route(protocol::STATUS_PATH, get(status))
        .route(&format!("{}/{{device}}", protocol::FILES_PATH), get(files))
        .route(
            &format!("{}/{{device}}/{{share}}/{{*path}}", protocol::DOWNLOAD_PATH),
            get(download::download),
        )
        .route("/thumb/{device}/{share}/{*path}", get(download::thumbnail))
        .route("/zip/{device}/{share}", get(folder::share))
        .route("/zip/{device}/{share}/{*path}", get(folder::folder))
        .route(
            &format!("{}/{{device}}/{{name}}", protocol::SEND_PATH),
            post(send::send),
        )
        .route(
            &format!("{}/{{device}}/{{name}}", protocol::RESUME_PATH),
            post(send::resume),
        )
        .route(
            &format!("{}/{{key}}", protocol::QUEUE_PATH),
            post(queue::add).layer(DefaultBodyLimit::max(2 << 20)),
        )
        .route(
            &format!("{}/{{device}}/{{share}}/{{*path}}", protocol::DIRECT_PATH),
            post(direct::direct),
        )
        .route(
            &format!("{}/{{device}}/{{name}}", protocol::DIRECT_SEND_PATH),
            post(direct::receive),
        )
        .route(
            &format!("{}/{{device}}/{{share}}/{{*path}}", protocol::HASH_PATH),
            get(ask::hash),
        )
        .route(
            &format!("{}/{{device}}", protocol::OFFER_PATH),
            post(ask::offer).layer(DefaultBodyLimit::max(4096)),
        )
        .route(protocol::SEARCH_PATH, get(ask::search))
        .route(
            &format!("{}/{{device}}/{{share}}/{{*path}}", protocol::COPY_PATH),
            post(copy::copy),
        )
        .route("/api/wake/{device}", post(wake::wake))
        .route(
            protocol::NOTES_PATH,
            get(notes::list)
                .post(notes::add)
                .layer(DefaultBodyLimit::max(notes::MAX_NOTE)),
        )
        .route(
            &format!("{}/{{id}}", protocol::NOTES_PATH),
            delete(notes::remove),
        )
        .route(
            &format!("{}/{{device}}", protocol::BRIEFCASE_PATH),
            post(briefcase::open),
        )
        .route_layer(middleware::from_fn_with_state(state.clone(), require_login));
    Router::new()
        .route(
            "/",
            get(|| async {
                asset(
                    page(include_str!("../web/index.html")),
                    "text/html; charset=utf-8",
                    Some(PAGE_CSP),
                )
            }),
        )
        .route(
            "/app.js",
            get(|| async {
                asset(
                    include_str!("../web/app.js"),
                    "text/javascript; charset=utf-8",
                    None,
                )
            }),
        )
        .route(
            "/app.css",
            get(|| async {
                asset(
                    include_str!("../web/app.css"),
                    "text/css; charset=utf-8",
                    None,
                )
            }),
        )
        .route(
            "/logo.svg",
            get(|| async {
                asset(
                    include_bytes!("../../rede-app/web/logo.svg").as_slice(),
                    "image/svg+xml",
                    None,
                )
            }),
        )
        .route(
            "/manifest.webmanifest",
            get(|| async {
                asset(
                    include_bytes!("../web/manifest.webmanifest").as_slice(),
                    "application/manifest+json",
                    None,
                )
            }),
        )
        .route(
            "/icon-180.png",
            get(|| async {
                asset(
                    include_bytes!("../web/icon-180.png").as_slice(),
                    "image/png",
                    None,
                )
            }),
        )
        .route(
            "/icon-512.png",
            get(|| async {
                asset(
                    include_bytes!("../web/icon-512.png").as_slice(),
                    "image/png",
                    None,
                )
            }),
        )
        .route(
            "/fonts/Inter-Regular.woff2",
            get(|| async {
                asset(
                    include_bytes!("../../rede-app/web/fonts/Inter-Regular.woff2").as_slice(),
                    "font/woff2",
                    None,
                )
            }),
        )
        .route(
            "/fonts/Inter-SemiBold.woff2",
            get(|| async {
                asset(
                    include_bytes!("../../rede-app/web/fonts/Inter-SemiBold.woff2").as_slice(),
                    "font/woff2",
                    None,
                )
            }),
        )
        .route(protocol::AGENT_PATH, get(agent_ws))
        .route(protocol::PAIR_PATH, get(pair::pair))
        .route(
            &format!("{}/{{req_id}}", protocol::AGENT_BRIEFCASE_PATH),
            get(briefcase::take).post(briefcase::answer),
        )
        .route(
            &format!("{}/{{req_id}}", protocol::INBOX_PATH),
            get(send::inbox),
        )
        .route(
            &format!("{}/{{req_id}}", protocol::UPLOAD_PATH),
            post(download::upload),
        )
        .route(
            &format!("{}/{{key}}", protocol::QUEUE_PATH),
            delete(queue::remove),
        )
        .route(
            &format!("{}/{{device}}", protocol::AGENT_OFFER_PATH),
            post(queue::offer).layer(DefaultBodyLimit::max(4096)),
        )
        .route(
            &format!("{}/{{device}}/{{name}}", protocol::AGENT_SEND_PATH),
            post(queue::send),
        )
        .route(
            protocol::JOIN_PATH,
            post(join)
                .layer(DefaultBodyLimit::max(4096))
                .layer(middleware::from_fn(form_timeout)),
        )
        .route(
            "/login",
            get(login_page)
                .post(login)
                .layer(DefaultBodyLimit::max(1024))
                .layer(middleware::from_fn(form_timeout)),
        )
        .route("/logout", post(logout))
        .merge(web)
        // Contra DNS rebinding y contra otras webs que provoquen peticiones.
        .layer(middleware::from_fn(move |req: Request, next: Next| {
            let ok = request_ok(&req, port, &names);
            async move {
                if ok {
                    next.run(req).await
                } else {
                    StatusCode::FORBIDDEN.into_response()
                }
            }
        }))
        .with_state(state)
}

/// Tailscale reparte direcciones del rango 100.64.0.0/10 (el de CGNAT).
fn is_tailscale(ip: Ipv4Addr) -> bool {
    let [a, b, ..] = ip.octets();
    a == 100 && (64..128).contains(&b)
}

/// Nombres con los que se puede llegar al hub, además de por IP: este equipo y los que dé el dueño.
fn host_names(extra: Vec<String>) -> Vec<String> {
    let mut names = extra;
    names.push("localhost".into());
    if let Ok(h) = config::hostname() {
        names.push(format!("{h}.local"));
    }
    names
}

/// El hub tal como lo arrancan la CLI, la app y el servicio: se anuncia en la red y atiende.
pub async fn run(hub: HubArgs) -> io::Result<()> {
    let HubArgs {
        port,
        bind,
        names,
        no_mdns,
    } = hub;
    // Solo si se abre a la red.
    if !bind.is_loopback() && !no_mdns {
        let _ = config::hostname()
            .and_then(|name| discover::advertise_forever(Kind::Hub, name, port, bind))
            .inspect_err(|e| {
                eprintln!(
                    "{}",
                    tr!(
                        "warning: cannot announce the hub on the network ({e})",
                        "aviso: no puedo anunciar el hub en la red ({e})"
                    )
                )
            });
    }
    serve(bind, port, names).await
}

async fn serve(bind: IpAddr, port: u16, names: Vec<String>) -> io::Result<()> {
    let home = config::rede_home()?;
    config::create_home(&home)?;
    let listener = TcpListener::bind(SocketAddr::new(bind, port)).await?;
    let names = host_names(names);
    tls::ensure(&home, &names)?;
    println!(
        "{}",
        tr!(
            "hub listening (Ctrl-C to stop). Open it in a browser at:",
            "hub escuchando (Ctrl-C para parar). Ábrelo en el navegador con:"
        )
    );
    if bind.is_unspecified() {
        for ip in config::local_ipv4s() {
            let note = if is_tailscale(ip) {
                tr!(
                    "  (Tailscale: to reach it from outside home)",
                    "  (Tailscale: para entrar desde fuera de casa)"
                )
            } else {
                String::new()
            };
            println!("  https://{ip}:{port}{note}");
        }
        if let Some(n) = names.iter().find(|n| n.ends_with(".local")) {
            println!("  https://{n}:{port}");
        }
    } else {
        println!("  https://{bind}:{port}");
    }
    println!(
        "{}",
        tr!(
            "hub fingerprint: {}",
            "huella del hub: {}",
            hex(&tls::pin(&home)?)
        )
    );
    println!(
        "{}",
        tr!(
            "The browser will warn once that the certificate is self-signed: that is expected (see docs/PLAN.md).",
            "El navegador avisará una vez de que el certificado es propio: es normal (ver docs/PLAN.md)."
        )
    );
    if !bind.is_loopback() {
        println!(
            "{}",
            tr!(
                "Traffic is encrypted, but do not open the port on your router.",
                "Va cifrado, pero no abras el puerto en el router."
            )
        );
    }
    serve_on(listener, home, names, async {
        let _ = tokio::signal::ctrl_c().await;
    })
    .await
}

/// Atiende conexiones una a una, con tope y con tiempo máximo para mandar las cabeceras.
/// Es nuestro porque `axum::serve` no deja poner ni lo uno ni lo otro, ni da la IP de quien llama sin más.
/// Resta una conexión abierta de esa dirección al acabar la tarea.
struct Release(Arc<std::sync::Mutex<HashMap<IpAddr, usize>>>, IpAddr);

impl Drop for Release {
    fn drop(&mut self) {
        let mut open = self.0.lock().unwrap();
        if let Some(n) = open.get_mut(&self.1) {
            *n -= 1;
            if *n == 0 {
                open.remove(&self.1);
            }
        }
    }
}

/// Espera a que se pida parar. `wait_for` devuelve una referencia que no puede cruzar un await: aquí se descarta.
async fn stopped(rx: &mut watch::Receiver<bool>) {
    let _ = rx.wait_for(|s| *s).await;
}

async fn accept_loop(
    listener: TcpListener,
    app: Router,
    mut stopping: watch::Receiver<bool>,
    slots: Arc<Semaphore>,
    tls: Option<tokio_rustls::TlsAcceptor>,
) {
    let per_ip: Arc<std::sync::Mutex<HashMap<IpAddr, usize>>> = Arc::default();
    loop {
        // El permiso se pide antes de aceptar: con la tabla llena, el resto espera en la cola del sistema.
        let permit = tokio::select! {
            p = slots.clone().acquire_owned() => match p { Ok(p) => p, Err(_) => return },
            _ = stopped(&mut stopping) => return,
        };
        let (tcp, peer) = tokio::select! {
            r = listener.accept() => match r {
                Ok(x) => x,
                Err(e) => {
                    // Por ejemplo, demasiados archivos abiertos: no girar en vacío.
                    eprintln!("accept: {e}");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
            },
            _ = stopped(&mut stopping) => return,
        };
        let _ = tcp.set_nodelay(true);
        let ip = Throttles::key(peer.ip());
        {
            let mut open = per_ip.lock().unwrap();
            let n = open.entry(ip).or_insert(0);
            if *n >= MAX_CONNS_PER_IP {
                continue; // se cierra sin más: tcp y permit se sueltan aquí
            }
            *n += 1;
        }
        let per_ip = per_ip.clone();
        let app = app.clone();
        let stop = stopping.clone();
        let tls = tls.clone();
        tokio::spawn(async move {
            let _permit = permit;
            let _count = Release(per_ip, ip);
            match tls {
                None => serve_conn(tcp, app, peer, stop).await,
                Some(acceptor) => {
                    // El apretón de manos TLS también tiene tiempo máximo (cliente que se calla).
                    if let Ok(Ok(stream)) = timeout(HEADER_WAIT, acceptor.accept(tcp)).await {
                        serve_conn(stream, app, peer, stop).await;
                    }
                }
            }
        });
    }
}

async fn serve_conn<S>(io: S, app: Router, peer: SocketAddr, mut stop: watch::Receiver<bool>)
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    {
        {
            let svc = service_fn(move |mut req: hyper::Request<Incoming>| {
                req.extensions_mut().insert(ConnectInfo(peer));
                app.clone().call(req)
            });
            let mut http = http1::Builder::new();
            // Sin temporizador, `header_read_timeout` hace panic.
            http.timer(TokioTimer::new())
                .header_read_timeout(HEADER_WAIT);
            // `with_upgrades`: sin esto, el WebSocket de los agentes no funciona.
            let conn = http.serve_connection(TokioIo::new(io), svc).with_upgrades();
            tokio::pin!(conn);
            tokio::select! {
                _ = conn.as_mut() => {}
                _ =  stopped(&mut stop) => {
                    conn.as_mut().graceful_shutdown();
                    let _ = conn.await;
                }
            }
        }
    }
}

pub async fn serve_on(
    listener: TcpListener,
    home: PathBuf,
    names: Vec<String>,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> io::Result<()> {
    run_hub(listener, home, names, shutdown, true).await
}

/// `secure = false` (solo en pruebas del propio hub) deja el hub en TCP plano.
async fn run_hub(
    listener: TcpListener,
    home: PathBuf,
    names: Vec<String>,
    shutdown: impl Future<Output = ()> + Send + 'static,
    secure: bool,
) -> io::Result<()> {
    let port = listener.local_addr()?.port();
    let acceptor = if secure {
        tls::ensure(&home, &names)?;
        Some(tls::acceptor(&home)?)
    } else {
        None
    };
    let state = load(home.clone())?;
    if state.lock().await.auth.password.is_none() {
        eprintln!(
            "{}",
            tr!(
                "warning: no password set, the web page will not work until you run `rede password`",
                "aviso: no hay contraseña, la web no funcionará hasta que ejecutes `rede password`"
            )
        );
    }
    // Los comandos `rede invite`, `forget`... escriben el archivo; el hub lo relee cada segundo.
    let watcher = {
        let state = state.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                rede_core::i18n::reload(&home);
                refresh(&state).await;
            }
        })
    };
    let (signal, stopping) = watch::channel(false);
    tokio::spawn(async move {
        shutdown.await;
        let _ = signal.send(true);
    });
    let slots = Arc::new(Semaphore::new(MAX_CONNS));
    accept_loop(
        listener,
        router(state.clone(), port, names),
        stopping,
        slots.clone(),
        acceptor,
    )
    .await;
    watcher.abort();
    // Una descarga puede durar horas: se cortan, y se espera un poco a que las respuestas acaben.
    {
        let mut hub = state.lock().await;
        hub.conns.clear(); // soltar `orders` hace que cada WebSocket se despida
        hub.pending.clear();
    }
    let _ = timeout(Duration::from_secs(2), slots.acquire_many(MAX_CONNS as u32)).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    Ok(())
}

#[cfg(test)]
pub(crate) mod testutil {
    use super::*;
    use futures_util::SinkExt;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;
    use tokio_tungstenite::tungstenite::Error as WsError;
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    use tokio_tungstenite::tungstenite::protocol::Message as Msg;
    use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};

    pub type Client = WebSocketStream<MaybeTlsStream<TcpStream>>;

    pub fn run(f: impl Future<Output = ()>) {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            timeout(Duration::from_secs(30), f)
                .await
                .expect("test colgado")
        });
    }

    pub async fn start(home: &Path) -> (Shared, u16) {
        let state = load(home.to_owned()).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let app = router(state.clone(), port, vec!["pi.local".into()]);
        let (tx, stopping) = watch::channel(false);
        // Con el emisor vivo, el bucle no se para solo.
        tokio::spawn(async move {
            let _keep = tx;
            std::future::pending::<()>().await
        });
        let slots = Arc::new(Semaphore::new(MAX_CONNS));
        tokio::spawn(accept_loop(listener, app, stopping, slots, None));
        (state, port)
    }

    /// Respuesta entera, en minúsculas.
    pub async fn http(port: u16, method: &str, path: &str, extra: &str, body: &str) -> String {
        let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let req = format!(
            "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\
             Content-Length: {}\r\n{extra}\r\n{body}",
            body.len()
        );
        s.write_all(req.as_bytes()).await.unwrap();
        let mut out = Vec::new();
        let _ = s.read_to_end(&mut out).await;
        String::from_utf8_lossy(&out).to_lowercase()
    }

    /// Empareja un equipo como lo harían `rede invite` y `rede join`.
    pub async fn pair(state: &Shared, name: &str) -> String {
        let home = state.lock().await.home.clone();
        let code = auth::issue_code(&home).unwrap();
        let token = auth::redeem(&home, name, &code).unwrap().unwrap();
        refresh(state).await;
        token
    }

    /// Pone contraseña, entra por /login y devuelve la cabecera `Cookie`.
    pub async fn cookie(state: &Shared, port: u16) -> String {
        let home = state.lock().await.home.clone();
        auth::set_password(&home, "correcta-123").unwrap();
        refresh(state).await;
        let form = "Content-Type: application/x-www-form-urlencoded\r\n";
        let res = http(port, "POST", "/login", form, "password=correcta-123").await;
        let value = res
            .split("set-cookie: ")
            .nth(1)
            .expect("sin cookie")
            .split(';')
            .next()
            .unwrap();
        format!("Cookie: {value}\r\n")
    }

    pub async fn ws(port: u16, token: Option<&str>) -> Result<Client, WsError> {
        let mut req = format!("ws://127.0.0.1:{port}/api/agent")
            .into_client_request()
            .unwrap();
        if let Some(t) = token {
            req.headers_mut()
                .insert("authorization", format!("Bearer {t}").parse().unwrap());
        }
        connect_async(req).await.map(|(ws, _)| ws)
    }

    pub async fn say(ws: &mut Client, msg: &AgentMsg) {
        ws.send(Msg::text(serde_json::to_string(msg).unwrap()))
            .await
            .unwrap();
    }

    pub async fn hello(ws: &mut Client, hash: &str) {
        say(
            ws,
            &AgentMsg::Hello {
                hash: hash.into(),
                inbox: false,
                direct: false,
                proto: 0,
                info: None,
            },
        )
        .await;
    }
}

#[cfg(test)]
mod tests {
    // `run` explícito: el de los tests gana al `run` público del hub.
    use super::testutil::{run, *};
    use super::*;
    use futures_util::{SinkExt, StreamExt};
    use rede_core::protocol::FileEntry;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;
    use tokio_tungstenite::tungstenite::Error as WsError;
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    use tokio_tungstenite::tungstenite::protocol::Message as Msg;

    fn index(path: &str) -> AgentMsg {
        let file = FileEntry {
            path: path.into(),
            size: 4,
            mtime: 0,
        };
        AgentMsg::Index {
            hash: "h1".into(),
            shares: Shares::from([("docs".into(), vec![file])]),
        }
    }

    async fn expect_need_index(ws: &mut Client) {
        let msg = ws.next().await.unwrap().unwrap();
        assert_eq!(msg, Msg::text(r#"{"type":"need_index"}"#));
    }

    async fn until(state: &Shared, what: impl Fn(&Hub) -> bool) {
        while !what(&*state.lock().await) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[test]
    fn pide_el_indice_solo_si_no_lo_tiene() {
        run(async {
            let t = tempfile::tempdir().unwrap();
            let (state, port) = start(t.path()).await;
            let token = pair(&state, "mac").await;
            let mut c = ws(port, Some(&token)).await.unwrap();
            hello(&mut c, "h1").await;
            expect_need_index(&mut c).await;
            say(&mut c, &index("a.txt")).await;
            until(&state, |h| h.devices.contains_key("mac")).await;
            assert!(t.path().join("devices/mac.json").exists());
            drop(c);
            until(&state, |h| h.conns.is_empty()).await;

            // Misma huella: lo primero que llega es la respuesta al ping, no un need_index.
            let mut c = ws(port, Some(&token)).await.unwrap();
            hello(&mut c, "h1").await;
            c.send(Msg::Ping("x".into())).await.unwrap();
            assert_eq!(c.next().await.unwrap().unwrap(), Msg::Pong("x".into()));
            // Huella nueva en un latido: ahora sí lo pide.
            say(
                &mut c,
                &AgentMsg::Beat {
                    hash: "h2".into(),
                    inbox: false,
                    stats: None,
                },
            )
            .await;
            expect_need_index(&mut c).await;
        });
    }

    #[test]
    fn rechaza_origin_y_host_ajeno() {
        run(async {
            let t = tempfile::tempdir().unwrap();
            let (state, port) = start(t.path()).await;
            let token = pair(&state, "mac").await;
            for (name, value) in [("origin", "http://evil.example"), ("host", "evil.example")] {
                let mut req = format!("ws://127.0.0.1:{port}/api/agent")
                    .into_client_request()
                    .unwrap();
                req.headers_mut()
                    .insert("authorization", format!("Bearer {token}").parse().unwrap());
                req.headers_mut().insert(name, value.parse().unwrap());
                match tokio_tungstenite::connect_async(req).await {
                    Err(WsError::Http(res)) => assert_eq!(res.status(), 403, "{name}"),
                    other => panic!("{name}: {other:?}"),
                }
            }
        });
    }

    #[test]
    fn rechaza_indices_con_rutas_malas() {
        run(async {
            let t = tempfile::tempdir().unwrap();
            let (state, port) = start(t.path()).await;
            let token = pair(&state, "mac").await;
            let mut c = ws(port, Some(&token)).await.unwrap();
            hello(&mut c, "h1").await;
            expect_need_index(&mut c).await;
            say(&mut c, &index("../x")).await;
            assert!(!matches!(c.next().await, Some(Ok(Msg::Text(_)))));
            until(&state, |h| h.conns.is_empty()).await;
            assert!(state.lock().await.devices.is_empty());
            assert_eq!(
                std::fs::read_dir(t.path().join("devices")).unwrap().count(),
                0
            );
        });
    }

    #[test]
    fn la_conexion_nueva_sustituye_a_la_vieja() {
        run(async {
            let t = tempfile::tempdir().unwrap();
            let (state, port) = start(t.path()).await;
            let token = pair(&state, "mac").await;
            let mut old = ws(port, Some(&token)).await.unwrap();
            hello(&mut old, "h1").await;
            expect_need_index(&mut old).await;
            let mut new = ws(port, Some(&token)).await.unwrap();
            hello(&mut new, "h1").await;
            expect_need_index(&mut new).await;
            match old.next().await {
                Some(Ok(Msg::Close(Some(f)))) => assert_eq!(u16::from(f.code), 4000),
                other => panic!("{other:?}"),
            }
            drop(old);
            tokio::time::sleep(Duration::from_millis(200)).await;
            assert!(state.lock().await.conns.contains_key("mac"));
            drop(new);
            until(&state, |h| h.conns.is_empty()).await;
        });
    }

    #[test]
    fn al_parar_el_hub_se_despide() {
        run(async {
            let t = tempfile::tempdir().unwrap();
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
            // Emparejado antes de arrancar: el hub lo lee al empezar.
            let code = auth::issue_code(t.path()).unwrap();
            let token = auth::redeem(t.path(), "mac", &code).unwrap().unwrap();
            let server = tokio::spawn(run_hub(
                listener,
                t.path().to_owned(),
                vec![],
                async {
                    let _ = stopped.await;
                },
                false,
            ));
            let mut c = ws(port, Some(&token)).await.unwrap();
            hello(&mut c, "h1").await;
            expect_need_index(&mut c).await;
            stop.send(()).unwrap();
            assert!(matches!(c.next().await, Some(Ok(Msg::Close(_)))));
            timeout(Duration::from_secs(2), server)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
        });
    }

    #[test]
    fn tras_reiniciar_se_acuerda_solo_de_los_emparejados() {
        run(async {
            let t = tempfile::tempdir().unwrap();
            let code = auth::issue_code(t.path()).unwrap();
            auth::redeem(t.path(), "mac", &code).unwrap().unwrap();
            let device = Device {
                hash: "h1".into(),
                last_seen: 1,
                shares: Shares::new().into(),
                on_hub: false,
            };
            let dir = t.path().join("devices");
            std::fs::create_dir_all(&dir).unwrap();
            save(&dir, "mac", &device).unwrap();
            save(&dir, "intruso", &device).unwrap();
            std::fs::write(dir.join("roto.json"), "{a medias").unwrap();
            let state = load(t.path().to_owned()).unwrap();
            let hub = state.lock().await;
            assert_eq!(hub.devices.keys().collect::<Vec<_>>(), ["mac"]);
        });
    }

    #[test]
    fn pase_falso_o_ausente() {
        run(async {
            let t = tempfile::tempdir().unwrap();
            let (state, port) = start(t.path()).await;
            let _real = pair(&state, "mac").await;
            for token in [None, Some("falso"), Some(&"0".repeat(64)[..])] {
                match ws(port, token).await {
                    Err(WsError::Http(res)) => assert_eq!(res.status(), 401, "{token:?}"),
                    other => panic!("{token:?}: {other:?}"),
                }
            }
            // La subida dice que mide 1 GB y no manda nada: tiene que contestar 401 ya, sin esperar el cuerpo.
            let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port))
                .await
                .unwrap();
            let req = format!(
                "POST /upload/abc HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Length: 1000000000\r\n\r\n"
            );
            tokio::io::AsyncWriteExt::write_all(&mut s, req.as_bytes())
                .await
                .unwrap();
            let mut buf = [0u8; 12];
            timeout(
                Duration::from_secs(2),
                tokio::io::AsyncReadExt::read_exact(&mut s, &mut buf),
            )
            .await
            .expect("tardó en contestar")
            .unwrap();
            assert_eq!(&buf, b"HTTP/1.1 401");
        });
    }

    #[test]
    fn olvidar_corta_y_oculta() {
        run(async {
            let t = tempfile::tempdir().unwrap();
            let (state, port) = start(t.path()).await;
            let cookie = cookie(&state, port).await;
            let token = pair(&state, "mac").await;
            let mut c = ws(port, Some(&token)).await.unwrap();
            hello(&mut c, "h1").await;
            expect_need_index(&mut c).await;
            say(&mut c, &index("a.txt")).await;
            until(&state, |h| h.devices.contains_key("mac")).await;
            let listed = http(port, "GET", "/api/files/mac", &cookie, "").await;
            assert!(listed.contains("a.txt"), "{listed}");

            auth::forget(t.path(), "mac").unwrap(); // lo que hace `rede forget`
            refresh(&state).await; // en el hub de verdad, lo hace el vigilante cada segundo
            let closed = timeout(Duration::from_secs(3), c.next())
                .await
                .expect("no se cortó");
            assert!(matches!(
                closed,
                Some(Ok(Msg::Close(_))) | None | Some(Err(_))
            ));
            let listed = http(port, "GET", "/api/devices", &cookie, "").await;
            assert!(listed.ends_with("[]"), "{listed}");
            let gone = http(port, "GET", "/api/files/mac", &cookie, "").await;
            assert!(gone.starts_with("http/1.1 404"), "{gone}");
            assert!(!t.path().join("devices/mac.json").exists());
            // Con el pase viejo ya no se entra.
            assert!(
                matches!(ws(port, Some(&token)).await, Err(WsError::Http(r)) if r.status() == 401)
            );
        });
    }

    #[test]
    fn olvidar_y_emparejar_enseguida_corta_la_conexion_vieja() {
        run(async {
            let t = tempfile::tempdir().unwrap();
            let (state, port) = start(t.path()).await;
            let old = pair(&state, "mac").await;
            let mut c = ws(port, Some(&old)).await.unwrap();
            hello(&mut c, "h1").await;
            expect_need_index(&mut c).await;

            // Sin que el hub llegue a ver el estado intermedio: se olvida y se vuelve a emparejar.
            auth::forget(t.path(), "mac").unwrap();
            let code = auth::issue_code(t.path()).unwrap();
            let new = auth::redeem(t.path(), "mac", &code).unwrap().unwrap();
            refresh(&state).await;

            let closed = timeout(Duration::from_secs(3), c.next())
                .await
                .expect("sigue conectado");
            assert!(matches!(
                closed,
                Some(Ok(Msg::Close(_))) | None | Some(Err(_))
            ));
            assert!(
                matches!(ws(port, Some(&old)).await, Err(WsError::Http(r)) if r.status() == 401)
            );
            assert!(ws(port, Some(&new)).await.is_ok());
        });
    }

    #[test]
    fn emparejar_con_codigo() {
        run(async {
            let t = tempfile::tempdir().unwrap();
            let (state, port) = start(t.path()).await;
            let join = |name: &str, code: &str| {
                let body = format!(r#"{{"name":"{name}","code":"{code}"}}"#);
                async move {
                    let json = "Content-Type: application/json\r\n";
                    http(port, "POST", "/api/join", json, &body).await
                }
            };
            assert!(
                join("mac", "AAAA-AAAA").await.starts_with("http/1.1 403"),
                "sin código"
            );
            let code = auth::issue_code(t.path()).unwrap();
            for _ in 0..4 {
                assert!(join("mac", "AAAA-AAAA").await.starts_with("http/1.1 403"));
            }
            // Cinco fallos desde esta dirección: se frena a quien falla, aunque acierte después...
            assert!(
                join("mac", &code).await.starts_with("http/1.1 429"),
                "debía estar bloqueada esta dirección"
            );
            // ...y el código sigue vivo para quien lo tiene de verdad (otra dirección).
            assert!(auth::read(t.path()).unwrap().code.is_some());
            state.lock().await.joins = Throttles::default();
            let ok = join("mac", &code).await;
            assert!(
                ok.starts_with("http/1.1 200") && ok.contains(r#""token":""#),
                "{ok}"
            );
            assert!(
                join("mac", &code).await.starts_with("http/1.1 403"),
                "un código vale una vez"
            );
            let code = auth::issue_code(t.path()).unwrap();
            assert!(
                join("mac", &code).await.starts_with("http/1.1 409"),
                "nombre repetido"
            );
            let json = "Content-Type: application/json\r\nOrigin: http://evil.example\r\n";
            let res = http(
                port,
                "POST",
                "/api/join",
                json,
                r#"{"name":"x","code":"x"}"#,
            )
            .await;
            assert!(res.starts_with("http/1.1 403"), "{res}");
        });
    }

    #[test]
    fn contrasena_y_sesion() {
        run(async {
            let t = tempfile::tempdir().unwrap();
            let (state, port) = start(t.path()).await;
            let form = "Content-Type: application/x-www-form-urlencoded\r\n";
            let login = |pw: &str| {
                let body = format!("password={pw}");
                async move { http(port, "POST", "/login", form, &body).await }
            };
            // Sin contraseña configurada, todo se cierra.
            for path in ["/api/devices", "/dl/pc/docs/a", "/login"] {
                assert!(
                    http(port, "GET", path, "", "")
                        .await
                        .starts_with("http/1.1 503"),
                    "{path}"
                );
            }
            let cookie = cookie(&state, port).await;
            assert!(http(port, "GET", "/login", "", "").await.contains("<form"));
            assert!(
                http(port, "GET", "/api/devices", "", "")
                    .await
                    .starts_with("http/1.1 401")
            );
            assert!(
                http(port, "GET", "/dl/pc/docs/a", "", "")
                    .await
                    .starts_with("http/1.1 401")
            );
            let res = http(port, "GET", "/api/devices", &cookie, "").await;
            assert!(res.starts_with("http/1.1 200"), "{res}");

            let entrar = login("correcta-123").await;
            for flag in ["httponly", "samesite=strict", "path=/"] {
                assert!(entrar.contains(flag), "falta {flag}: {entrar}");
            }
            assert!(entrar.starts_with("http/1.1 303"));

            // Cambiar la contraseña cierra las sesiones abiertas.
            auth::set_password(t.path(), "otra-contraseña").unwrap();
            refresh(&state).await;
            assert!(
                http(port, "GET", "/api/devices", &cookie, "")
                    .await
                    .starts_with("http/1.1 401")
            );

            // Cerrar sesión.
            let cookie = {
                let r = login("otra-contrase%C3%B1a").await;
                format!(
                    "Cookie: {}\r\n",
                    r.split("set-cookie: ")
                        .nth(1)
                        .unwrap()
                        .split(';')
                        .next()
                        .unwrap()
                )
            };
            assert!(
                http(port, "GET", "/api/devices", &cookie, "")
                    .await
                    .starts_with("http/1.1 200")
            );
            http(port, "POST", "/logout", &cookie, "").await;
            assert!(
                http(port, "GET", "/api/devices", &cookie, "")
                    .await
                    .starts_with("http/1.1 401")
            );

            // Cinco fallos y se bloquea, incluso para la contraseña buena.
            for _ in 0..5 {
                assert!(login("mala").await.starts_with("http/1.1 401"));
            }
            assert!(login("mala").await.starts_with("http/1.1 429"));
            assert!(
                login("otra-contrase%C3%B1a")
                    .await
                    .starts_with("http/1.1 429")
            );
        });
    }

    #[test]
    fn host_permitido() {
        let names = vec!["pi.local".to_string(), "localhost".into()];
        for ok in [
            "10.42.0.1:7070",
            "127.0.0.1:7070",
            "[::1]:7070",
            "pi.local:7070",
            "PI.Local:7070",
            "localhost:7070",
        ] {
            assert!(host_ok(ok, 7070, &names), "{ok}");
        }
        for bad in [
            "10.42.0.1:7071",
            "10.42.0.1",
            "evil.example:7070",
            "1.2.3.4.evil.com:7070",
            "127.1:7070",
            "pi.local.evil.com:7070",
            "[::1:7070",
            ":7070",
            "",
        ] {
            assert!(!host_ok(bad, 7070, &names), "{bad}");
        }
    }

    #[test]
    fn el_bloqueo_es_por_direccion() {
        let (a, b): (IpAddr, IpAddr) = ("10.0.0.5".parse().unwrap(), "10.0.0.6".parse().unwrap());
        let mut t = Throttles::default();
        for _ in 0..5 {
            assert!(!t.locked(a, 100));
            t.fail(a, 100);
        }
        assert!(t.locked(a, 101), "bloqueada");
        assert!(!t.locked(b, 101), "otra dirección no se ve afectada");
        assert!(!t.locked(a, 100 + 31), "el bloqueo acaba");
        t.forget(a);
        assert!(!t.locked(a, 101));
        // Fallos de hace horas no cuentan.
        for _ in 0..4 {
            t.fail(b, 100);
        }
        t.fail(b, 100 + 3600);
        assert!(!t.locked(b, 100 + 3601));
        // Una red IPv6 /64 es una sola dirección.
        let (x, y): (IpAddr, IpAddr) = (
            "2001:db8:1:2::1".parse().unwrap(),
            "2001:db8:1:2:ffff::9".parse().unwrap(),
        );
        for _ in 0..5 {
            t.fail(x, 100);
        }
        assert!(t.locked(y, 101));
        // Con la tabla llena de direcciones recientes, las nuevas se rechazan.
        let mut full = Throttles::default();
        for i in 0..MAX_THROTTLED as u32 {
            full.fail(IpAddr::from(Ipv4Addr::from(i + 1)), 100);
        }
        assert!(full.locked("200.0.0.1".parse().unwrap(), 101));
        assert!(
            !full.locked("200.0.0.1".parse().unwrap(), 100 + 1000),
            "caducadas, se limpian"
        );
    }

    #[test]
    fn la_web_se_sirve_con_csp_estricta() {
        run(async {
            let t = tempfile::tempdir().unwrap();
            let (_state, port) = start(t.path()).await;
            let page = http(port, "GET", "/", "", "").await;
            assert!(page.starts_with("http/1.1 200"), "{page}");
            assert!(
                page.contains("content-security-policy: default-src 'none'; script-src 'self'")
            );
            assert!(page.contains("src=\"/app.js\""));
            // Ningún script en línea: la CSP no los dejaría ejecutarse.
            assert!(!page.contains("<script>") && !page.contains("onclick"));
            assert!(
                page.contains("lang=\"en\"") && !page.contains("{{"),
                "{page}"
            );
            let js = http(port, "GET", "/app.js", "", "").await;
            assert!(js.contains("content-type: text/javascript"), "{js}");
            assert!(js.contains("x-content-type-options: nosniff"));
            assert!(!js.contains("innerhtml"), "la web no debe usar innerHTML");
            assert!(
                http(port, "GET", "/app.css", "", "")
                    .await
                    .contains("content-type: text/css")
            );
            for (path, kind) in [
                ("/logo.svg", "image/svg+xml"),
                ("/manifest.webmanifest", "application/manifest+json"),
                ("/icon-180.png", "image/png"),
                ("/icon-512.png", "image/png"),
                ("/fonts/Inter-Regular.woff2", "font/woff2"),
            ] {
                let res = http(port, "GET", path, "", "").await;
                assert!(res.contains(&format!("content-type: {kind}")), "{path}");
                assert!(res.contains("x-content-type-options: nosniff"), "{path}");
            }
            // El hueco del mensaje se rellena, no se deja a la vista.
            let login = http(port, "GET", "/login", "", "").await;
            assert!(!login.contains("{{msg}}"));
        });
    }

    #[test]
    fn logout_ajeno_no_hace_nada() {
        run(async {
            let t = tempfile::tempdir().unwrap();
            let (state, port) = start(t.path()).await;
            let cookie = cookie(&state, port).await;
            let evil = format!("{cookie}Origin: http://evil.example\r\n");
            let res = http(port, "POST", "/logout", &evil, "").await;
            assert!(res.starts_with("http/1.1 403"), "{res}");
            let ok = http(port, "GET", "/api/devices", &cookie, "").await;
            assert!(
                ok.starts_with("http/1.1 200"),
                "la sesión debía seguir viva: {ok}"
            );
            let own = format!("{cookie}Origin: https://127.0.0.1:{port}\r\n");
            let res = http(port, "POST", "/logout", &own, "").await;
            assert!(res.starts_with("http/1.1 303"), "{res}");
        });
    }

    #[test]
    fn cabeceras_lentas_se_cortan() {
        run(async {
            let t = tempfile::tempdir().unwrap();
            let (_state, port) = start(t.path()).await;
            let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
            s.write_all(b"GET / HTTP/1.1\r\n").await.unwrap(); // y no termina las cabeceras
            let mut out = Vec::new();
            timeout(Duration::from_secs(3), s.read_to_end(&mut out))
                .await
                .expect("la conexión debía cortarse")
                .ok();
        });
    }

    #[test]
    fn devices_cuenta_y_files_lista() {
        run(async {
            let t = tempfile::tempdir().unwrap();
            let (state, port) = start(t.path()).await;
            let cookie = cookie(&state, port).await;
            let token = pair(&state, "mac").await;
            let mut c = ws(port, Some(&token)).await.unwrap();
            hello(&mut c, "h1").await;
            expect_need_index(&mut c).await;
            say(&mut c, &index("Música/canción.mp3")).await;
            until(&state, |h| h.devices.contains_key("mac")).await;
            let devices = http(port, "GET", "/api/devices", &cookie, "").await;
            assert!(devices.contains(r#""shares":{"docs":1}"#), "{devices}");
            assert!(
                !devices.contains("canción"),
                "la lista de archivos va aparte"
            );
            assert!(devices.contains("cache-control: no-store"));
            let files = http(port, "GET", "/api/files/mac", &cookie, "").await;
            assert!(files.contains("canción.mp3"), "{files}");
            assert!(
                http(port, "GET", "/api/files/otro", &cookie, "")
                    .await
                    .starts_with("http/1.1 404")
            );
            assert!(
                http(port, "GET", "/api/files/mac", "", "")
                    .await
                    .starts_with("http/1.1 401")
            );
        });
    }

    #[test]
    fn estado_del_monitor() {
        run(async {
            let t = tempfile::tempdir().unwrap();
            let (state, port) = start(t.path()).await;
            let cookie = cookie(&state, port).await;
            let token = pair(&state, "mac").await;
            let mut c = ws(port, Some(&token)).await.unwrap();
            hello(&mut c, "h1").await;
            expect_need_index(&mut c).await;
            say(&mut c, &index("a.txt")).await;
            until(&state, |h| h.devices.contains_key("mac")).await;
            let res = http(port, "GET", "/api/status", &cookie, "").await;
            assert!(res.contains(r#""on_hub":true"#), "{res}");
            assert!(res.contains(r#""state":"old""#), "{res}");
            drop(c);
            until(&state, |h| h.conns.is_empty()).await;

            let mut c = ws(port, Some(&token)).await.unwrap();
            let info = AgentInfo {
                version: "x".repeat(500),
                os: "li\u{1b}nux".into(),
                arch: "arm".into(),
            };
            say(
                &mut c,
                &AgentMsg::Hello {
                    hash: "h1".into(),
                    inbox: false,
                    direct: false,
                    proto: 0,
                    info: Some(info),
                },
            )
            .await;
            until(&state, |h| h.conns.contains_key("mac")).await;
            {
                let hub = state.lock().await;
                let info = hub.conns["mac"].info.as_ref().unwrap();
                assert_eq!(info.version.len(), MAX_TEXT);
                assert_eq!(info.os, "linux");
                let seen: Vec<bool> = hub.history["mac"].iter().map(|h| h.1).collect();
                assert_eq!(seen, [true, false, true]);
            }
            let res = http(port, "GET", "/api/status", &cookie, "").await;
            assert!(res.contains(r#""state":"online""#), "{res}");
            // Desconectar deja `last_seen` en disco, no solo al cambiar el índice.
            let saved = t.path().join("devices/mac.json");
            let mut old: Device = serde_json::from_slice(&std::fs::read(&saved).unwrap()).unwrap();
            old.last_seen = 1;
            save(&t.path().join("devices"), "mac", &old).unwrap();
            drop(c);
            until(&state, |h| h.conns.is_empty()).await;
            timeout(Duration::from_secs(5), async {
                loop {
                    let d: Device =
                        serde_json::from_slice(&std::fs::read(&saved).unwrap()).unwrap();
                    if d.last_seen > 1 {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("no ha guardado last_seen");
            let res = http(port, "GET", "/api/status", &cookie, "").await;
            assert!(res.contains(r#""state":"off""#), "{res}");
            assert!(
                http(port, "GET", "/api/status", "", "")
                    .await
                    .starts_with("http/1.1 401")
            );
        });
    }

    #[test]
    fn una_direccion_no_llena_el_hub() {
        run(async {
            let t = tempfile::tempdir().unwrap();
            let (_state, port) = start(t.path()).await;
            let mut held = Vec::new();
            for _ in 0..MAX_CONNS_PER_IP {
                held.push(TcpStream::connect(("127.0.0.1", port)).await.unwrap());
            }
            // La siguiente (el sistema las entrega en orden, así que las anteriores ya cuentan) se acepta en el sistema pero el hub la cierra sin atenderla.
            let mut extra = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
            extra
                .write_all(b"GET / HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
                .await
                .ok();
            let mut out = Vec::new();
            let _ = timeout(Duration::from_secs(2), extra.read_to_end(&mut out)).await;
            assert!(out.is_empty(), "no debía contestar");
            drop(held);
            // El hueco vuelve en cuanto el hub ve los cierres.
            timeout(Duration::from_secs(5), async {
                while !http(port, "GET", "/", "", "")
                    .await
                    .starts_with("http/1.1 200")
                {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .expect("no volvió a atender");
        });
    }

    #[test]
    fn reconoce_las_ips_de_tailscale() {
        assert!(is_tailscale("100.101.102.103".parse().unwrap()));
        assert!(is_tailscale("100.64.0.1".parse().unwrap()));
        for no in ["100.63.0.1", "100.128.0.1", "192.168.1.5", "10.0.0.1"] {
            assert!(!is_tailscale(no.parse().unwrap()), "{no}");
        }
    }
}

#[cfg(test)]
mod same_machine_tests {
    #[test]
    fn solo_el_propio_equipo_se_une_sin_contrasena() {
        for own in ["127.0.0.1", "::1", "::ffff:127.0.0.1"] {
            assert!(super::same_machine(own.parse().unwrap()), "{own}");
        }
        assert!(!super::same_machine("203.0.113.7".parse().unwrap()));
        // La IP de este equipo en la red local también es este equipo.
        for ip in rede_core::config::local_ipv4s() {
            assert!(super::same_machine(ip.into()), "{ip}");
        }
    }
}
