//! Presenta a la app con el agente que tiene el archivo, para que lo baje sin pasar por el hub. El
//! hub dice dónde está (la IP desde la que ve al agente, nunca una que este cuente), qué clave
//! tiene y con qué pedido entrar.

use crate::Shared;
use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use rede_core::auth::{from_hex32, hex, random_bytes};
use rede_core::config::{validate_name, validate_share_name};
use rede_core::path::rel_ok;
use rede_core::protocol::{Fetch, HubMsg};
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
    let no = || StatusCode::NOT_FOUND.into_response();
    if validate_name(&device).is_err() || validate_share_name(&share).is_err() || !rel_ok(&path) {
        return StatusCode::FORBIDDEN.into_response();
    }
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
        let fetch = Fetch {
            req_id: req_id.clone(),
            share,
            path,
            range: None,
            if_range: None,
        };
        if orders.try_send(HubMsg::Direct(fetch)).is_err() {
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
