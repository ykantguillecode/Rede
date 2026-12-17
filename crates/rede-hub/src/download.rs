//! Puente de descargas: el navegador pide por `/dl`, el agente entrega por `/upload`
//! y el hub conecta un cuerpo con el otro sin guardar nada.

use super::{Shared, rel_ok, validate_name};
use axum::body::{Body, Bytes};
use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use futures_util::{StreamExt, stream};
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use rede_core::protocol::{Fetch, HubMsg};
use std::time::Duration;
use tokio::sync::{OwnedSemaphorePermit, mpsc, oneshot};
use tokio::time::timeout;

// Pensado para una Raspberry.
pub(crate) const MAX_DOWNLOADS: usize = 8;
const AGENT_WAIT: Duration = Duration::from_millis(if cfg!(test) { 500 } else { 10_000 });
const STALL: Duration = Duration::from_secs(30);

pub(crate) struct Pending {
    tx: oneshot::Sender<Response>,
    /// Plaza de descarga. Viaja con la respuesta y se libera cuando esta termina.
    slot: OwnedSemaphorePermit,
}

/// Aleatorio de 128 bits: quien lo adivinase podría colar otro archivo en la descarga.
fn request_id() -> Option<String> {
    let mut buf = [0u8; 16];
    getrandom::fill(&mut buf).ok()?;
    Some(format!("{:032x}", u128::from_ne_bytes(buf)))
}

