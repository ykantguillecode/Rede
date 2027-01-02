//! La cola de envío, vista desde el hub: quién ha autorizado mandar qué identificador a quién. El
//! archivo no pasa por aquí hasta que se manda: lo guarda quien envía.

use crate::auth::{AuthFile, now};
use crate::{AgentName, Hub, Shared, ask, send as bridge};
use axum::body::{Body, Bytes};
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use rede_core::auth::{hex, sha256};
use rede_core::config::{validate_name, write_atomic};
use rede_core::protocol::{HubMsg, QUEUE_HEADER, SEND_HEADER, transfer_id_ok};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::io;

const FILE: &str = "queue.json";
const MAX_QUEUE: usize = 5000;
const LIFE: u64 = 30 * 24 * 3600;
/// Desde qué versión del protocolo se entiende `Ready`.
const SINCE: u16 = 5;

#[derive(Serialize, Deserialize, Clone)]
pub(crate) struct Entry {
    from: String,
    to: String,
    /// Con qué nombre se autorizó: no se manda con otro.
    name: String,
    expires: u64,
    /// Contraseña y pases de cuando se autorizó: si alguno cambia (aun con el hub parado), ya no vale.
    seal: String,
    /// Ya llegó, y allí se llama así. Se guarda hasta que lo quite quien envía (o caduque), para
    /// que si perdió la respuesta no lo dé por fallado ni lo mande otra vez.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    done: Option<String>,
}

pub(crate) type Queue = BTreeMap<String, Entry>;

#[derive(Serialize, Deserialize)]
struct Stored {
    v: u8,
    items: Queue,
}

fn seal(auth: &AuthFile, from: &str, to: &str) -> Option<String> {
    let password = auth.password.as_ref()?;
    let from = &auth.devices.get(from)?.token_sha256;
    let to = &auth.devices.get(to)?.token_sha256;
    Some(hex(&sha256(&format!("{password}\n{from}\n{to}"))))
}

/// Quita lo caducado y lo que ya no está autorizado. `true` si ha quitado algo.
pub(crate) fn prune(queue: &mut Queue, auth: &AuthFile) -> bool {
    let (before, t) = (queue.len(), now());
    queue.retain(|_, e| e.expires > t && seal(auth, &e.from, &e.to).as_ref() == Some(&e.seal));
    queue.len() != before
}

pub(crate) fn load(home: &std::path::Path, auth: &AuthFile) -> Queue {
    let mut items = std::fs::read(home.join(FILE))
        .ok()
        .and_then(|b| serde_json::from_slice::<Stored>(&b).ok())
        .filter(|s| s.v == 1)
        .map_or_else(Queue::new, |s| s.items);
    prune(&mut items, auth);
    items
}

/// Escribe la cola de ahora, fuera del cerrojo principal y de una en una.
pub(crate) async fn persist(state: &Shared) -> io::Result<()> {
    let gate = state.lock().await.queue_gate.clone();
    let in_turn = gate.lock_owned().await;
    let (path, items) = {
        let hub = state.lock().await;
        (hub.home.join(FILE), hub.queue.clone())
    };
    let bytes = serde_json::to_vec(&Stored { v: 1, items })?;
    // El turno va dentro: aunque se abandone la petición, la siguiente escritura espera a esta.
    tokio::task::spawn_blocking(move || {
        let _in_turn = in_turn;
        write_atomic(&path, &bytes)
    })
    .await
    .map_err(io::Error::other)?
}

/// Avisa a quien tiene algo esperando de que el destino ya puede recibirlo.
pub(crate) fn ready(hub: &Hub, from: Option<&str>, to: Option<&str>) {
    let pairs: BTreeSet<(&str, &str)> = hub
        .queue
        .values()
        .filter(|e| e.done.is_none())
        .filter(|e| from.is_none_or(|f| f == e.from) && to.is_none_or(|t| t == e.to))
        .map(|e| (e.from.as_str(), e.to.as_str()))
        .collect();
    for (from, to) in pairs {
        if hub.conns.get(to).is_some_and(|c| c.inbox)
            && let Some(sender) = hub.conns.get(from).filter(|c| c.proto >= SINCE)
        {
            let device = to.to_owned();
            let _ = sender.orders.try_send(HubMsg::Ready { device });
        }
    }
}

#[derive(Deserialize)]
struct Items {
    items: Vec<Item>,
}

#[derive(Deserialize)]
struct Item {
    id: String,
    name: String,
}

