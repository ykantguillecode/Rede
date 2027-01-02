//! Puente de descargas: el navegador pide por `/dl`, el agente entrega por `/upload`
//! y el hub conecta un cuerpo con el otro sin guardar nada.

use super::{AgentName, Shared, rel_ok, validate_name, validate_share_name};
use axum::body::{Body, Bytes};
use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use futures_util::{StreamExt, stream};
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use rede_core::auth::{hex, random_bytes};
use rede_core::protocol::{Fetch, HASH_HEADER, HubMsg};
use rede_core::protocol::{STATUS_HEADER, UPLOAD_STATUSES};
use rede_core::tr;
use std::time::Duration;
use tokio::sync::{OwnedSemaphorePermit, mpsc, oneshot};
use tokio::time::timeout;

// Pensado para una Raspberry.
pub(crate) const MAX_DOWNLOADS: usize = 8;
pub(crate) const AGENT_WAIT: Duration =
    Duration::from_millis(if cfg!(test) { 500 } else { 10_000 });
const STALL: Duration = Duration::from_secs(30);

pub(crate) struct Pending {
    /// El equipo al que se le pidió. Solo ese puede entregar el archivo.
    pub(crate) device: String,
    /// La conexión a la que se le pidió: si se corta (o se olvida el equipo), se corta la descarga.
    conn_id: u64,
    tx: oneshot::Sender<Response>,
    /// Plaza de descarga. Viaja con la respuesta y se libera cuando esta termina.
    slot: OwnedSemaphorePermit,
}

pub(crate) fn disposition(path: &str) -> HeaderValue {
    let name = path.rsplit('/').next().unwrap_or(path);
    let ascii: String = name
        .chars()
        .map(|c| match c {
            '"' | '\\' => '_',
            c if c.is_ascii_graphic() || c == ' ' => c,
            _ => '_',
        })
        .collect();
    let utf8 = utf8_percent_encode(name, NON_ALPHANUMERIC);
    HeaderValue::from_str(&format!(
        "attachment; filename=\"{ascii}\"; filename*=UTF-8''{utf8}"
    ))
    .unwrap_or(HeaderValue::from_static("attachment"))
}

/// Tipo real solo para lo que `<video>`, `<audio>` e `<img>` necesitan para reproducir.
/// Nunca html, svg, xml ni pdf: de lo demás se encarga `attachment` + `octet-stream`.
fn media_type(path: &str) -> Option<&'static str> {
    let (_, ext) = path.rsplit_once('.')?;
    Some(match ext.to_ascii_lowercase().as_str() {
        "mp4" | "m4v" => "video/mp4",
        "mov" => "video/quicktime",
        "webm" => "video/webm",
        "mp3" => "audio/mpeg",
        "m4a" => "audio/mp4",
        "aac" => "audio/aac",
        "wav" => "audio/wav",
        "ogg" | "oga" | "opus" => "audio/ogg",
        "flac" => "audio/flac",
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "gif" => "image/gif",
        "webp" => "image/webp",
        _ => return None,
    })
}

