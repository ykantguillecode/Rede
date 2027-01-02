//! Preguntas cortas a un agente (qué huella tiene un archivo, cuánto ha llegado ya de un envío):
//! el hub pregunta por el WebSocket, espera la respuesta y la pasa tal cual. No calcula nada.

use crate::{Hub, Shared};
use axum::Json;
use axum::body::Bytes;
use axum::extract::Extension;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use rede_core::auth::{hex, random_bytes};
use rede_core::config::{validate_name, validate_share_name};
use rede_core::path::rel_ok;
use rede_core::protocol::{Answer, Fetch, HubMsg, Offer, SEND_HEADER, transfer_id_ok};
use rede_core::protocol::{Located, SearchHit, SearchResults};
use rede_core::text::{MAX_HITS, score};
use std::time::Duration;
use tokio::sync::oneshot;
use tokio::task::JoinSet;
use tokio::time::timeout;

/// Preguntas a la vez.
pub(crate) const MAX_ASKS: usize = 16;
const WAIT: Duration = Duration::from_secs(10);
/// Desde qué versión del protocolo se entienden estas preguntas.
const SINCE: u16 = 4;

pub(crate) struct Asking {
    pub device: String,
    pub conn_id: u64,
    reply: oneshot::Sender<Answer>,
}

/// Solo vale la respuesta de a quien se le preguntó, por la misma conexión.
pub(crate) fn answered(hub: &mut Hub, req_id: &str, device: &str, conn_id: u64, answer: Answer) {
    if hub
        .asking
        .get(req_id)
        .is_some_and(|a| a.device == device && a.conn_id == conn_id)
        && let Some(asking) = hub.asking.remove(req_id)
    {
        let _ = asking.reply.send(answer);
    }
}

async fn ask(
    state: &Shared,
    device: &str,
    min_proto: u16,
    make: impl FnOnce(String) -> HubMsg,
) -> Result<Answer, StatusCode> {
    let req_id = random_bytes::<16>()
        .map(|b| hex(&b))
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let (reply, answer) = oneshot::channel();
    let _slot = {
        let mut hub = state.lock().await;
        hub.asking.retain(|_, a| !a.reply.is_closed());
        let Some(conn) = hub.conns.get(device) else {
            return Err(if hub.devices.contains_key(device) {
                StatusCode::SERVICE_UNAVAILABLE
            } else {
                StatusCode::NOT_FOUND
            });
        };
        if conn.proto < min_proto {
            return Err(StatusCode::NOT_IMPLEMENTED);
        }
        let (orders, conn_id) = (conn.orders.clone(), conn.id);
        let slot = hub
            .ask_slots
            .clone()
            .try_acquire_owned()
            .map_err(|_| StatusCode::TOO_MANY_REQUESTS)?;
        let asking = Asking {
            device: device.to_owned(),
            conn_id,
            reply,
        };
        hub.asking.insert(req_id.clone(), asking);
        if orders.try_send(make(req_id.clone())).is_err() {
            hub.asking.remove(&req_id);
            return Err(StatusCode::SERVICE_UNAVAILABLE);
        }
        slot
    };
    match timeout(WAIT, answer).await {
        Ok(Ok(answer)) => Ok(answer),
        // Se cortó la conexión o se olvidó el equipo.
        Ok(Err(_)) => Err(StatusCode::SERVICE_UNAVAILABLE),
        Err(_) => {
            state.lock().await.asking.remove(&req_id);
            Err(StatusCode::GATEWAY_TIMEOUT)
        }
    }
}

pub(crate) async fn hash(
    State(state): State<Shared>,
    Path((device, share, path)): Path<(String, String, String)>,
) -> Response {
    if validate_name(&device).is_err() || validate_share_name(&share).is_err() || !rel_ok(&path) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let make = |req_id| {
        HubMsg::Hash(Fetch {
            req_id,
            share,
            path,
            range: None,
            if_range: None,
        })
    };
    match ask(&state, &device, SINCE, make).await {
        Ok(Answer::Hash {
            status: status @ (200 | 202 | 403 | 404 | 503),
            etag,
            blake3,
        }) if etag.len() <= 100 && blake3.len() <= 64 => (
            StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY),
            Json(serde_json::json!({ "etag": etag, "blake3": blake3 })),
        )
            .into_response(),
        Ok(_) => StatusCode::BAD_GATEWAY.into_response(),
        Err(status) => status.into_response(),
    }
}

