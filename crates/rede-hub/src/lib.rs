//! Hub: acepta el WebSocket de cada agente, recuerda qué comparte y sabe quién está conectado.
//! Nadie entra sin pase: los agentes con el suyo, la web con contraseña y cookie.

pub mod auth;
mod download;

use auth::{AuthFile, now};
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::{DefaultBodyLimit, FromRequestParts, Request, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Form, Json, Router};
use rede_core::auth::{from_hex32, random_hex32, same, sha256};
use rede_core::config::{self, validate_name, write_atomic};
use rede_core::path::rel_ok;
use rede_core::protocol::{AgentMsg, HubMsg, Shares};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::{Mutex, Semaphore, mpsc, watch};
use tokio::time::{Instant, timeout};

const DEAD_AFTER: Duration = Duration::from_secs(35);
const MAX_MESSAGE: usize = 32 << 20;
const SESSION_LIFE: u64 = 7 * 24 * 3600;
const COOKIE: &str = "rede_session";

#[derive(Serialize, Deserialize, Clone)]
struct Device {
    hash: String,
    last_seen: u64,
    shares: Shares,
}

struct Conn {
    id: u64,
    /// Por aquí se le mandan órdenes al agente. Soltarlo cierra su conexión.
    orders: mpsc::Sender<HubMsg>,
}

#[derive(Default)]
struct Throttle {
    failures: u32,
    last_failure: u64,
    locked_until: u64,
}

struct Hub {
    devices: BTreeMap<String, Device>,
    /// Quién está conectado ahora mismo. Solo en memoria.
    conns: HashMap<String, Conn>,
    next_id: u64,
    home: PathBuf,
    dir: PathBuf,
    /// Descargas pedidas a un agente que todavía no ha empezado a subirlas, por `req_id`.
    pending: HashMap<String, download::Pending>,
    slots: Arc<Semaphore>,
    /// Lo último leído de `hub-auth.json`.
    auth: AuthFile,
    /// Huella del pase de cada equipo emparejado.
    tokens: Vec<(String, [u8; 32])>,
    /// Sesiones de la web: huella de la cookie -> cuándo caduca. Se pierden al reiniciar.
    sessions: HashMap<[u8; 32], u64>,
    /// Que dos recargas de `hub-auth.json` no se solapen y una lectura vieja no pise a una nueva.
    refresh_gate: Arc<Mutex<()>>,
    /// Fuera del cerrojo principal: mientras se comprueba una contraseña, los logins van de uno en uno.
    throttle: Arc<Mutex<Throttle>>,
}

type Shared = Arc<Mutex<Hub>>;

fn tokens_of(auth: &AuthFile) -> Vec<(String, [u8; 32])> {
    auth.devices
        .iter()
        .filter_map(|(n, d)| Some((n.clone(), from_hex32(&d.token_sha256)?)))
        .collect()
}

fn load(home: PathBuf) -> io::Result<Shared> {
    let dir = home.join("devices");
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)?;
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
            Err(e) => eprintln!("aviso: ignoro {}: {e}", path.display()),
        }
    }
    Ok(Arc::new(Mutex::new(Hub {
        devices,
        conns: HashMap::new(),
        next_id: 0,
        home,
        dir,
        pending: HashMap::new(),
        slots: Arc::new(Semaphore::new(download::MAX_DOWNLOADS)),
        tokens: tokens_of(&auth),
        auth,
        sessions: HashMap::new(),
        refresh_gate: Arc::default(),
        throttle: Arc::default(),
    })))
}

/// Aplica un cambio de `hub-auth.json`: lo que se ha olvidado, se corta en el acto.
fn apply(hub: &mut Hub, new: AuthFile) {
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
        hub.devices.remove(name);
        let _ = std::fs::remove_file(hub.dir.join(format!("{name}.json")));
    }
    if hub.auth.password != new.password {
        hub.sessions.clear();
    }
    hub.tokens = tokens_of(&new);
    hub.auth = new;
}

async fn refresh(state: &Shared) {
    let (home, gate) = {
        let hub = state.lock().await;
        (hub.home.clone(), hub.refresh_gate.clone())
    };
    let _in_turn = gate.lock().await;
    match tokio::task::spawn_blocking(move || auth::read(&home)).await {
        Ok(Ok(new)) => {
            let mut hub = state.lock().await;
            if hub.auth != new {
                apply(&mut hub, new);
            }
        }
        Ok(Err(e)) => eprintln!("no puedo leer hub-auth.json: {e}"),
        Err(e) => eprintln!("falló la lectura de hub-auth.json: {e}"),
    }
}