/// Manda el pedido al equipo y espera la respuesta que entregue por `/upload`.
async fn ask(
    state: &Shared,
    device: &str,
    fetch: Fetch,
    thumb: bool,
) -> Result<Response, Response> {
    let req_id = fetch.req_id.clone();
    let (tx, rx) = oneshot::channel();
    {
        let mut hub = state.lock().await;
        hub.pending.retain(|_, p| !p.tx.is_closed());
        let Some((orders, conn_id, proto)) = hub
            .conns
            .get(device)
            .map(|c| (c.orders.clone(), c.id, c.proto))
        else {
            return Err(if hub.devices.contains_key(device) {
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    tr!("that device is off", "ese equipo está apagado"),
                )
                    .into_response()
            } else {
                StatusCode::NOT_FOUND.into_response()
            });
        };
        // Un agente anterior no entiende el pedido de miniatura.
        if thumb && proto < 8 {
            return Err(StatusCode::NOT_IMPLEMENTED.into_response());
        }
        let slots = if thumb { &hub.thumb_slots } else { &hub.slots };
        let Ok(slot) = slots.clone().try_acquire_owned() else {
            return Err((
                StatusCode::SERVICE_UNAVAILABLE,
                tr!(
                    "too many downloads at once",
                    "demasiadas descargas a la vez"
                ),
            )
                .into_response());
        };
        let pending = Pending {
            device: device.to_owned(),
            conn_id,
            tx,
            slot,
        };
        hub.pending.insert(req_id.clone(), pending);
        let msg = if thumb {
            HubMsg::Thumb(fetch)
        } else {
            HubMsg::Fetch(fetch)
        };
        if orders.try_send(msg).is_err() {
            hub.pending.remove(&req_id);
            return Err(StatusCode::SERVICE_UNAVAILABLE.into_response());
        }
    }
    // Una miniatura puede tener que esperar turno en el equipo.
    let wait = if thumb { AGENT_WAIT * 3 } else { AGENT_WAIT };
    let Ok(Ok(res)) = timeout(wait, rx).await else {
        state.lock().await.pending.remove(&req_id);
        return Err((
            StatusCode::GATEWAY_TIMEOUT,
            tr!("that device does not answer", "ese equipo no contesta"),
        )
            .into_response());
    };
    Ok(res)
}

/// La miniatura de una foto, hecha por el equipo que la tiene.
pub(crate) async fn thumbnail(
    State(state): State<Shared>,
    Path((device, share, path)): Path<(String, String, String)>,
) -> Response {
    if validate_name(&device).is_err() || validate_share_name(&share).is_err() || !rel_ok(&path) {
        return StatusCode::FORBIDDEN.into_response();
    }
    // Aquí se espera turno: la cuadrícula pide muchas a la vez.
    let gate = state.lock().await.thumb_gate.clone();
    let Ok(_turn) = gate.acquire_owned().await else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let Some(req_id) = random_bytes::<16>().ok().map(|b| hex(&b)) else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let fetch = Fetch {
        req_id,
        share,
        path,
        range: None,
        if_range: None,
    };
    let res = match ask(&state, &device, fetch, true).await {
        Ok(res) => res,
        Err(res) => return res,
    };
    if res.status() != StatusCode::OK {
        return res.status().into_response();
    }
    // Lo que manda el equipo no es de fiar: con tope y solo si de verdad empieza como un JPEG.
    let Ok(data) = axum::body::to_bytes(res.into_body(), 256 << 10).await else {
        return StatusCode::BAD_GATEWAY.into_response();
    };
    if !data.starts_with(&[0xff, 0xd8]) {
        return StatusCode::BAD_GATEWAY.into_response();
    }
    (
        [
            (header::CONTENT_TYPE, "image/jpeg"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (
                header::CONTENT_SECURITY_POLICY,
                "sandbox; default-src 'none'",
            ),
            // Sin caché: `unshare` y salir tienen que cortar también las miniaturas.
            (header::CACHE_CONTROL, "no-store"),
        ],
        data,
    )
        .into_response()
}

pub(crate) async fn download(
    State(state): State<Shared>,
    Path((device, share, path)): Path<(String, String, String)>,
    headers: HeaderMap,
) -> Response {
    // axum ya ha decodificado los %2F y %2e: aquí se ve la ruta de verdad.
    if validate_name(&device).is_err() || validate_share_name(&share).is_err() || !rel_ok(&path) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let text = |name| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .filter(|v| v.len() <= 100)
            .map(str::to_owned)
    };
    // El If-Range lo comprueba el agente con el archivo abierto. Si viene algo que no se entiende,
    // no se pide trozo: mandarlo entero siempre es correcto.
    let if_range = text(header::IF_RANGE);
    let range = text(header::RANGE)
        .filter(|_| if_range.is_some() || !headers.contains_key(header::IF_RANGE));
    let Some(req_id) = random_bytes::<16>().ok().map(|b| hex(&b)) else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let fetch = Fetch {
        req_id,
        share,
        path: path.clone(),
        range,
        if_range: if_range.clone(),
    };
    let mut res = match ask(&state, &device, fetch, false).await {
        Ok(res) => res,
        Err(res) => return res,
    };
    // Un agente anterior ignora el If-Range pero cumple el Range: ese trozo puede ser de otra
    // versión del archivo, y pegarlo lo estropearía.
    if res.status() == StatusCode::PARTIAL_CONTENT
        && if_range.is_some_and(|tag| {
            res.headers()
                .get(header::ETAG)
                .is_none_or(|got| got.as_bytes() != tag.as_bytes())
        })
    {
        return StatusCode::BAD_GATEWAY.into_response();
    }
    let h = res.headers_mut();
    for (name, value) in [
        (
            header::CONTENT_TYPE,
            media_type(&path).unwrap_or("application/octet-stream"),
        ),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (
            header::CONTENT_SECURITY_POLICY,
            "sandbox; default-src 'none'",
        ),
        (header::ACCEPT_RANGES, "bytes"),
    ] {
        h.insert(name, HeaderValue::from_static(value));
    }
    h.insert(
        "cross-origin-resource-policy",
        HeaderValue::from_static("same-origin"),
    );
    h.insert(header::CONTENT_DISPOSITION, disposition(&path));
    res
}