/// Encolar: la sesión dice que el dueño lo autoriza y el pase, qué equipo es.
pub(crate) async fn add(
    State(state): State<Shared>,
    AgentName(from, _): AgentName,
    Path(to): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !headers.contains_key(SEND_HEADER) || headers.contains_key(header::ORIGIN) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let items = serde_json::from_slice::<Items>(&body).ok().map(|i| i.items);
    let ok = |i: &Item| transfer_id_ok(&i.id) && bridge::name_ok(&i.name);
    let Some(items) = items.filter(|i| validate_name(&to).is_ok() && i.iter().all(ok)) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    {
        let mut hub = state.lock().await;
        let hub = &mut *hub;
        let Some(seal) = seal(&hub.auth, &from, &to) else {
            return StatusCode::NOT_FOUND.into_response();
        };
        prune(&mut hub.queue, &hub.auth);
        // Un identificador ajeno no se puede quedar.
        let taken = |id| {
            hub.queue
                .get(id)
                .is_some_and(|e: &Entry| e.from != from || e.to != to)
        };
        if items.iter().any(|i| taken(&i.id)) {
            return StatusCode::CONFLICT.into_response();
        }
        let fresh = items
            .iter()
            .filter(|i| !hub.queue.contains_key(&i.id))
            .count();
        let waiting = hub.queue.values().filter(|e| e.done.is_none()).count();
        if waiting + fresh > MAX_QUEUE {
            return StatusCode::INSUFFICIENT_STORAGE.into_response();
        }
        let expires = now() + LIFE;
        for Item { id, name } in items {
            let entry = Entry {
                from: from.clone(),
                to: to.clone(),
                name,
                expires,
                seal: seal.clone(),
                done: None,
            };
            hub.queue.insert(id, entry);
        }
    }
    match persist(&state).await {
        Ok(()) => StatusCode::OK.into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

fn saved_as(response: &Response) -> String {
    let name = response.extensions().get::<bridge::SavedAs>();
    name.map_or_else(String::new, |n| n.0.clone())
}

/// Apunta que ha llegado: ya no se puede mandar, y quien pregunte sabrá que está.
async fn delivered(state: &Shared, id: &str, name: String) {
    let marked = state
        .lock()
        .await
        .queue
        .get_mut(id)
        .map(|e| e.done = Some(name))
        .is_some();
    if marked && let Err(e) = persist(state).await {
        eprintln!("queue.json: {e}");
    }
}

/// Fuera de la cola, y cortado lo que se estuviera mandando con ese identificador.
async fn done(state: &Shared, id: &str) {
    let removed = {
        let mut hub = state.lock().await;
        hub.sending.retain(|_, s| s.queue.as_deref() != Some(id));
        hub.queue.remove(id).is_some()
    };
    if removed && let Err(e) = persist(state).await {
        eprintln!("queue.json: {e}");
    }
}

/// Quitar: basta el pase de quien lo encoló; solo le quita permisos.
pub(crate) async fn remove(
    State(state): State<Shared>,
    AgentName(from, _): AgentName,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    if headers.contains_key(header::ORIGIN) {
        return StatusCode::FORBIDDEN.into_response();
    }
    if state
        .lock()
        .await
        .queue
        .get(&id)
        .is_some_and(|e| e.from == from)
    {
        done(&state, &id).await;
    }
    StatusCode::OK.into_response()
}

fn entry<'a>(hub: &'a Hub, id: &str, from: &str, to: &str, name: &str) -> Option<&'a Entry> {
    let t = now();
    hub.queue
        .get(id)
        .filter(|e| e.from == from && e.to == to && e.name == name && e.expires > t)
}

/// ¿Está apuntado, y sin haber llegado, este identificador para este emisor, destino y nombre?
pub(crate) fn authorised(hub: &Hub, id: &str, from: &str, to: &str, name: &str) -> bool {
    entry(hub, id, from, to, name).is_some_and(|e| e.done.is_none())
}

pub(crate) fn gone() -> Response {
    (StatusCode::FORBIDDEN, [(QUEUE_HEADER, "gone")]).into_response()
}

pub(crate) async fn offer(
    State(state): State<Shared>,
    AgentName(from, _): AgentName,
    Path(to): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if headers.contains_key(header::ORIGIN) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Some(offer) = ask::parse_offer(&body) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let id = offer.id.clone();
    match entry(&*state.lock().await, &id, &from, &to, &offer.name) {
        None => return gone(),
        Some(Entry {
            done: Some(name), ..
        }) => {
            let body = axum::Json(serde_json::json!({ "offset": 0, "name": name }));
            return (StatusCode::ALREADY_REPORTED, body).into_response();
        }
        Some(_) => {}
    }
    let response = ask::have(&state, &to, offer).await;
    // Ya había llegado (se perdió la respuesta).
    if response.status() == StatusCode::ALREADY_REPORTED {
        delivered(&state, &id, saved_as(&response)).await;
    }
    response
}

pub(crate) async fn send(
    State(state): State<Shared>,
    AgentName(from, _): AgentName,
    Path((to, name)): Path<(String, String)>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    if headers.contains_key(header::ORIGIN) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let (size, resume) = match bridge::checked(&name, &headers) {
        Ok((size, Some(resume))) => (size, resume),
        Ok(_) => return StatusCode::BAD_REQUEST.into_response(),
        Err(status) => return status.into_response(),
    };
    let id = resume.id.clone();
    // En otra tarea: si quien envía corta tras el último byte, hyper abandona esta función y el
    // identificador seguiría autorizado.
    tokio::spawn(async move {
        let response = bridge::deliver(
            state.clone(),
            to,
            name,
            size,
            Some(resume),
            Some(from),
            body,
        )
        .await;
        if response.status() == StatusCode::CREATED {
            delivered(&state, &id, saved_as(&response)).await;
        }
        response
    })
    .await
    .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}