fn disposition(path: &str) -> HeaderValue {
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

pub(crate) async fn download(
    State(state): State<Shared>,
    Path((device, share, path)): Path<(String, String, String)>,
    headers: HeaderMap,
) -> Response {
    // axum ya ha decodificado los %2F y %2e: aquí se ve la ruta de verdad.
    if validate_name(&device).is_err() || validate_name(&share).is_err() || !rel_ok(&path) {
        return StatusCode::FORBIDDEN.into_response();
    }
    // Sin ETag no podemos cumplir un If-Range, y entonces lo correcto es mandar el archivo entero.
    let range = headers
        .get(header::RANGE)
        .filter(|_| !headers.contains_key(header::IF_RANGE))
        .and_then(|v| v.to_str().ok())
        .filter(|v| v.len() <= 100)
        .map(str::to_owned);
    let Some(req_id) = request_id() else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let (tx, rx) = oneshot::channel();
    {
        let mut hub = state.lock().await;
        hub.pending.retain(|_, p| !p.tx.is_closed());
        let Some(orders) = hub.conns.get(&device).map(|c| c.orders.clone()) else {
            return if hub.devices.contains_key(&device) {
                (StatusCode::SERVICE_UNAVAILABLE, "ese equipo está apagado").into_response()
            } else {
                StatusCode::NOT_FOUND.into_response()
            };
        };
        let Ok(slot) = hub.slots.clone().try_acquire_owned() else {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                "demasiadas descargas a la vez",
            )
                .into_response();
        };
        hub.pending.insert(req_id.clone(), Pending { tx, slot });
        let fetch = Fetch {
            req_id: req_id.clone(),
            share,
            path: path.clone(),
            range,
        };
        if orders.try_send(HubMsg::Fetch(fetch)).is_err() {
            hub.pending.remove(&req_id);
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
    }
    let Ok(Ok(mut res)) = timeout(AGENT_WAIT, rx).await else {
        state.lock().await.pending.remove(&req_id);
        return (StatusCode::GATEWAY_TIMEOUT, "ese equipo no contesta").into_response();
    };
    let h = res.headers_mut();
    for (name, value) in [
        (header::CONTENT_TYPE, "application/octet-stream"),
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
    Path(req_id): Path<String>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    if headers.contains_key(header::ORIGIN) {
        return StatusCode::FORBIDDEN.into_response();
    }
    // Sacarlo del mapa es lo que hace que un req_id valga una sola vez.
    let Some(pending) = state.lock().await.pending.remove(&req_id) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let status = headers
        .get("x-rede-status")
        .and_then(|v| v.to_str().ok()?.parse::<u16>().ok())
        .filter(|s| [200, 206, 403, 404, 416].contains(s))
        .and_then(|s| StatusCode::from_u16(s).ok());
    let length = headers
        .get(header::CONTENT_LENGTH)
        .filter(|v| v.to_str().is_ok_and(|v| v.parse::<u64>().is_ok()));
    let (Some(status), Some(length)) = (status, length) else {
        let _ = pending.tx.send(StatusCode::BAD_GATEWAY.into_response());
        return StatusCode::BAD_REQUEST.into_response();
    };

    // Como mucho 4 trozos en memoria: si el navegador va lento, se deja de leer del agente.
    let (tx, rx) = mpsc::channel::<Result<Bytes, axum::Error>>(4);
    let chunks = stream::unfold((rx, pending.slot), |(mut rx, slot)| async move {
        rx.recv().await.map(|item| (item, (rx, slot)))
    });
    let mut res = Response::new(Body::from_stream(chunks));
    *res.status_mut() = status;
    res.headers_mut()
        .insert(header::CONTENT_LENGTH, length.clone());
    if let Some(range) = headers.get(header::CONTENT_RANGE) {
        res.headers_mut()
            .insert(header::CONTENT_RANGE, range.clone());
    }
    if pending.tx.send(res).is_err() {
        return StatusCode::GONE.into_response();
    }

    // shortcut: un navegador que deja de leer sin cerrar retiene su plaza, hyper no tiene
    // timeout de escritura. El agente sí se libera aquí.
    let mut data = body.into_data_stream();
    while let Ok(Some(item)) = timeout(STALL, data.next()).await {
        let failed = item.is_err();
        if !matches!(timeout(STALL, tx.send(item)).await, Ok(Ok(()))) || failed {
            break;
        }
    }
    // Si hemos parado antes de tiempo, cerrar la conexión hace que el agente deje de leer el disco.
    ([(header::CONNECTION, "close")], StatusCode::NO_CONTENT).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{load, router};
    use futures_util::SinkExt;
    use rede_core::protocol::AgentMsg;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};
    use tokio_tungstenite::tungstenite::Message;
    use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};

    fn run(f: impl Future<Output = ()>) {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            timeout(Duration::from_secs(20), f)
                .await
                .expect("test colgado")
        });
    }

    async fn start(dir: &std::path::Path) -> (Shared, u16) {
        let state = load(dir.to_owned()).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let app = router(state.clone(), port);
        tokio::spawn(async move { axum::serve(listener, app).await });
        (state, port)
    }

    async fn http(port: u16, method: &str, path: &str, extra: &str, body: &str) -> String {
        let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let req = format!(
            "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\
             Content-Length: {}\r\n{extra}\r\n{body}",
            body.len()
        );
        s.write_all(req.as_bytes()).await.unwrap();
        let mut out = Vec::new();
        let _ = s.read_to_end(&mut out).await;
        String::from_utf8_lossy(&out).to_lowercase()
    }

    type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;

    async fn fake_agent(state: &Shared, port: u16) -> Ws {
        let (mut ws, _) = connect_async(format!("ws://127.0.0.1:{port}/api/agent"))
            .await
            .unwrap();
        let hello = AgentMsg::Hello {
            name: "pc".into(),
            hash: "h".into(),
        };
        ws.send(Message::text(serde_json::to_string(&hello).unwrap()))
            .await
            .unwrap();
        while !state.lock().await.conns.contains_key("pc") {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        ws
    }

    async fn next_fetch(ws: &mut Ws) -> Fetch {
        loop {
            if let Message::Text(t) = ws.next().await.unwrap().unwrap()
                && let Ok(HubMsg::Fetch(f)) = serde_json::from_str(&t)
            {
                return f;
            }
        }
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
            let (_state, port) = start(t.path()).await;
            for path in [
                "/dl/pc/docs/../../etc/passwd",
                "/dl/pc/docs/..%2F..%2Fetc%2Fpasswd",
                "/dl/pc/docs/%2e%2e/secreto",
                "/dl/pc/docs/a%00b",
                "/dl/pc/docs/.env",
            ] {
                let res = http(port, "GET", path, "", "").await;
                assert!(res.starts_with("http/1.1 403"), "{path}: {res}");
            }
            let res = http(
                port,
                "GET",
                "/dl/pc/docs/a",
                "Sec-Fetch-Site: cross-site\r\n",
                "",
            )
            .await;
            assert!(res.starts_with("http/1.1 403"), "{res}");
            let res = http(port, "GET", "/dl/pc/docs/a", "", "").await;
            assert!(res.starts_with("http/1.1 404"), "{res}");
        });
    }

    #[test]
    fn equipo_apagado() {
        run(async {
            let t = tempfile::tempdir().unwrap();
            std::fs::write(
                t.path().join("pc.json"),
                r#"{"hash":"h","last_seen":0,"shares":{}}"#,
            )
            .unwrap();
            let (_state, port) = start(t.path()).await;
            let res = http(port, "GET", "/dl/pc/docs/a", "", "").await;
            assert!(res.starts_with("http/1.1 503"), "{res}");
        });
    }

    #[test]
    fn puente_y_req_id_de_un_solo_uso() {
        run(async {
            let t = tempfile::tempdir().unwrap();
            let (state, port) = start(t.path()).await;
            let mut ws = fake_agent(&state, port).await;
            let browser = tokio::spawn(http(port, "GET", "/dl/pc/docs/a.html", "", ""));
            let f = next_fetch(&mut ws).await;
            assert_eq!(
                (f.share.as_str(), f.path.as_str(), f.req_id.len()),
                ("docs", "a.html", 32)
            );
            let upload = format!("/upload/{}", f.req_id);
            let ok = "x-rede-status: 200\r\n";
            let res = http(
                port,
                "POST",
                &upload,
                "Origin: http://evil.example\r\n",
                "malo",
            )
            .await;
            assert!(res.starts_with("http/1.1 403"), "{res}");
            let res = http(port, "POST", &upload, ok, "hola").await;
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
            let res = http(port, "POST", &upload, ok, "otra").await;
            assert!(res.starts_with("http/1.1 404"), "{res}");
        });
    }

    #[test]
    fn agente_que_no_contesta() {
        run(async {
            let t = tempfile::tempdir().unwrap();
            let (state, port) = start(t.path()).await;
            let _ws = fake_agent(&state, port).await;
            let res = http(port, "GET", "/dl/pc/docs/a", "", "").await;
            assert!(res.starts_with("http/1.1 504"), "{res}");
            let hub = state.lock().await;
            assert!(hub.pending.is_empty());
            assert_eq!(hub.slots.available_permits(), MAX_DOWNLOADS);
        });
    }
}
