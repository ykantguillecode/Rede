//! Hub: acepta el WebSocket de cada agente, recuerda qué comparte y sabe quién está conectado.

mod download;

use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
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
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::net::TcpListener;
use tokio::sync::{Mutex, Semaphore, mpsc, watch};
use tokio::time::{Instant, timeout};

const DEAD_AFTER: Duration = Duration::from_secs(35);
const MAX_MESSAGE: usize = 32 << 20;

#[derive(Serialize, Deserialize, Clone)]
struct Device {
    hash: String,
    last_seen: u64,
    shares: Shares,
}

struct Conn {
    id: u64,
    /// Por aquí se le mandarán órdenes al agente. Soltarlo cierra su conexión.
    orders: mpsc::Sender<HubMsg>,
}

struct Hub {
    devices: BTreeMap<String, Device>,
    /// Quién está conectado ahora mismo. Solo en memoria.
    conns: HashMap<String, Conn>,
    next_id: u64,
    dir: PathBuf,
    /// Descargas pedidas a un agente que todavía no ha empezado a subirlas, por `req_id`.
    pending: HashMap<String, download::Pending>,
    slots: Arc<Semaphore>,
}

type Shared = Arc<Mutex<Hub>>;

fn load(dir: PathBuf) -> io::Result<Shared> {
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)?;
    let mut devices = BTreeMap::new();
    for entry in std::fs::read_dir(&dir)? {
        let path = entry?.path();
        let name = path.file_stem().and_then(|n| n.to_str()).unwrap_or("");
        if path.extension().is_none_or(|e| e != "json") || validate_name(name).is_err() {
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
        dir,
        pending: HashMap::new(),
        slots: Arc::new(Semaphore::new(download::MAX_DOWNLOADS)),
    })))
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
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

async fn read_hello(ws: &mut WebSocket) -> Option<(String, String)> {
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
        AgentMsg::Hello { name, hash } if validate_name(&name).is_ok() && hash.len() <= 64 => {
            Some((name, hash))
        }
        _ => None,
    }
}

async fn conn(state: Shared, mut ws: WebSocket) {
    let Some((name, hash)) = read_hello(&mut ws).await else {
        return;
    };
    let (tx, mut orders) = mpsc::channel(16);
    let (id, mut need) = {
        let mut hub = state.lock().await;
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
                        reason: "el hub cerró la conexión (se ha parado, u otro equipo usa este nombre)".into(),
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
                    continue; // otra conexión nos ha sustituido; su índice es el bueno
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

async fn agent_ws(
    State(state): State<Shared>,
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
        .on_upgrade(move |ws| conn(state, ws))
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
    Router::new()
        .route("/api/agent", get(agent_ws))
        .route("/api/devices", get(devices))
        .route("/dl/{device}/{share}/{*path}", get(download::download))
        .route("/upload/{req_id}", post(download::upload))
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
    // Fijo en loopback hasta que exista auth (fase 4).
    let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], port))).await?;
    println!("hub escuchando en http://127.0.0.1:{port} (Ctrl-C para parar)");
    serve_on(listener, home.join("devices"), async {
        let _ = tokio::signal::ctrl_c().await;
    })
    .await
}

