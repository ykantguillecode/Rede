//! Bajada directa: la app pide el archivo a este equipo sin pasar por el hub. Solo lo abre el hub
//! (por su WebSocket), dura unos segundos, va por TLS con una clave que la app fija, y el pedido
//! vale una vez. Lo que se puede mandar se comprueba igual que al subirlo al hub.

use crate::upload;
use bytes::Bytes;
use http_body_util::BodyExt;
use http_body_util::combinators::UnsyncBoxBody;
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode, header};
use hyper_util::rt::{TokioIo, TokioTimer};
use rede_core::auth::{cert_pin, hex, same};
use rede_core::protocol::{AgentMsg, DIRECT_AGENT_PATH, Fetch};
use std::convert::Infallible;
use std::io;
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc};
use tokio::task::JoinSet;
use tokio::time::timeout;
use tokio_rustls::TlsAcceptor;

/// Cuánto se espera a que llegue quien tiene el pedido.
const WINDOW: Duration = Duration::from_secs(5);
/// Conexiones a la vez mientras se espera: quien no traiga el pedido no lo gasta.
const MAX_CONNS: usize = 8;
/// Sin que salga un trozo durante este tiempo, la bajada se corta y suelta su plaza.
const STALL: Duration = Duration::from_secs(30);

/// Clave y certificado de este proceso: la app solo se fía de la huella que le da el hub.
fn identity() -> Option<&'static (TlsAcceptor, [u8; 32])> {
    static IDENTITY: OnceLock<Option<(TlsAcceptor, [u8; 32])>> = OnceLock::new();
    IDENTITY
        .get_or_init(|| {
            let cert = rcgen::generate_simple_self_signed(vec!["rede".to_owned()]).ok()?;
            let der = cert.cert.der().clone();
            let pin = cert_pin(&der).ok()?;
            let key = rustls::pki_types::PrivatePkcs8KeyDer::from(cert.signing_key.serialize_der());
            let config = rustls::ServerConfig::builder_with_provider(crate::tls::provider())
                .with_safe_default_protocol_versions()
                .ok()?
                .with_no_client_auth()
                .with_single_cert(vec![der], key.into())
                .ok()?;
            Some((TlsAcceptor::from(Arc::new(config)), pin))
        })
        .as_ref()
}

struct Order {
    home: PathBuf,
    user_home: PathBuf,
    fetch: Fetch,
    path: String,
    taken: AtomicBool,
    /// Las plazas de subida del agente; la de esta bajada se guarda hasta que acaba.
    uploads: Arc<Semaphore>,
    slot: Mutex<Option<OwnedSemaphorePermit>>,
    /// Trozos que han salido.
    moved: Arc<AtomicU64>,
}

/// Abre un puerto en `ip` (la que se usa para hablar con el hub), lo cuenta y sirve el archivo a
/// quien traiga el pedido. Ofrecer no gasta plaza de subida (la app puede no llegar hasta aquí), pero
/// sí una de `offer`. Sin ella o sin puerto se contesta con el puerto 0: que vaya por el hub.
pub(crate) async fn run(
    ip: Option<IpAddr>,
    home: PathBuf,
    user_home: PathBuf,
    fetch: Fetch,
    offer: Option<OwnedSemaphorePermit>,
    uploads: Arc<Semaphore>,
    replies: mpsc::Sender<AgentMsg>,
) {
    let req_id = fetch.req_id.clone();
    let listener = match (ip, &offer, identity()) {
        (Some(ip), Some(_), Some(_)) => TcpListener::bind((ip, 0)).await.ok(),
        _ => None,
    };
    let port = listener
        .as_ref()
        .and_then(|l| l.local_addr().ok())
        .map_or(0, |a| a.port());
    let pin = identity().map_or_else(String::new, |(_, pin)| hex(pin));
    let _ = replies.send(AgentMsg::Direct { req_id, port, pin }).await;
    let (Some(listener), Some((acceptor, _))) = (listener, identity()) else {
        return;
    };
    let order = Arc::new(Order {
        path: format!("{DIRECT_AGENT_PATH}/{}", fetch.req_id),
        home,
        user_home,
        fetch,
        taken: AtomicBool::new(false),
        uploads,
        slot: Mutex::new(None),
        moved: Arc::default(),
    });
    let mut connections = JoinSet::new();
    let deadline = tokio::time::sleep(WINDOW);
    tokio::pin!(deadline);
    let mut expired = false;
    loop {
        tokio::select! {
            accepted = listener.accept(), if !expired && connections.len() < MAX_CONNS => {
                if let Ok((tcp, _)) = accepted {
                    connections.spawn(serve(tcp, acceptor.clone(), order.clone()));
                }
            }
            Some(served) = connections.join_next() => {
                if served.unwrap_or(false) {
                    break;
                }
            }
            _ = &mut deadline, if !expired => {
                expired = true;
                // Si ya lo están bajando, se le deja acabar.
                if !order.taken.load(SeqCst) {
                    break;
                }
            }
        }
        if expired && connections.is_empty() {
            break;
        }
    }
    drop(offer);
}

