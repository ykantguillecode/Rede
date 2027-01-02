//! Puente de envíos, al revés que las descargas: quien envía hace `POST /api/send`, el equipo que
//! recibe lo recoge con `GET /inbox` y aquí solo pasan los trozos. El hub no guarda nada.

use crate::download::AGENT_WAIT;
use crate::{AgentName, Shared, queue};
use axum::body::Body;
use axum::extract::{Extension, Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use futures_util::{StreamExt, stream};
use rede_core::auth::{hex, random_bytes};
use rede_core::protocol::{HASH_TAIL, HubMsg, INBOX_STATUSES, Push, Resume, transfer_id_ok};
use rede_core::protocol::{OFFSET_HEADER, TOTAL_HEADER, TRANSFER_HEADER};
use rede_core::protocol::{SEND_HEADER, STATUS_HEADER};
use rede_core::tr;
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::sync::oneshot;
use tokio::time::timeout;

/// Con qué nombre quedó, para quien apunta lo entregado sin tener que releer el cuerpo.
#[derive(Clone)]
pub(crate) struct SavedAs(pub String);

/// Envíos a la vez.
pub(crate) const MAX_SENDS: usize = 4;
/// Silencio de quien envía que se aguanta a mitad de un archivo.
/// Con todo entregado, el otro equipo aún guarda y revisa el archivo (un antivirus, un disco USB).
const PLACING: Duration = Duration::from_secs(300);
const STALL: Duration = Duration::from_secs(30);

pub(crate) struct Sending {
    pub device: String,
    pub conn_id: u64,
    size: u64,
    /// El cuerpo de quien envía y el aviso de corte, hasta que el equipo lo recoge (una sola vez).
    body: Option<(Body, oneshot::Receiver<()>)>,
    /// El identificador de la cola; `None` si envía la web.
    pub queue: Option<String>,
    /// Quitar este envío de `sending` corta lo que se esté pasando.
    _cut: oneshot::Sender<()>,
    /// Lo que ha pasado ya, para notar un envío parado.
    moved: Arc<AtomicU64>,
    done: oneshot::Sender<(u16, String)>,
}

impl Sending {
    /// Cuenta en qué quedó. Consume el pedido: un `req_id` vale una vez.
    pub fn finish(self, status: u16, name: String) {
        let _ = self.done.send((status, name));
    }
}

fn fail(status: StatusCode, message: String) -> Response {
    (status, message).into_response()
}

/// Un envío reanudable, según las cabeceras. `Err`: vienen mal.
pub(crate) fn resume_of(headers: &HeaderMap, size: u64) -> Result<Option<Resume>, ()> {
    let text = |name| headers.get(name).and_then(|v| v.to_str().ok()).ok_or(());
    if !headers.contains_key(TRANSFER_HEADER) {
        return Ok(None);
    }
    let id = text(TRANSFER_HEADER)?.to_owned();
    let offset: u64 = text(OFFSET_HEADER)?.parse().map_err(drop)?;
    let total: u64 = text(TOTAL_HEADER)?.parse().map_err(drop)?;
    let left = total
        .checked_sub(offset)
        .and_then(|n| n.checked_add(HASH_TAIL));
    if !transfer_id_ok(&id) || left != Some(size) {
        return Err(());
    }
    Ok(Some(Resume { id, offset, total }))
}

pub(crate) async fn send(
    State(state): State<Shared>,
    Path((device, name)): Path<(String, String)>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    // Un formulario de otra web no puede poner cabeceras propias (además de `request_ok`).
    if !headers.contains_key(SEND_HEADER) {
        return StatusCode::FORBIDDEN.into_response();
    }
    match checked(&name, &headers) {
        Ok((size, None)) => deliver(state, device, name, size, None, None, body).await,
        Ok(_) => StatusCode::BAD_REQUEST.into_response(),
        Err(status) => status.into_response(),
    }
}

/// Como `send`, pero reanudable.
pub(crate) async fn resume(
    State(state): State<Shared>,
    Path((device, name)): Path<(String, String)>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    if !headers.contains_key(SEND_HEADER) {
        return StatusCode::FORBIDDEN.into_response();
    }
    match checked(&name, &headers) {
        Ok((size, resume @ Some(_))) => {
            deliver(state, device, name, size, resume, None, body).await
        }
        Ok(_) => StatusCode::BAD_REQUEST.into_response(),
        Err(status) => status.into_response(),
    }
}

pub(crate) fn name_ok(name: &str) -> bool {
    !name.is_empty() && name.len() <= 255 && !name.contains(['/', '\0'])
}

/// El tamaño y, si es reanudable, por dónde sigue.
pub(crate) fn checked(
    name: &str,
    headers: &HeaderMap,
) -> Result<(u64, Option<Resume>), StatusCode> {
    let Some(size) = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok()?.parse::<u64>().ok())
    else {
        return Err(StatusCode::LENGTH_REQUIRED);
    };
    if !name_ok(name) {
        return Err(StatusCode::BAD_REQUEST);
    }
    let resume = resume_of(headers, size).map_err(|()| StatusCode::BAD_REQUEST)?;
    Ok((size, resume))
}

