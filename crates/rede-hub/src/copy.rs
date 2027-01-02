//! «Enviar al equipo»: el hub pide el archivo a quien lo tiene y lo entrega en la bandeja de otro,
//! sin que pase por quien lo manda. La respuesta va contando por líneas: los bytes movidos y, al
//! final, `ok <nombre>` o `error <código>`. Quien deja de leerla, corta la copia.

use super::{Shared, download, send, validate_name};
use axum::body::{Body, Bytes};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use futures_util::{StreamExt, stream};
use rede_core::protocol::SEND_HEADER;
use serde::Deserialize;
use std::convert::Infallible;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::sync::oneshot;
use tokio::time::{Interval, MissedTickBehavior, interval};

#[derive(Deserialize)]
pub(crate) struct Target {
    to: String,
    name: String,
}

pub(crate) async fn copy(
    State(state): State<Shared>,
    Path((device, share, path)): Path<(String, String, String)>,
    Query(target): Query<Target>,
    headers: HeaderMap,
) -> Response {
    if !headers.contains_key(SEND_HEADER) {
        return StatusCode::FORBIDDEN.into_response();
    }
    if validate_name(&target.to).is_err() || !send::name_ok(&target.name) {
        return StatusCode::BAD_REQUEST.into_response();
    }
    // Las mismas comprobaciones que una descarga, `unshare` incluido.
    let parts = Path((device, share, path));
    let source = download::download(State(state.clone()), parts, HeaderMap::new()).await;
    if source.status() != StatusCode::OK {
        return source;
    }
    let Some(size) = source
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok()?.parse::<u64>().ok())
    else {
        return StatusCode::BAD_GATEWAY.into_response();
    };
    let moved = Arc::new(AtomicU64::new(0));
    let count = moved.clone();
    // Al soltar `alive` (quien pidió la copia se ha ido), el origen se corta.
    let (alive, gone) = oneshot::channel::<()>();
    let data = stream::unfold(
        Some((source.into_body().into_data_stream(), gone)),
        move |state| {
            let count = count.clone();
            async move {
                let (mut data, mut gone) = state?;
                tokio::select! {
                    biased;
                    _ = &mut gone => Some((Err(axum::Error::new("cancelled")), None)),
                    next = data.next() => {
                        let next = next?;
                        if let Ok(chunk) = &next {
                            count.fetch_add(chunk.len() as u64, Ordering::Relaxed);
                        }
                        Some((next, Some((data, gone))))
                    }
                }
            }
        },
    );
    let deliver = Box::pin(send::deliver(
        state,
        target.to,
        target.name,
        size,
        None,
        None,
        Body::from_stream(data),
    ));
    let mut tick = interval(Duration::from_millis(500));
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let lines = stream::unfold(
        Some((deliver, tick, alive)),
        move |work: Option<(_, Interval, oneshot::Sender<()>)>| {
            let moved = moved.clone();
            async move {
                let (mut deliver, mut tick, alive) = work?;
                tokio::select! {
                    res = &mut deliver => {
                        let count = moved.load(Ordering::Relaxed);
                        Some((format!("{count}\n{}", last_line(res)), None))
                    }
                    _ = tick.tick() => {
                        let line = format!("{}\n", moved.load(Ordering::Relaxed));
                        Some((line, Some((deliver, tick, alive))))
                    }
                }
            }
        },
    )
    .map(|line| Ok::<_, Infallible>(Bytes::from(line)));
    let mut res = Response::new(Body::from_stream(lines));
    let h = res.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    res
}

fn last_line(res: Response) -> String {
    match res.extensions().get::<send::SavedAs>() {
        // Un nombre de archivo puede llevar saltos de línea: aquí no.
        Some(saved) => format!("ok {}\n", saved.0.replace(char::is_control, "?")),
        None => format!("error {}\n", res.status().as_u16()),
    }
}
