//! `/api/pair`: un equipo se une con el código de `rede invite` y la contraseña del hub,
//! sin copiar huellas. El código nunca viaja (ver `rede_core::pake`).

use crate::auth::{self, now};
use crate::{FORM_WAIT, Shared, refresh};
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use rede_core::pake::{self, Msg};
use rede_core::protocol::MAX_PAIR;
use std::net::{IpAddr, SocketAddr};
use tokio::time::timeout;

pub(crate) async fn pair(
    State(state): State<Shared>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Response {
    // Como en `/api/agent`: un navegador siempre manda Origin y nuestro agente nunca.
    if headers.contains_key(header::ORIGIN) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Ok(slot) = state.lock().await.pairs.clone().try_acquire_owned() else {
        return StatusCode::TOO_MANY_REQUESTS.into_response();
    };
    upgrade
        .max_message_size(MAX_PAIR)
        .max_frame_size(MAX_PAIR)
        .on_upgrade(move |mut ws| async move {
            let _slot = slot;
            let _ = timeout(FORM_WAIT, async {
                let reply = match exchange(&state, &mut ws, peer.ip()).await {
                    Ok(token) => Msg::Done { token },
                    Err(status) => Msg::Error {
                        status: status.as_u16(),
                    },
                };
                send(&mut ws, &reply).await
            })
            .await;
        })
}

async fn send(ws: &mut WebSocket, msg: &Msg) -> Result<(), StatusCode> {
    let text = serde_json::to_string(msg).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    ws.send(Message::Text(text.into()))
        .await
        .map_err(|_| StatusCode::BAD_REQUEST)
}

async fn receive(ws: &mut WebSocket) -> Result<Msg, StatusCode> {
    match ws.recv().await {
        Some(Ok(Message::Text(text))) => {
            serde_json::from_str(&text).map_err(|_| StatusCode::BAD_REQUEST)
        }
        _ => Err(StatusCode::BAD_REQUEST),
    }
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, StatusCode> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

async fn exchange(state: &Shared, ws: &mut WebSocket, ip: IpAddr) -> Result<String, StatusCode> {
    let Msg::Start { name, spake } = receive(ws).await? else {
        return Err(StatusCode::BAD_REQUEST);
    };
    let home = {
        let mut hub = state.lock().await;
        if hub.joins.locked(ip, now()) {
            return Err(StatusCode::TOO_MANY_REQUESTS);
        }
        // En el mismo bloqueo: muchas conexiones a la vez no se cuelan antes del primer apunte.
        hub.joins.fail(ip, now());
        hub.home.clone()
    };
    // El intento se gasta ANTES de contestar: cortar la conexión al recibir la respuesta no lo ahorra.
    let (secret, pin) = {
        let (home, name) = (home.clone(), name.clone());
        blocking(move || {
            let secret = auth::spend_try(&home, &name)?;
            let pin = crate::tls::pin(&home).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
            Ok::<_, StatusCode>((secret, pin))
        })
        .await??
    };
    let (mine, reply) = pake::start_hub(&secret, &name, &pin);
    let key = mine.finish(&spake).ok_or(StatusCode::BAD_REQUEST)?;
    send(
        ws,
        &Msg::Reply {
            spake: reply,
            proof: key.hub_proof(),
        },
    )
    .await?;
    let Msg::Confirm { proof, password } = receive(ws).await? else {
        return Err(StatusCode::BAD_REQUEST);
    };
    if !key.check_agent(&proof) {
        return Err(StatusCode::FORBIDDEN);
    }
    // La misma cola y el mismo freno que la web: un solo Argon2 a la vez y sin atajos para adivinar.
    let throttle = state.lock().await.throttle.clone();
    {
        let mut throttle = throttle.lock().await;
        if throttle.locked(ip, now()) {
            return Err(StatusCode::TOO_MANY_REQUESTS);
        }
        // Del disco y no de la copia del hub, que puede ir un segundo por detrás.
        let file = home.clone();
        let ok = blocking(move || {
            let auth = auth::read(&file).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
            let phc = auth.password.ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
            Ok::<_, StatusCode>(auth::verify(&phc, &password))
        })
        .await??;
        if !ok {
            throttle.fail(ip, now());
            return Err(StatusCode::UNAUTHORIZED);
        }
        throttle.forget(ip);
    }
    let token = blocking(move || auth::consume(&home, &name, &secret)).await??;
    state.lock().await.joins.forget(ip);
    refresh(state).await;
    Ok(token)
}