fn valid(shares: &Shares) -> bool {
    shares
        .iter()
        .all(|(name, files)| validate_name(name).is_ok() && files.iter().all(|f| rel_ok(&f.path)))
}

fn save(dir: &Path, name: &str, device: &Device) -> io::Result<()> {
    write_atomic(
        &dir.join(format!("{name}.json")),
        &serde_json::to_vec(device)?,
    )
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

async fn read_hello(ws: &mut WebSocket) -> Option<String> {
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
        AgentMsg::Hello { hash } if hash.len() <= 64 => Some(hash),
        _ => None,
    }
}

async fn conn(state: Shared, mut ws: WebSocket, name: String, token: [u8; 32]) {
    let Some(hash) = read_hello(&mut ws).await else {
        return;
    };
    let (tx, mut orders) = mpsc::channel(16);
    let (id, mut need) = {
        let mut hub = state.lock().await;
        // Se pudo olvidar este equipo (o cambiar su pase) mientras llegaba el hello.
        if !hub.tokens.iter().any(|(n, t)| *n == name && *t == token) {
            return;
        }
        let id = hub.next_id;
        hub.next_id += 1;
        // Si ya había una conexión con este nombre, esto suelta su `orders` y la cierra.
        hub.conns.insert(name.clone(), Conn { id, orders: tx });
        let need = match hub.devices.get_mut(&name) {
            Some(d) => {
                d.last_seen = now();
                d.hash != hash
            }
            None => true,
        };
        (id, need)
    };
    // La huella que ya hemos pedido, para no pedir el mismo índice en cada latido.
    let mut asked = hash;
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
                        reason: "el hub cerró la conexión (se ha parado, se ha olvidado este equipo, o otro usa este nombre)".into(),
                    };
                    send(&mut ws, Message::Close(Some(frame))).await;
                    break;
                }
            },
            _ = tokio::time::sleep_until(deadline) => break,
        };
        deadline = Instant::now() + DEAD_AFTER;
        let text = match incoming {
            Some(Ok(Message::Text(t))) => t,
            Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
            _ => break,
        };
        match serde_json::from_str::<AgentMsg>(&text) {
            Ok(AgentMsg::Beat { hash }) if hash.len() <= 64 => {
                let mut hub = state.lock().await;
                let stale = match hub.devices.get_mut(&name) {
                    Some(d) => {
                        d.last_seen = now();
                        d.hash != hash
                    }
                    None => true,
                };
                need = stale && asked != hash;
                asked = hash;
            }
            Ok(AgentMsg::Index { hash, shares }) if hash.len() <= 64 && valid(&shares) => {
                // El mutex se mantiene durante la escritura: no hay dos guardados a la vez.
                let mut hub = state.lock().await;
                if hub.conns.get(&name).is_none_or(|c| c.id != id) {
                    continue; // otra conexión nos ha sustituido (o se ha olvidado el equipo)
                }
                let device = Device {
                    hash,
                    last_seen: now(),
                    shares,
                };
                let (dir, n) = (hub.dir.clone(), name.clone());
                let saved = tokio::task::spawn_blocking(move || {
                    save(&dir, &n, &device)?;
                    Ok::<_, io::Error>(device)
                })
                .await
                .map_err(io::Error::other)
                .and_then(|r| r);
                match saved {
                    // Primero a disco y luego a memoria.
                    Ok(device) => {
                        hub.devices.insert(name.clone(), device);
                        println!("índice de {name} actualizado");
                    }
                    Err(e) => {
                        // `asked` se queda como está: con la SD llena, volver a pedirlo en cada
                        // latido sería un bucle. Se reintentará al cambiar la huella o reconectar.
                        eprintln!("no puedo guardar el índice de {name}: {e}");
                    }
                }
            }
            _ => break,
        }
    }
    let mut hub = state.lock().await;
    // Solo si seguimos siendo nosotros: una conexión vieja no debe apagar a la nueva.
    if hub.conns.get(&name).is_some_and(|c| c.id == id) {
        hub.conns.remove(&name);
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
        .on_upgrade(move |ws| conn(state, ws, name, token))
}

#[derive(Deserialize)]
struct JoinRequest {
    name: String,
    code: String,
}