pub(crate) async fn upload(
    State(state): State<Shared>,
    // El extractor identifica al equipo antes de leer ni un byte del cuerpo.
    AgentName(name, _): AgentName,
    Path(req_id): Path<String>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    if headers.contains_key(header::ORIGIN) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let pending = {
        let mut hub = state.lock().await;
        // Si el pedido era de otro equipo, no se toca: el verdadero todavía puede entregarlo.
        if hub.pending.get(&req_id).is_none_or(|p| p.device != name) {
            return StatusCode::NOT_FOUND.into_response();
        }
        // Sacarlo del mapa es lo que hace que un req_id valga una sola vez.
        hub.pending
            .remove(&req_id)
            .expect("acabamos de comprobar que está")
    };
    let Pending {
        device,
        conn_id,
        tx: reply,
        slot,
    } = pending;
    // La plaza es de esta función y no del cuerpo de la respuesta: un navegador que deja de leer
    // la suelta cuando esto se rinde (STALL), no cuando muere su conexión TCP.
    let _slot = slot;
    let status = headers
        .get(STATUS_HEADER)
        .and_then(|v| v.to_str().ok()?.parse::<u16>().ok())
        .filter(|s| UPLOAD_STATUSES.contains(s))
        .and_then(|s| StatusCode::from_u16(s).ok());
    let length = headers
        .get(header::CONTENT_LENGTH)
        .filter(|v| v.to_str().is_ok_and(|v| v.parse::<u64>().is_ok()));
    let (Some(status), Some(length)) = (status, length) else {
        let _ = reply.send(StatusCode::BAD_GATEWAY.into_response());
        return StatusCode::BAD_REQUEST.into_response();
    };

    // Como mucho 4 trozos en memoria: si el navegador va lento, se deja de leer del agente.
    let (tx, rx) = mpsc::channel::<Result<Bytes, axum::Error>>(4);
    let chunks = stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    });
    let mut res = Response::new(Body::from_stream(chunks));
    *res.status_mut() = status;
    res.headers_mut()
        .insert(header::CONTENT_LENGTH, length.clone());
    if let Some(tag) = headers.get(header::ETAG).filter(|v| v.len() <= 100) {
        res.headers_mut().insert(header::ETAG, tag.clone());
    }
    if let Some(range) = headers.get(header::CONTENT_RANGE) {
        res.headers_mut()
            .insert(header::CONTENT_RANGE, range.clone());
    }
    // El hub no la calcula ni la comprueba: pasa tal cual.
    if let Some(hash) = headers.get(HASH_HEADER).filter(|v| v.len() == 64) {
        res.headers_mut().insert(HASH_HEADER, hash.clone());
    }
    if reply.send(res).is_err() {
        return StatusCode::GONE.into_response();
    }

    let mut data = body.into_data_stream();
    let mut checked = tokio::time::Instant::now();
    let complete = loop {
        let item = match timeout(STALL, data.next()).await {
            Ok(Some(item)) => item,
            Ok(None) => break true,
            Err(_) => break false,
        };
        // Si el equipo se olvida (o se reconecta) a mitad de descarga, se corta aquí.
        if checked.elapsed() >= Duration::from_secs(1) {
            checked = tokio::time::Instant::now();
            if state
                .lock()
                .await
                .conns
                .get(&device)
                .is_none_or(|c| c.id != conn_id)
            {
                break false;
            }
        }
        let failed = item.is_err();
        if !matches!(timeout(STALL, tx.send(item)).await, Ok(Ok(()))) || failed {
            break false;
        }
    };
    // Si hemos parado antes de tiempo, cerrar la conexión hace que el agente deje de leer el disco.
    // Si no, se queda abierta para el siguiente archivo.
    if complete {
        StatusCode::NO_CONTENT.into_response()
    } else {
        ([(header::CONNECTION, "close")], StatusCode::NO_CONTENT).into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn solo_los_medios_tienen_tipo_propio() {
        assert_eq!(media_type("Vacaciones/X.MP4"), Some("video/mp4"));
        assert_eq!(media_type("a.mov"), Some("video/quicktime"));
        for p in [
            "a.html",
            "a.svg",
            "a.xml",
            "a.pdf",
            "a.htm",
            "a.xhtml",
            "sin_extension",
            "a.mp4.html",
        ] {
            assert_eq!(media_type(p), None, "{p}");
        }
    }

    use crate::testutil::*;
    use crate::{AgentMsg, Device};
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    async fn next_fetch(ws: &mut Client) -> Fetch {
        loop {
            if let Message::Text(t) = ws.next().await.unwrap().unwrap()
                && let Ok(HubMsg::Fetch(f)) = serde_json::from_str(&t)
            {
                return f;
            }
        }
    }

    /// Un equipo emparejado y conectado, y un navegador con sesión.
    async fn setup(home: &std::path::Path) -> (Shared, u16, Client, String, String) {
        let (state, port) = start(home).await;
        let cookie = cookie(&state, port).await;
        let token = pair(&state, "pc").await;
        let mut ws = ws(port, Some(&token)).await.unwrap();
        ws.send(Message::text(
            serde_json::to_string(&AgentMsg::Hello {
                proto: 0,
                info: None,
                hash: "h".into(),
                inbox: false,
                direct: false,
            })
            .unwrap(),
        ))
        .await
        .unwrap();
        while !state.lock().await.conns.contains_key("pc") {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        (state, port, ws, cookie, token)
    }

    #[test]
    fn nombre_de_descarga() {
        let value = disposition("x/a\"b\r\nñ.txt");
        let value = value.to_str().unwrap();
        assert!(
            value.contains("filename*=UTF-8''a%22b%0D%0A%C3%B1%2Etxt"),
            "{value}"
        );
        assert!(value.contains(r#"filename="a_b___.txt""#), "{value}");
    }

    #[test]
    fn rutas_malas_y_peticiones_de_otras_webs() {
        run(async {
            let t = tempfile::tempdir().unwrap();
            let (state, port) = start(t.path()).await;
            let cookie = cookie(&state, port).await;
            for path in [
                "/dl/pc/docs/../../etc/passwd",
                "/dl/pc/docs/..%2F..%2Fetc%2Fpasswd",
                "/dl/pc/docs/%2e%2e/secreto",
                "/dl/pc/docs/a%00b",
                "/dl/pc/docs/.env",
            ] {
                let res = http(port, "GET", path, &cookie, "").await;
                assert!(res.starts_with("http/1.1 403"), "{path}: {res}");
            }
            let cross = format!("{cookie}Sec-Fetch-Site: cross-site\r\n");
            let res = http(port, "GET", "/dl/pc/docs/a", &cross, "").await;
            assert!(res.starts_with("http/1.1 403"), "{res}");
            let res = http(port, "GET", "/dl/pc/docs/a", &cookie, "").await;
            assert!(res.starts_with("http/1.1 404"), "{res}");
            // Sin sesión no se llega ni a comprobar la ruta.
            let res = http(port, "GET", "/dl/pc/docs/a", "", "").await;
            assert!(res.starts_with("http/1.1 401"), "{res}");
        });
    }

    #[test]
    fn equipo_apagado() {
        run(async {
            let t = tempfile::tempdir().unwrap();
            let (state, port) = start(t.path()).await;
            let cookie = cookie(&state, port).await;
            let device = Device {
                hash: "h".into(),
                last_seen: 0,
                shares: Default::default(),
                on_hub: false,
            };
            state.lock().await.devices.insert("pc".into(), device);
            let res = http(port, "GET", "/dl/pc/docs/a", &cookie, "").await;
            assert!(res.starts_with("http/1.1 503"), "{res}");
        });
    }

    #[test]
    fn puente_y_req_id_de_un_solo_uso() {
        run(async {
            let t = tempfile::tempdir().unwrap();
            let (state, port, mut ws, cookie, token) = setup(t.path()).await;
            let otro = pair(&state, "otro").await;
            let sent = cookie.clone();
            let browser =
                tokio::spawn(
                    async move { http(port, "GET", "/dl/pc/docs/a.html", &sent, "").await },
                );
            let f = next_fetch(&mut ws).await;
            assert_eq!(
                (f.share.as_str(), f.path.as_str(), f.req_id.len()),
                ("docs", "a.html", 32)
            );
            let upload = format!("/upload/{}", f.req_id);
            let auth = |t: &str| format!("x-rede-status: 200\r\nAuthorization: Bearer {t}\r\n");

            let res = http(
                port,
                "POST",
                &upload,
                &format!("{}Origin: http://evil.example\r\n", auth(&token)),
                "malo",
            )
            .await;
            assert!(res.starts_with("http/1.1 403"), "{res}");
            let res = http(port, "POST", &upload, "x-rede-status: 200\r\n", "malo").await;
            assert!(res.starts_with("http/1.1 401"), "sin pase: {res}");
            // Otro equipo, con su pase de verdad, no puede entregar este pedido…
            let res = http(port, "POST", &upload, &auth(&otro), "falso").await;
            assert!(res.starts_with("http/1.1 404"), "otro equipo: {res}");
            // …y eso no lo ha gastado: el equipo verdadero todavía puede.
            let res = http(port, "POST", &upload, &auth(&token), "hola").await;
            assert!(res.starts_with("http/1.1 204"), "{res}");
            let got = browser.await.unwrap();
            for needle in [
                "http/1.1 200",
                "\r\n\r\nhola",
                "x-content-type-options: nosniff",
                "content-security-policy: sandbox",
                "cross-origin-resource-policy: same-origin",
                "content-type: application/octet-stream",
                "content-disposition: attachment",
            ] {
                assert!(got.contains(needle), "falta {needle}: {got}");
            }
            let res = http(port, "POST", &upload, &auth(&token), "otra").await;
            assert!(res.starts_with("http/1.1 404"), "{res}");
        });
    }

    #[test]
    fn agente_que_no_contesta() {
        run(async {
            let t = tempfile::tempdir().unwrap();
            let (state, port, _ws, cookie, _token) = setup(t.path()).await;
            let res = http(port, "GET", "/dl/pc/docs/a", &cookie, "").await;
            assert!(res.starts_with("http/1.1 504"), "{res}");
            let hub = state.lock().await;
            assert!(hub.pending.is_empty());
            assert_eq!(hub.slots.available_permits(), MAX_DOWNLOADS);
        });
    }
}
