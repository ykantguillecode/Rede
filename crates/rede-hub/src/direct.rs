//! Presenta a la app con el agente que tiene el archivo, para que lo baje sin pasar por el hub. El
//! hub dice dónde está (la IP desde la que ve al agente, nunca una que este cuente), qué clave
//! tiene y con qué pedido entrar.

use crate::{Shared, send};
use axum::Json;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use rede_core::auth::{from_hex32, hex, random_bytes};
use rede_core::config::{validate_name, validate_share_name};
use rede_core::path::rel_ok;
use rede_core::protocol::{Fetch, HubMsg, Push, SEND_HEADER};
use rede_core::protocol::{HASH_TAIL, OFFSET_HEADER, TOTAL_HEADER};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::sync::oneshot;
use tokio::time::timeout;

/// Solo para las pruebas, donde todo está en el mismo equipo.
#[doc(hidden)]
pub static ON_LOOPBACK: AtomicBool = AtomicBool::new(false);

const WAIT: Duration = Duration::from_secs(2);

pub(crate) struct Pending {
    pub(crate) device: String,
    pub(crate) conn_id: u64,
    /// (puerto, huella); puerto 0: no puede.
    pub(crate) reply: oneshot::Sender<(u16, String)>,
}

/// Cualquier «no» es un 404: quien pregunta baja por el hub como siempre.
pub(crate) async fn direct(
    State(state): State<Shared>,
    Path((device, share, path)): Path<(String, String, String)>,
) -> Response {
    if validate_name(&device).is_err() || validate_share_name(&share).is_err() || !rel_ok(&path) {
        return StatusCode::FORBIDDEN.into_response();
    }
    introduce(state, device, false, |req_id| {
        HubMsg::Direct(Fetch {
            req_id,
            share,
            path,
            range: None,
            if_range: None,
        })
    })
    .await
}

/// Lo mismo al revés: presenta a quien envía un archivo con el equipo que lo va a recibir. Solo
/// para envíos reanudables: si se corta, sigue por el hub donde iba.
pub(crate) async fn receive(
    State(state): State<Shared>,
    Path((device, name)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    // Un formulario de otra web no puede poner cabeceras propias (además de `request_ok`).
    if !headers.contains_key(SEND_HEADER) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let number = |name| headers.get(name)?.to_str().ok()?.parse::<u64>().ok();
    let size = number(TOTAL_HEADER)
        .zip(number(OFFSET_HEADER))
        .and_then(|(total, offset)| total.checked_sub(offset)?.checked_add(HASH_TAIL));
    let Some((size, Ok(resume @ Some(_)))) = size.map(|s| (s, send::resume_of(&headers, s))) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    if validate_name(&device).is_err() || !send::name_ok(&name) {
        return StatusCode::BAD_REQUEST.into_response();
    }
    introduce(state, device, true, |req_id| {
        HubMsg::Accept(Push {
            req_id,
            name,
            size,
            resume,
        })
    })
    .await
}

/// Manda el pedido al agente y contesta con dónde espera.
async fn introduce(
    state: Shared,
    device: String,
    sending: bool,
    message: impl FnOnce(String) -> HubMsg,
) -> Response {
    let no = || StatusCode::NOT_FOUND.into_response();
    let Some(req_id) = random_bytes::<16>().ok().map(|b| hex(&b)) else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let (reply, answer) = oneshot::channel();
    let ip = {
        let mut hub = state.lock().await;
        hub.direct.retain(|_, p| !p.reply.is_closed());
        let Some((orders, conn_id, Some(ip))) = hub
            .conns
            .get(&device)
            .filter(|c| !sending || (c.inbox && c.proto >= 8))
            .map(|c| (c.orders.clone(), c.id, c.direct))
        else {
            return no();
        };
        // Un agente en el mismo equipo que el hub: no hay atajo que valga.
        if ip.is_loopback() && !ON_LOOPBACK.load(Ordering::Relaxed) {
            return no();
        }
        let pending = Pending {
            device,
            conn_id,
            reply,
        };
        hub.direct.insert(req_id.clone(), pending);
        if orders.try_send(message(req_id.clone())).is_err() {
            hub.direct.remove(&req_id);
            return no();
        }
        ip
    };
    match timeout(WAIT, answer).await {
        Ok(Ok((port, pin))) if port != 0 && from_hex32(&pin).is_some() => {
            let addr = SocketAddr::new(ip, port).to_string();
            Json(serde_json::json!({ "addr": addr, "pin": pin, "token": req_id })).into_response()
        }
        _ => {
            state.lock().await.direct.remove(&req_id);
            no()
        }
    }
}