pub async fn serve_on(
    listener: TcpListener,
    dir: PathBuf,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> io::Result<()> {
    let port = listener.local_addr()?.port();
    let state = load(dir)?;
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
    tokio::select! {
        r = async { server.await } => r?,
        _ = cut => {}
    }
    // axum no espera a los WebSockets: soltar sus `orders` hace que cada uno se despida.
    state.lock().await.conns.clear();
    tokio::time::sleep(Duration::from_millis(200)).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    use tokio_tungstenite::tungstenite::{Error as WsError, Message as Msg};
    use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};

    type Client = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

    fn run(f: impl Future<Output = ()>) {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            timeout(Duration::from_secs(20), f)
                .await
                .expect("test colgado")
        });
    }

    async fn start(dir: &Path) -> (Shared, u16) {
        let state = load(dir.to_owned()).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let app = router(state.clone(), port);
        tokio::spawn(async move { axum::serve(listener, app).await });
        (state, port)
    }

    async fn connect(port: u16, name: &str, hash: &str) -> Client {
        let (mut ws, _) = connect_async(format!("ws://127.0.0.1:{port}/api/agent"))
            .await
            .unwrap();
        say(
            &mut ws,
            &AgentMsg::Hello {
                name: name.into(),
                hash: hash.into(),
            },
        )
        .await;
        ws
    }

    async fn say(ws: &mut Client, msg: &AgentMsg) {
        ws.send(Msg::text(serde_json::to_string(msg).unwrap()))
            .await
            .unwrap();
    }

    fn index(path: &str) -> AgentMsg {
        let file = rede_core::protocol::FileEntry {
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
            let mut ws = connect(port, "mac", "h1").await;
            expect_need_index(&mut ws).await;
            say(&mut ws, &index("a.txt")).await;
            until(&state, |h| h.devices.contains_key("mac")).await;
            assert!(t.path().join("mac.json").exists());
            drop(ws);
            until(&state, |h| h.conns.is_empty()).await;

            // Misma huella: lo primero que llega es la respuesta al ping, no un need_index.
            let mut ws = connect(port, "mac", "h1").await;
            ws.send(Msg::Ping("x".into())).await.unwrap();
            assert_eq!(ws.next().await.unwrap().unwrap(), Msg::Pong("x".into()));
            // Huella nueva en un latido: ahora sí lo pide.
            say(&mut ws, &AgentMsg::Beat { hash: "h2".into() }).await;
            expect_need_index(&mut ws).await;
        });
    }

    #[test]
    fn rechaza_origin_y_host_ajeno() {
        run(async {
            let t = tempfile::tempdir().unwrap();
            let (_state, port) = start(t.path()).await;
            for (name, value) in [("origin", "http://evil.example"), ("host", "evil.example")] {
                let mut req = format!("ws://127.0.0.1:{port}/api/agent")
                    .into_client_request()
                    .unwrap();
                req.headers_mut().insert(name, value.parse().unwrap());
                match connect_async(req).await {
                    Err(WsError::Http(res)) => assert_eq!(res.status(), 403, "{name}"),
                    other => panic!("{name}: {other:?}"),
                }
            }
        });
    }

    #[test]
    fn rechaza_nombres_y_rutas_malas() {
        run(async {
            let t = tempfile::tempdir().unwrap();
            let dir = t.path().join("devices");
            let (state, port) = start(&dir).await;

            let mut ws = connect(port, "../mac", "h1").await;
            assert!(!matches!(ws.next().await, Some(Ok(Msg::Text(_)))));
            let mut ws = connect(port, "mac", "h1").await;
            expect_need_index(&mut ws).await;
            say(&mut ws, &index("../x")).await;
            assert!(!matches!(ws.next().await, Some(Ok(Msg::Text(_)))));

            until(&state, |h| h.conns.is_empty()).await;
            assert!(state.lock().await.devices.is_empty());
            assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
            assert_eq!(std::fs::read_dir(t.path()).unwrap().count(), 1);
        });
    }

    #[test]
    fn la_conexion_nueva_sustituye_a_la_vieja() {
        run(async {
            let t = tempfile::tempdir().unwrap();
            let (state, port) = start(t.path()).await;
            let mut old = connect(port, "mac", "h1").await;
            expect_need_index(&mut old).await;
            let mut new = connect(port, "mac", "h1").await;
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
            let mut ws = connect(port, "mac", "h1").await;
            expect_need_index(&mut ws).await;
            stop.send(()).unwrap();
            assert!(matches!(ws.next().await, Some(Ok(Msg::Close(_)))));
            timeout(Duration::from_secs(2), server)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
        });
    }

    #[test]
    fn tras_reiniciar_se_acuerda() {
        run(async {
            let t = tempfile::tempdir().unwrap();
            let device = Device {
                hash: "h1".into(),
                last_seen: 1,
                shares: Shares::new(),
            };
            save(t.path(), "mac", &device).unwrap();
            std::fs::write(t.path().join("roto.json"), "{a medias").unwrap();
            let state = load(t.path().to_owned()).unwrap();
            let Json(list) = devices(State(state)).await;
            assert_eq!(list.len(), 1);
            assert!(list[0].name == "mac" && !list[0].online);
        });
    }
}