/// Un equipo nuevo cambia el código de `rede invite` por su pase.
async fn join(
    State(state): State<Shared>,
    headers: HeaderMap,
    Json(req): Json<JoinRequest>,
) -> Response {
    if headers.contains_key(header::ORIGIN) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let home = state.lock().await.home.clone();
    let redeemed =
        tokio::task::spawn_blocking(move || auth::redeem(&home, &req.name, &req.code)).await;
    match redeemed {
        Ok(Ok(Ok(token))) => {
            refresh(&state).await;
            Json(serde_json::json!({ "token": token })).into_response()
        }
        Ok(Ok(Err(status))) => status.into_response(),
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
                "no hay contraseña; en el hub: rede password",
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
        (StatusCode::UNAUTHORIZED, "inicia sesión en /login").into_response()
    }
}

const LOGIN_PAGE: &str = "<!doctype html><meta charset=utf-8><title>Rede</title>\
<form method=post action=/login><p><label>Contraseña <input type=password name=password autofocus></label>\
<button>Entrar</button></form>";

async fn login_page(State(state): State<Shared>) -> Response {
    if state.lock().await.auth.password.is_none() {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "no hay contraseña; en el hub: rede password",
        )
            .into_response();
    }
    (
        [(
            header::CONTENT_SECURITY_POLICY,
            "default-src 'none'; form-action 'self'; frame-ancestors 'none'",
        )],
        Html(LOGIN_PAGE),
    )
        .into_response()
}

#[derive(Deserialize)]
struct LoginForm {
    password: String,
}

async fn login(State(state): State<Shared>, Form(form): Form<LoginForm>) -> Response {
    let (throttle, phc) = {
        let hub = state.lock().await;
        (hub.throttle.clone(), hub.auth.password.clone())
    };
    let Some(phc) = phc else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let mut throttle = throttle.lock().await;
    if throttle.locked_until > now() {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            "demasiados intentos, espera un poco",
        )
            .into_response();
    }
    let attempt = form.password;
    let ok = tokio::task::spawn_blocking(move || auth::verify(&phc, &attempt))
        .await
        .unwrap_or(false);
    if !ok {
        // Fallos de hace más de 15 minutos no cuentan: no se acumulan durante días.
        if throttle.last_failure + 900 < now() {
            throttle.failures = 0;
        }
        throttle.last_failure = now();
        throttle.failures += 1;
        if throttle.failures >= 5 {
            // 30 s, 60 s, 2 min... hasta 15 minutos.
            let wait = (30u64 << (throttle.failures - 5).min(5)).min(900);
            throttle.locked_until = now() + wait;
        }
        return StatusCode::UNAUTHORIZED.into_response();
    }
    throttle.failures = 0;
    let Ok(id) = random_hex32() else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    {
        let mut hub = state.lock().await;
        let t = now();
        hub.sessions.retain(|_, expires| *expires > t);
        hub.sessions.insert(sha256(&id), t + SESSION_LIFE);
    }
    // Sin `Secure`: el hub habla HTTP. SameSite=Strict impide que otra web use la sesión.
    let cookie =
        format!("{COOKIE}={id}; HttpOnly; SameSite=Strict; Path=/; Max-Age={SESSION_LIFE}");
    let mut res = Redirect::to("/api/devices").into_response();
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
    let gone = format!("{COOKIE}=; HttpOnly; SameSite=Strict; Path=/; Max-Age=0");
    if let Ok(value) = HeaderValue::from_str(&gone) {
        res.headers_mut().insert(header::SET_COOKIE, value);
    }
    res
}

#[derive(Serialize)]
struct DeviceView {
    name: String,
    online: bool,
    last_seen: u64,
    shares: Shares,
}

async fn devices(State(state): State<Shared>) -> Json<Vec<DeviceView>> {
    let hub = state.lock().await;
    Json(
        hub.devices
            .iter()
            .map(|(name, d)| DeviceView {
                name: name.clone(),
                online: hub.conns.contains_key(name),
                last_seen: d.last_seen,
                shares: d.shares.clone(),
            })
            .collect(),
    )
}