/// Pide al equipo que recoja el archivo y espera a saber en qué quedó.
pub(crate) async fn deliver(
    state: Shared,
    device: String,
    name: String,
    size: u64,
    resume: Option<Resume>,
    // Quién lo encoló, si es de la cola.
    from: Option<String>,
    body: Body,
) -> Response {
    let Some(req_id) = random_bytes::<16>().ok().map(|b| hex(&b)) else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let (done, mut result) = oneshot::channel();
    let moved = Arc::new(AtomicU64::new(0));
    // La plaza es de esta función: se suelta también si quien envía se va.
    let _slot = {
        let mut hub = state.lock().await;
        hub.sending.retain(|_, s| !s.done.is_closed());
        // Con el mismo cerrojo que lo apunta: lo que se invalide después ya lo encuentra.
        let queued = match (&from, &resume) {
            (Some(from), Some(r)) => {
                if !queue::authorised(&hub, &r.id, from, &device, &name) {
                    return queue::gone();
                }
                Some(r.id.clone())
            }
            _ => None,
        };
        let Some((orders, conn_id, inbox, proto)) = hub
            .conns
            .get(&device)
            .map(|c| (c.orders.clone(), c.id, c.inbox, c.proto))
        else {
            return if hub.devices.contains_key(&device) {
                fail(
                    StatusCode::SERVICE_UNAVAILABLE,
                    tr!("that device is off", "ese equipo está apagado"),
                )
            } else {
                StatusCode::NOT_FOUND.into_response()
            };
        };
        if !inbox {
            return fail(
                StatusCode::CONFLICT,
                tr!(
                    "that device does not receive files",
                    "ese equipo no recibe archivos"
                ),
            );
        }
        // Un agente anterior guardaría la huella del final como parte del archivo.
        if resume.is_some() && proto < 4 {
            return StatusCode::NOT_IMPLEMENTED.into_response();
        }
        let Ok(slot) = hub.send_slots.clone().try_acquire_owned() else {
            return fail(
                StatusCode::SERVICE_UNAVAILABLE,
                tr!("too many uploads at once", "demasiados envíos a la vez"),
            );
        };
        let (cut, cut_rx) = oneshot::channel();
        let sending = Sending {
            device,
            conn_id,
            size,
            body: Some((body, cut_rx)),
            queue: queued,
            _cut: cut,
            moved: moved.clone(),
            done,
        };
        hub.sending.insert(req_id.clone(), sending);
        let push = Push {
            req_id: req_id.clone(),
            name,
            size,
            resume,
        };
        if orders.try_send(HubMsg::Push(push)).is_err() {
            hub.sending.remove(&req_id);
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
        slot
    };
    let mut seen = None;
    let mut all_sent: Option<tokio::time::Instant> = None;
    let outcome = loop {
        if let Ok(outcome) = timeout(AGENT_WAIT, &mut result).await {
            break outcome.ok();
        }
        let mut hub = state.lock().await;
        let picked = hub.sending.get(&req_id).is_some_and(|s| s.body.is_none());
        let now = moved.load(Ordering::Relaxed);
        // Sin recoger en el primer plazo, o sin avanzar en todo un plazo: se abandona. Con todo
        // entregado ya no hay avance que mirar, así que se le da más tiempo.
        let placing = now == size
            && all_sent
                .get_or_insert_with(tokio::time::Instant::now)
                .elapsed()
                < PLACING;
        if !picked || (seen == Some(now) && !placing) {
            hub.sending.remove(&req_id);
            return fail(
                StatusCode::GATEWAY_TIMEOUT,
                tr!("that device does not answer", "ese equipo no contesta"),
            );
        }
        seen = Some(now);
    };
    match outcome {
        Some((201, name)) => (
            StatusCode::CREATED,
            Extension(SavedAs(name.clone())),
            axum::Json(serde_json::json!({ "name": name })),
        )
            .into_response(),
        Some((status @ (403 | 422 | 429 | 507), _)) => StatusCode::from_u16(status)
            .unwrap_or(StatusCode::BAD_GATEWAY)
            .into_response(),
        _ => fail(
            StatusCode::BAD_GATEWAY,
            tr!("the file did not arrive", "el archivo no ha llegado"),
        ),
    }
}

/// El equipo que recibe recoge el archivo (o dice que no lo quiere).
pub(crate) async fn inbox(
    State(state): State<Shared>,
    AgentName(name, _): AgentName,
    Path(req_id): Path<String>,
    headers: HeaderMap,
) -> Response {
    if headers.contains_key(header::ORIGIN) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let status = headers
        .get(STATUS_HEADER)
        .and_then(|v| v.to_str().ok()?.parse::<u16>().ok())
        .filter(|s| INBOX_STATUSES.contains(s));
    let Some(status) = status else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let (body, size, moved) = {
        let mut hub = state.lock().await;
        // Si el pedido era de otro equipo, no se toca.
        let Some(sending) = hub.sending.get_mut(&req_id).filter(|s| s.device == name) else {
            return StatusCode::NOT_FOUND.into_response();
        };
        let Some(body) = sending.body.take() else {
            return StatusCode::NOT_FOUND.into_response();
        };
        (body, sending.size, sending.moved.clone())
    };
    if status != 200 {
        return StatusCode::OK.into_response();
    }
    let (body, cut) = body;
    let chunks = stream::unfold(Some((body.into_data_stream(), cut)), move |data| {
        let moved = moved.clone();
        async move {
            let (mut data, mut cut) = data?;
            let next = tokio::select! {
                biased;
                _ = &mut cut => None,
                next = timeout(STALL, data.next()) => Some(next),
            };
            match next {
                Some(Ok(Some(Ok(chunk)))) => {
                    moved.fetch_add(chunk.len() as u64, Ordering::Relaxed);
                    Some((Ok(chunk), Some((data, cut))))
                }
                Some(Ok(None)) => None,
                // Cortado o parado: el error llega a quien recibe, que borra lo que tenía.
                _ => Some((Err(io::Error::from(io::ErrorKind::UnexpectedEof)), None)),
            }
        }
    });
    let mut res = Response::new(Body::from_stream(chunks));
    res.headers_mut()
        .insert(header::CONTENT_LENGTH, size.into());
    res
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::*;
    use futures_util::SinkExt;
    use rede_core::protocol::AgentMsg;
    use tokio_tungstenite::tungstenite::Message;

    async fn say_msg(ws: &mut Client, msg: AgentMsg) {
        ws.send(Message::text(serde_json::to_string(&msg).unwrap()))
            .await
            .unwrap();
    }

    async fn next_push(ws: &mut Client) -> Push {
        loop {
            if let Message::Text(t) = ws.next().await.unwrap().unwrap()
                && let Ok(HubMsg::Push(p)) = serde_json::from_str(&t)
            {
                return p;
            }
        }
    }

    /// El equipo «pc», conectado y diciendo si admite archivos.
    async fn connect(state: &Shared, port: u16, token: &str, inbox: bool) -> Client {
        let mut client = ws(port, Some(token)).await.unwrap();
        let hash = "h".into();
        let direct = false;
        say_msg(
            &mut client,
            AgentMsg::Hello {
                hash,
                inbox,
                direct,
                proto: 0,
                info: None,
            },
        )
        .await;
        while state.lock().await.conns.get("pc").map(|c| c.inbox) != Some(inbox) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        client
    }

    async fn post(port: u16, device: &str, extra: &str) -> String {
        let path = format!("/api/send/{device}/nota.txt");
        http(port, "POST", &path, extra, "hola").await
    }

    #[test]
    fn solo_envia_quien_ha_entrado_a_quien_lo_admite() {
        run(async {
            let t = tempfile::tempdir().unwrap();
            let (state, port) = start(t.path()).await;
            let cookie = cookie(&state, port).await;
            let token = pair(&state, "pc").await;
            let ok = format!("{cookie}x-rede-send: 1\r\n");
            let status = |res: String| res.split(' ').nth(1).unwrap().to_owned();

            assert_eq!(status(post(port, "pc", "x-rede-send: 1\r\n").await), "401");
            let pass = format!("Authorization: Bearer {token}\r\nx-rede-send: 1\r\n");
            assert_eq!(status(post(port, "pc", &pass).await), "401");
            assert_eq!(status(post(port, "pc", &cookie).await), "403");
            let foreign = format!("{ok}Origin: https://otra.example\r\n");
            assert_eq!(status(post(port, "pc", &foreign).await), "403");
            assert_eq!(status(post(port, "otro", &ok).await), "404");

            let _ws = connect(&state, port, &token, false).await;
            assert_eq!(status(post(port, "pc", &ok).await), "409");
            assert!(state.lock().await.sending.is_empty());
        });
    }

    #[test]
    fn el_archivo_llega_una_sola_vez_y_solo_al_equipo_al_que_va() {
        run(async {
            let t = tempfile::tempdir().unwrap();
            let (state, port) = start(t.path()).await;
            let cookie = cookie(&state, port).await;
            let token = pair(&state, "pc").await;
            let other = pair(&state, "intruso").await;
            let mut ws = connect(&state, port, &token, true).await;
            let ok = format!("{cookie}x-rede-send: 1\r\n");
            let sending = tokio::spawn({
                let ok = ok.clone();
                async move { post(port, "pc", &ok).await }
            });
            let push = next_push(&mut ws).await;
            assert_eq!((push.name.as_str(), push.size), ("nota.txt", 4));
            let path = format!("/inbox/{}", push.req_id);
            let as_ = |t: &str| format!("Authorization: Bearer {t}\r\nx-rede-status: 200\r\n");
            let stolen = http(port, "GET", &path, &as_(&other), "").await;
            assert!(stolen.starts_with("http/1.1 404"), "{stolen}");
            let got = http(port, "GET", &path, &as_(&token), "").await;
            assert!(got.ends_with("hola"), "{got}");
            let again = http(port, "GET", &path, &as_(&token), "").await;
            assert!(again.starts_with("http/1.1 404"), "{again}");
            let req_id = push.req_id;
            let name = "nota (2).txt".into();
            say_msg(
                &mut ws,
                AgentMsg::Received {
                    req_id,
                    status: 201,
                    name,
                },
            )
            .await;
            let res = sending.await.unwrap();
            assert!(res.starts_with("http/1.1 201"), "{res}");
            assert!(res.contains("nota (2).txt"), "{res}");
        });
    }

    #[test]
    fn rechazos_silencios_cortes_y_demasiados_a_la_vez() {
        run(async {
            let t = tempfile::tempdir().unwrap();
            let (state, port) = start(t.path()).await;
            let cookie = cookie(&state, port).await;
            let token = pair(&state, "pc").await;
            let mut ws = connect(&state, port, &token, true).await;
            let ok = format!("{cookie}x-rede-send: 1\r\n");
            let begin = || {
                let ok = ok.clone();
                tokio::spawn(async move { post(port, "pc", &ok).await })
            };

            // No cabe.
            let sending = begin();
            let req_id = next_push(&mut ws).await.req_id;
            let name = String::new();
            say_msg(
                &mut ws,
                AgentMsg::Received {
                    req_id,
                    status: 507,
                    name,
                },
            )
            .await;
            assert!(sending.await.unwrap().starts_with("http/1.1 507"));

            // Nadie lo recoge; y con todas las plazas esperando, uno más no entra.
            let waiting: Vec<_> = (0..MAX_SENDS).map(|_| begin()).collect();
            for _ in 0..MAX_SENDS {
                next_push(&mut ws).await;
            }
            assert!(begin().await.unwrap().starts_with("http/1.1 503"));
            for sending in waiting {
                assert!(sending.await.unwrap().starts_with("http/1.1 504"));
            }
            assert!(state.lock().await.sending.is_empty());

            // Se desconecta: se entera quien envía y la plaza vuelve.
            let sending = begin();
            next_push(&mut ws).await;
            drop(ws);
            assert!(sending.await.unwrap().starts_with("http/1.1 502"));
            let free = state.lock().await.send_slots.available_permits();
            assert_eq!(free, MAX_SENDS);
        });
    }
}