/// `true`: esta conexión traía el pedido y ya se le ha contestado.
async fn serve(tcp: TcpStream, acceptor: TlsAcceptor, order: Arc<Order>) -> bool {
    let _ = tcp.set_nodelay(true);
    let Ok(Ok(tls)) = timeout(WINDOW, acceptor.accept(tcp)).await else {
        return false;
    };
    let mine = Arc::new(AtomicBool::new(false));
    let flag = mine.clone();
    let moved = order.moved.clone();
    let service = service_fn(move |request| {
        let (order, mine) = (order.clone(), flag.clone());
        async move { Ok::<_, Infallible>(answer(request, order, &mine).await) }
    });
    let connection = http1::Builder::new()
        .timer(TokioTimer::new())
        .header_read_timeout(WINDOW)
        .keep_alive(false)
        .serve_connection(TokioIo::new(tls), service);
    while_moving(connection, &moved, STALL).await;
    mine.load(SeqCst)
}

/// Espera a `work`, pero lo abandona si `moved` no cambia en `stall`.
async fn while_moving(work: impl Future, moved: &AtomicU64, stall: Duration) {
    tokio::pin!(work);
    let mut seen = moved.load(SeqCst);
    while timeout(stall, &mut work).await.is_err() {
        let now = moved.load(SeqCst);
        if now == seen {
            return;
        }
        seen = now;
    }
}

type Body = UnsyncBoxBody<Bytes, io::Error>;

async fn answer(
    request: Request<Incoming>,
    order: Arc<Order>,
    mine: &AtomicBool,
) -> Response<Body> {
    let nothing = |status| {
        let mut response = Response::new(upload::body_of(None, Arc::new(|| false)));
        *response.status_mut() = status;
        response
    };
    if request.method() != Method::GET
        || !same(request.uri().path().as_bytes(), order.path.as_bytes())
        || order.taken.swap(true, SeqCst)
    {
        return nothing(StatusCode::NOT_FOUND);
    }
    mine.store(true, SeqCst);
    let Ok(slot) = order.uploads.clone().try_acquire_owned() else {
        return nothing(StatusCode::SERVICE_UNAVAILABLE);
    };
    if let Ok(mut held) = order.slot.lock() {
        *held = Some(slot);
    }
    let text = |name| {
        request
            .headers()
            .get(name)
            .and_then(|v: &header::HeaderValue| v.to_str().ok())
            .filter(|v| v.len() <= 100)
            .map(str::to_owned)
    };
    let mut fetch = order.fetch.clone();
    fetch.if_range = text(header::IF_RANGE);
    fetch.range = text(header::RANGE)
        .filter(|_| fetch.if_range.is_some() || !request.headers().contains_key(header::IF_RANGE));
    let (home, user_home) = (order.home.clone(), order.user_home.clone());
    let Ok((ready, still_shared, hash)) = tokio::task::spawn_blocking(move || {
        let (mut ready, still_shared) = upload::ready(home, user_home, &fetch);
        let hash = upload::hashed(&mut ready, &still_shared);
        (ready, still_shared, hash)
    })
    .await
    else {
        return nothing(StatusCode::INTERNAL_SERVER_ERROR);
    };
    let length = ready.file.as_ref().map_or(0, |(_, len)| *len);
    let mut response = Response::builder()
        .status(ready.status)
        .header(header::CONTENT_LENGTH, length);
    if let Some(tag) = &ready.etag {
        response = response.header(header::ETAG, tag);
    }
    if let Some(range) = &ready.content_range {
        response = response.header(header::CONTENT_RANGE, range);
    }
    if let Some(hash) = &hash {
        response = response.header(rede_core::protocol::HASH_HEADER, hash);
    }
    let moved = order.moved.clone();
    let body = upload::body_of(ready.file, still_shared).map_frame(move |frame| {
        moved.fetch_add(1, SeqCst);
        frame
    });
    response
        .body(body.boxed_unsync())
        .unwrap_or_else(|_| nothing(StatusCode::INTERNAL_SERVER_ERROR))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lo_que_no_avanza_se_abandona() {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let moved = AtomicU64::new(0);
                let stall = Duration::from_millis(20);
                let stuck = while_moving(std::future::pending::<()>(), &moved, stall);
                timeout(Duration::from_secs(5), stuck).await.unwrap();
            });
    }
}