pub(crate) async fn offer(
    State(state): State<Shared>,
    Path(device): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    // Como en el envío: un formulario de otra web no puede poner cabeceras propias.
    if !headers.contains_key(SEND_HEADER) {
        return StatusCode::FORBIDDEN.into_response();
    }
    match parse_offer(&body) {
        Some(offer) => have(&state, &device, offer).await,
        None => StatusCode::BAD_REQUEST.into_response(),
    }
}

pub(crate) fn parse_offer(body: &[u8]) -> Option<Offer> {
    serde_json::from_slice::<Offer>(body).ok().filter(|o| {
        transfer_id_ok(&o.id)
            && !o.name.is_empty()
            && o.name.len() <= 255
            && !o.name.contains(['/', '\0'])
            && o.stamp.len() <= 100
    })
}

/// Pregunta a `device` cuánto tiene ya de esa oferta.
pub(crate) async fn have(state: &Shared, device: &str, offer: Offer) -> Response {
    match ask(state, device, SINCE, |req_id| HubMsg::Offer {
        req_id,
        offer,
    })
    .await
    {
        Ok(Answer::Have {
            status: status @ (200 | 208 | 403 | 429 | 507),
            offset,
            name,
        }) if name.len() <= 255 => (
            StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY),
            Extension(crate::send::SavedAs(name.clone())),
            Json(serde_json::json!({ "offset": offset, "name": name })),
        )
            .into_response(),
        Ok(_) => StatusCode::BAD_GATEWAY.into_response(),
        Err(status) => status.into_response(),
    }
}

/// Desde qué versión del protocolo se entiende `Search`.
const SEARCHES: u16 = 6;
/// Lo que se espera a cada equipo: el suyo tiene 2 s para buscar.
const SEARCH_WAIT: Duration = Duration::from_secs(3);

#[derive(serde::Deserialize)]
pub(crate) struct Terms {
    q: String,
}