fn router(state: Shared, port: u16) -> Router {
    let allowed = [format!("127.0.0.1:{port}"), format!("localhost:{port}")];
    // Lo que ve el usuario va detrás de la contraseña.
    let web = Router::new()
        .route("/api/devices", get(devices))
        .route("/dl/{device}/{share}/{*path}", get(download::download))
        .route_layer(middleware::from_fn_with_state(state.clone(), require_login));
    Router::new()
        .route("/api/agent", get(agent_ws))
        .route("/upload/{req_id}", post(download::upload))
        .route("/api/join", post(join).layer(DefaultBodyLimit::max(4096)))
        .route(
            "/login",
            get(login_page)
                .post(login)
                .layer(DefaultBodyLimit::max(1024)),
        )
        .route("/logout", post(logout))
        .merge(web)
        // Contra DNS rebinding: una web maliciosa puede apuntar su dominio a 127.0.0.1,
        // pero el navegador seguirá mandando ese dominio en la cabecera Host.
        .layer(middleware::from_fn(move |req: Request, next: Next| {
            let ok = req
                .headers()
                .get(header::HOST)
                .and_then(|h| h.to_str().ok())
                .is_some_and(|h| allowed.iter().any(|a| a == h))
                // Si el navegador dice que la petición la provoca otra web, fuera.
                && req
                    .headers()
                    .get("sec-fetch-site")
                    .is_none_or(|v| v == "same-origin" || v == "none");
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

pub async fn serve(port: u16) -> io::Result<()> {
    let home = config::rede_home()?;
    drop(config::lock(&home)?); // crea la carpeta con sus permisos
    // Fijo en loopback hasta la fase 5 (escuchar en la red de casa).
    let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], port))).await?;
    println!("hub escuchando en http://127.0.0.1:{port} (Ctrl-C para parar)");
    serve_on(listener, home, async {
        let _ = tokio::signal::ctrl_c().await;
    })
    .await
}

pub async fn serve_on(
    listener: TcpListener,
    home: PathBuf,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> io::Result<()> {
    let port = listener.local_addr()?.port();
    let state = load(home)?;
    if state.lock().await.auth.password.is_none() {
        eprintln!(
            "aviso: no hay contraseña, la web no funcionará hasta que ejecutes `rede password`"
        );
    }
    // Los comandos `rede invite`, `forget`... escriben el archivo; el hub lo relee cada segundo.
    let watcher = {
        let state = state.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                refresh(&state).await;
            }
        })
    };
    let (signal, mut stopping) = watch::channel(false);
    tokio::spawn(async move {
        shutdown.await;
        let _ = signal.send(true);
    });
    let mut graceful = stopping.clone();
    let server =
        axum::serve(listener, router(state.clone(), port)).with_graceful_shutdown(async move {
            let _ = graceful.wait_for(|stop| *stop).await;
        });
    // axum espera a que acaben las respuestas en curso, y una descarga puede durar horas.
    let cut = async {
        let _ = stopping.wait_for(|stop| *stop).await;
        {
            let mut hub = state.lock().await;
            hub.conns.clear();
            hub.pending.clear();
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    };
    let result = tokio::select! {
        r = async { server.await } => r,
        _ = cut => Ok(()),
    };
    watcher.abort();
    result?;
    // axum no espera a los WebSockets: soltar sus `orders` hace que cada uno se despida.
    state.lock().await.conns.clear();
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
        let app = router(state.clone(), port);
        tokio::spawn(async move { axum::serve(listener, app).await });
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
        say(ws, &AgentMsg::Hello { hash: hash.into() }).await;
    }
}

#[cfg(test)]
mod tests {
    use super::testutil::*;
    use super::*;
    use futures_util::{SinkExt, StreamExt};
    use rede_core::protocol::FileEntry;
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
            say(&mut c, &AgentMsg::Beat { hash: "h2".into() }).await;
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
            let server = tokio::spawn(serve_on(listener, t.path().to_owned(), async {
                let _ = stopped.await;
            }));
            let code = auth::issue_code(t.path()).unwrap();
            let token = auth::redeem(t.path(), "mac", &code).unwrap().unwrap();
            tokio::time::sleep(Duration::from_millis(1200)).await; // el hub relee el archivo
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
                shares: Shares::new(),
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
            let listed = http(port, "GET", "/api/devices", &cookie, "").await;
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
            let (_state, port) = start(t.path()).await;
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
            for _ in 0..5 {
                assert!(join("mac", "AAAA-AAAA").await.starts_with("http/1.1 403"));
            }
            assert!(
                join("mac", &code).await.starts_with("http/1.1 403"),
                "el código debía estar quemado"
            );
            let code = auth::issue_code(t.path()).unwrap();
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
}
