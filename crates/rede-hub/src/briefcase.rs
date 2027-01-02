//! Maletines, vistos desde el hub: un tubo entre quien actualiza y el otro equipo. La petición de
//! uno es la respuesta que recoge el otro y al revés. Aquí no se mira ni se guarda nada.

use crate::download::AGENT_WAIT;
use crate::{AgentName, Shared};
use axum::body::{Body, Bytes};
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use futures_util::{StreamExt, stream};
use rede_core::auth::{hex, random_bytes};
use rede_core::protocol::{HubMsg, SEND_HEADER};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use tokio::time::{Instant, sleep, timeout};

/// A la vez.
pub(crate) const MAX_TUNNELS: usize = 4;
/// Desde qué versión del protocolo se entiende `Briefcase`.
const SINCE: u16 = 7;
const STALL: Duration = Duration::from_secs(60);
// shortcut: mirar una carpeta enorme (se calculan todas las huellas) no puede pasar de aquí.
const THINKING: Duration = Duration::from_secs(1800);

pub(crate) struct Tunnel {
    /// El equipo al que se pide. Solo él puede recoger y contestar.
    pub device: String,
    pub conn_id: u64,
    /// La petición, hasta que la recoge (una sola vez).
    body: Option<Body>,
    reply: oneshot::Sender<Response>,
    /// Cuándo pasó el último dato de la petición: `THINKING` cuenta desde ahí.
    last: Arc<Mutex<Instant>>,
}

/// Un cuerpo que no se puede quedar callado para siempre.
fn pumped(body: Body, last: Arc<Mutex<Instant>>) -> (Body, impl Future<Output = ()>) {
    let (tx, rx) = mpsc::channel::<Result<Bytes, axum::Error>>(4);
    let chunks = stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    });
    let pump = async move {
        let mut data = body.into_data_stream();
        loop {
            let item = match timeout(STALL, data.next()).await {
                Ok(Some(item)) => item,
                Ok(None) => break,
                Err(e) => Err(axum::Error::new(e)),
            };
            let failed = item.is_err();
            *last.lock().unwrap_or_else(PoisonError::into_inner) = Instant::now();
            if !matches!(timeout(STALL, tx.send(item)).await, Ok(Ok(()))) || failed {
                break;
            }
        }
    };
    (Body::from_stream(chunks), pump)
}

/// Quien actualiza: la sesión dice que el dueño lo autoriza y el pase, qué equipo es.
pub(crate) async fn open(
    State(state): State<Shared>,
    AgentName(from, _): AgentName,
    Path(device): Path<String>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    if !headers.contains_key(SEND_HEADER) || headers.contains_key(header::ORIGIN) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Some(req_id) = random_bytes::<16>().ok().map(|b| hex(&b)) else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let (reply, mut answer) = oneshot::channel();
    let _slot = {
        let mut hub = state.lock().await;
        hub.tunnels.retain(|_, t| !t.reply.is_closed());
        let Some((orders, conn_id, proto)) = hub
            .conns
            .get(&device)
            .map(|c| (c.orders.clone(), c.id, c.proto))
        else {
            return if hub.devices.contains_key(&device) {
                StatusCode::SERVICE_UNAVAILABLE.into_response()
            } else {
                StatusCode::NOT_FOUND.into_response()
            };
        };
        if proto < SINCE {
            return StatusCode::NOT_IMPLEMENTED.into_response();
        }
        let Ok(slot) = hub.tunnel_slots.clone().try_acquire_owned() else {
            return StatusCode::TOO_MANY_REQUESTS.into_response();
        };
        let tunnel = Tunnel {
            device,
            conn_id,
            body: Some(body),
            reply,
            last: Arc::new(Mutex::new(Instant::now())),
        };
        hub.tunnels.insert(req_id.clone(), tunnel);
        let order = HubMsg::Briefcase {
            req_id: req_id.clone(),
            from,
        };
        if orders.try_send(order).is_err() {
            hub.tunnels.remove(&req_id);
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
        slot
    };
    let mut first = true;
    loop {
        tokio::select! {
            got = &mut answer => {
                // Cerrado: se cortó la conexión o se olvidó el equipo.
                return got.unwrap_or_else(|_| StatusCode::BAD_GATEWAY.into_response());
            }
            () = sleep(if first { AGENT_WAIT } else { Duration::from_secs(1) }) => {}
        }
        first = false;
        let mut hub = state.lock().await;
        let late = |t: &Tunnel| {
            let last = *t.last.lock().unwrap_or_else(PoisonError::into_inner);
            t.body.is_some() || last.elapsed() > THINKING
        };
        if hub.tunnels.get(&req_id).is_some_and(late) {
            hub.tunnels.remove(&req_id);
            return StatusCode::GATEWAY_TIMEOUT.into_response();
        }
    }
}

/// El otro equipo recoge la petición.
pub(crate) async fn take(
    State(state): State<Shared>,
    AgentName(name, _): AgentName,
    Path(req_id): Path<String>,
    headers: HeaderMap,
) -> Response {
    if headers.contains_key(header::ORIGIN) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let body = {
        let mut hub = state.lock().await;
        let tunnel = hub.tunnels.get_mut(&req_id).filter(|t| t.device == name);
        tunnel.and_then(|t| Some((t.body.take()?, t.last.clone())))
    };
    let Some((body, last)) = body else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let (body, pump) = pumped(body, last);
    tokio::spawn(pump);
    Response::new(body)
}

/// Y la contesta.
pub(crate) async fn answer(
    State(state): State<Shared>,
    AgentName(name, _): AgentName,
    Path(req_id): Path<String>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    if headers.contains_key(header::ORIGIN) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let tunnel = {
        let mut hub = state.lock().await;
        // Si el pedido era de otro equipo, no se toca.
        if hub.tunnels.get(&req_id).is_none_or(|t| t.device != name) {
            return StatusCode::NOT_FOUND.into_response();
        }
        hub.tunnels.remove(&req_id)
    };
    let Some(tunnel) = tunnel else {
        return StatusCode::GONE.into_response();
    };
    let (body, pump) = pumped(body, tunnel.last);
    if tunnel.reply.send(Response::new(body)).is_err() {
        return StatusCode::GONE.into_response();
    }
    pump.await;
    StatusCode::NO_CONTENT.into_response()
}