/// Reparte la consulta a los equipos conectados y ordena todo junto, con el IDF de todos.
pub(crate) async fn search(State(state): State<Shared>, Query(query): Query<Terms>) -> Response {
    let query = query.q;
    let terms = rede_core::text::terms(&query);
    if terms.is_empty() {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let devices: Vec<String> = state.lock().await.devices.keys().cloned().collect();
    let mut asks = JoinSet::new();
    for device in devices {
        let (state, query) = (state.clone(), query.clone());
        asks.spawn(async move {
            let make = |req_id| HubMsg::Search { req_id, query };
            let answer = timeout(SEARCH_WAIT, ask(&state, &device, SEARCHES, make)).await;
            (device, answer.ok().and_then(Result::ok))
        });
    }
    let mut results = SearchResults::default();
    let (mut docs, mut df) = (0u64, vec![0u64; terms.len()]);
    let mut hits = Vec::new();
    while let Some(done) = asks.join_next().await {
        let Ok((device, answer)) = done else { continue };
        // Lo que manda un agente se comprueba antes de usarlo.
        match answer {
            Some(Answer::Search {
                status: 200,
                docs: theirs,
                df: counts,
                hits: found,
            }) if counts.len() == terms.len() && found.len() <= MAX_HITS => {
                docs = docs.saturating_add(theirs);
                df.iter_mut()
                    .zip(counts)
                    .for_each(|(a, b)| *a = a.saturating_add(b));
                let sane = |h: &SearchHit| {
                    h.tf.len() == terms.len()
                        && validate_share_name(&h.share).is_ok()
                        && rel_ok(&h.path)
                };
                hits.extend(found.into_iter().filter(sane).map(|h| (device.clone(), h)));
                results.searched.push(device);
            }
            _ => results.skipped.push(device),
        }
    }
    let mut ranked: Vec<(f64, String, SearchHit)> = hits
        .into_iter()
        .map(|(device, h)| (score(&h.tf, h.len, docs, &df), device, h))
        .collect();
    ranked.sort_by(|a, b| {
        b.0.total_cmp(&a.0)
            .then_with(|| (&a.1, &a.2.share, &a.2.path).cmp(&(&b.1, &b.2.share, &b.2.path)))
    });
    results.hits = ranked
        .into_iter()
        .take(MAX_HITS)
        .map(|(_, device, h)| Located {
            device,
            share: h.share,
            path: h.path,
            size: h.size,
            mtime: h.mtime,
        })
        .collect();
    results.searched.sort();
    results.skipped.sort();
    Json(results).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::*;
    use futures_util::StreamExt;
    use rede_core::protocol::AgentMsg;
    use tokio_tungstenite::tungstenite::Message;

    async fn connect(state: &Shared, port: u16, token: &str, proto: u16) -> Client {
        let mut client = ws(port, Some(token)).await.unwrap();
        let hello = AgentMsg::Hello {
            hash: "h".into(),
            inbox: true,
            direct: false,
            proto,
            info: None,
        };
        say(&mut client, &hello).await;
        while !state.lock().await.conns.contains_key("pc") {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        client
    }

    async fn next_ask(ws: &mut Client) -> String {
        loop {
            if let Message::Text(t) = ws.next().await.unwrap().unwrap()
                && let Ok(HubMsg::Hash(f)) = serde_json::from_str(&t)
            {
                return f.req_id;
            }
        }
    }

    fn status(res: &str) -> &str {
        res.split(' ').nth(1).unwrap()
    }

    #[test]
    fn solo_contesta_el_equipo_preguntado_y_solo_con_sesion() {
        run(async {
            let t = tempfile::tempdir().unwrap();
            let (state, port) = start(t.path()).await;
            let cookie = cookie(&state, port).await;
            let token = pair(&state, "pc").await;
            let other = pair(&state, "intruso").await;
            let url = "/api/hash/pc/docs/a.txt";
            let res = http(port, "GET", url, "", "").await;
            assert_eq!(status(&res), "401");

            let mut pc = connect(&state, port, &token, SINCE).await;
            let mut intruder = ws(port, Some(&other)).await.unwrap();
            hello(&mut intruder, "h").await;
            let asking = tokio::spawn({
                let cookie = cookie.clone();
                async move { http(port, "GET", url, &cookie, "").await }
            });
            let req_id = next_ask(&mut pc).await;
            let answer = |blake3: &str| AgentMsg::Answer {
                req_id: req_id.clone(),
                answer: Answer::Hash {
                    status: 200,
                    etag: "e".into(),
                    blake3: blake3.into(),
                },
            };
            say(&mut intruder, &answer("ajena")).await;
            tokio::time::sleep(Duration::from_millis(100)).await;
            say(&mut pc, &answer("buena")).await;
            let res = asking.await.unwrap();
            assert!(res.contains("buena") && !res.contains("ajena"), "{res}");
        });
    }

    #[test]
    fn a_un_agente_antiguo_no_se_le_pregunta_y_los_identificadores_se_miran() {
        run(async {
            let t = tempfile::tempdir().unwrap();
            let (state, port) = start(t.path()).await;
            let cookie = cookie(&state, port).await;
            let token = pair(&state, "pc").await;
            let _ws = connect(&state, port, &token, 0).await;
            let ok = format!("{cookie}x-rede-send: 1\r\n");
            let offer = |id: &str| format!(r#"{{"id":"{id}","name":"a","size":1,"stamp":"s"}}"#);
            let id = "ab".repeat(16);
            let post = |extra: String, body: String| async move {
                http(port, "POST", "/api/offer/pc", &extra, &body).await
            };
            assert_eq!(status(&post(ok.clone(), offer(&id)).await), "501");
            assert_eq!(status(&post(cookie.clone(), offer(&id)).await), "403");
            let no_session = "x-rede-send: 1\r\n".to_owned();
            assert_eq!(status(&post(no_session, offer(&id)).await), "401");
            for bad in ["../x", "ab", &id.to_uppercase()] {
                assert_eq!(status(&post(ok.clone(), offer(bad)).await), "400", "{bad}");
            }
            let res = http(port, "GET", "/api/hash/pc/docs/a", &cookie, "").await;
            assert_eq!(status(&res), "501");
        });
    }
}
