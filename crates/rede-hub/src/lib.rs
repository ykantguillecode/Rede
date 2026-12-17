//! Hub: recuerda qué equipos hay, qué comparten y cuándo dieron señales de vida.

use axum::extract::{DefaultBodyLimit, Request, State};
use axum::http::{StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use rede_core::config::{self, validate_name, write_atomic};
use rede_core::path::rel_ok;
use rede_core::protocol::{Beat, Shares};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::io::{self, ErrorKind};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::Mutex;

const OFFLINE_AFTER: Duration = Duration::from_secs(35);

#[derive(Serialize, Deserialize, Clone)]
struct Device {
    last_seen: u64,
    shares: Shares,
}

struct Hub {
    devices: BTreeMap<String, Device>,
    /// Solo en memoria: tras reiniciar, nadie está encendido hasta que vuelva a llamar.
    seen: HashMap<String, Instant>,
    file: PathBuf,
}

type Shared = Arc<Mutex<Hub>>;

fn load(file: PathBuf) -> io::Result<Shared> {
    let devices = match std::fs::read(&file) {
        // Un archivo corrupto es un error: arrancar vacío acabaría sobrescribiéndolo.
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| {
            io::Error::new(ErrorKind::InvalidData, format!("{}: {e}", file.display()))
        })?,
        Err(e) if e.kind() == ErrorKind::NotFound => BTreeMap::new(),
        Err(e) => return Err(e),
    };
    Ok(Arc::new(Mutex::new(Hub {
        devices,
        seen: HashMap::new(),
        file,
    })))
}

fn is_online(last: Option<Instant>, now: Instant) -> bool {
    last.is_some_and(|t| now.duration_since(t) < OFFLINE_AFTER)
}

fn valid(beat: &Beat) -> bool {
    validate_name(&beat.name).is_ok()
        && beat.shares.iter().all(|(name, files)| {
            validate_name(name).is_ok() && files.iter().all(|f| rel_ok(&f.path))
        })
}

async fn heartbeat(State(state): State<Shared>, Json(beat): Json<Beat>) -> Response {
    if !valid(&beat) {
        return (StatusCode::BAD_REQUEST, "nombre o ruta no válidos").into_response();
    }
    // El mutex se mantiene durante la escritura: así no hay dos guardados a la vez.
    let mut hub = state.lock().await;
    let last_seen = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let changed = hub.devices.get(&beat.name).map(|d| &d.shares) != Some(&beat.shares);
    if changed {
        // Primero a disco y luego a memoria: si falla, el siguiente latido lo reintenta.
        let mut next = hub.devices.clone();
        next.insert(
            beat.name.clone(),
            Device {
                last_seen,
                shares: beat.shares,
            },
        );
        let file = hub.file.clone();
        let saved = tokio::task::spawn_blocking(move || {
            write_atomic(&file, &serde_json::to_vec(&next)?)?;
            Ok::<_, io::Error>(next)
        })
        .await
        .map_err(io::Error::other)
        .and_then(|r| r);
        match saved {
            Ok(next) => hub.devices = next,
            Err(e) => {
                eprintln!("no puedo guardar el índice: {e}");
                return StatusCode::INTERNAL_SERVER_ERROR.into_response();
            }
        }
    } else if let Some(d) = hub.devices.get_mut(&beat.name) {
        d.last_seen = last_seen;
    }
    hub.seen.insert(beat.name, Instant::now());
    StatusCode::NO_CONTENT.into_response()
}

#[derive(Serialize)]
struct DeviceView {
    name: String,
    online: bool,
    last_seen: u64,
    shares: Shares,
}

async fn devices(State(state): State<Shared>) -> Json<Vec<DeviceView>> {
    let hub = state.lock().await;
    let now = Instant::now();
    Json(
        hub.devices
            .iter()
            .map(|(name, d)| DeviceView {
                name: name.clone(),
                online: is_online(hub.seen.get(name).copied(), now),
                last_seen: d.last_seen,
                shares: d.shares.clone(),
            })
            .collect(),
    )
}

fn router(state: Shared, port: u16) -> Router {
    let allowed = [format!("127.0.0.1:{port}"), format!("localhost:{port}")];
    Router::new()
        .route("/api/heartbeat", post(heartbeat))
        .route("/api/devices", get(devices))
        .layer(DefaultBodyLimit::max(32 << 20))
        // Contra DNS rebinding: una web maliciosa puede apuntar su dominio a 127.0.0.1,
        // pero el navegador seguirá mandando ese dominio en la cabecera Host.
        .layer(middleware::from_fn(move |req: Request, next: Next| {
            let ok = req
                .headers()
                .get(header::HOST)
                .and_then(|h| h.to_str().ok())
                .is_some_and(|h| allowed.iter().any(|a| a == h));
            async move {
                if ok {
                    next.run(req).await
                } else {
                    StatusCode::FORBIDDEN.into_response()
                }
            }
        }))
        .with_state(state)
}

pub async fn serve(port: u16) -> io::Result<()> {
    let home = config::rede_home()?;
    drop(config::lock(&home)?); // crea la carpeta con sus permisos
    let state = load(home.join("hub.json"))?;
    // Fijo en loopback hasta que exista auth (fase 4).
    let listener = tokio::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], port))).await?;
    println!("hub escuchando en http://127.0.0.1:{port} (Ctrl-C para parar)");
    axum::serve(listener, router(state, port))
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::{Body, to_bytes};
    use tower::ServiceExt;

    async fn call(state: &Shared, host: &str, beat: Option<&str>) -> (StatusCode, String) {
        let req = Request::builder().header("host", host);
        let req = match beat {
            Some(json) => req
                .method("POST")
                .uri("/api/heartbeat")
                .header("content-type", "application/json")
                .body(Body::from(json.to_owned())),
            None => req.uri("/api/devices").body(Body::empty()),
        };
        let res = router(state.clone(), 7070)
            .oneshot(req.unwrap())
            .await
            .unwrap();
        let status = res.status();
        let body = to_bytes(res.into_body(), 1 << 20).await.unwrap();
        (status, String::from_utf8(body.to_vec()).unwrap())
    }

    fn run(f: impl Future<Output = ()>) {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(f);
    }

    const HOST: &str = "127.0.0.1:7070";
    const BEAT: &str = r#"{"name":"mac","shares":{"docs":[{"path":"a.txt","size":4,"mtime":0}]}}"#;

    #[test]
    fn latido_listado_y_reinicio() {
        run(async {
            let t = tempfile::tempdir().unwrap();
            let file = t.path().join("hub.json");
            let state = load(file.clone()).unwrap();
            assert_eq!(
                call(&state, HOST, Some(BEAT)).await.0,
                StatusCode::NO_CONTENT
            );
            let (_, body) = call(&state, HOST, None).await;
            assert!(
                body.contains(r#""online":true"#) && body.contains("a.txt"),
                "{body}"
            );
            let restarted = load(file).unwrap();
            let (_, body) = call(&restarted, HOST, None).await;
            assert!(
                body.contains(r#""online":false"#) && body.contains("a.txt"),
                "{body}"
            );
        });
    }

    #[test]
    fn rechaza_host_ajeno() {
        run(async {
            let state = load(PathBuf::from("/no/existe/hub.json")).unwrap();
            for host in ["evil.example", "evil.example:7070"] {
                assert_eq!(call(&state, host, None).await.0, StatusCode::FORBIDDEN);
                assert_eq!(
                    call(&state, host, Some(BEAT)).await.0,
                    StatusCode::FORBIDDEN
                );
            }
        });
    }

    #[test]
    fn rechaza_nombres_y_rutas_malas() {
        run(async {
            let t = tempfile::tempdir().unwrap();
            let state = load(t.path().join("hub.json")).unwrap();
            for bad in [
                BEAT.replace("mac", "../mac"),
                BEAT.replace("docs", "a/b"),
                BEAT.replace("a.txt", "../x"),
            ] {
                assert_eq!(
                    call(&state, HOST, Some(&bad)).await.0,
                    StatusCode::BAD_REQUEST
                );
            }
            assert_eq!(call(&state, HOST, None).await.1, "[]");
        });
    }

    /// Cualquier web puede hacer POST a 127.0.0.1 con text/plain. Exigir application/json
    /// obliga al navegador a pedir permiso antes (preflight), y no se lo damos.
    #[test]
    fn rechaza_post_sin_content_type_json() {
        run(async {
            let t = tempfile::tempdir().unwrap();
            let state = load(t.path().join("hub.json")).unwrap();
            let req = Request::post("/api/heartbeat")
                .header("host", HOST)
                .header("content-type", "text/plain")
                .body(Body::from(BEAT))
                .unwrap();
            let res = router(state.clone(), 7070).oneshot(req).await.unwrap();
            assert_eq!(res.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
            assert_eq!(call(&state, HOST, None).await.1, "[]");
        });
    }

    #[test]
    fn indice_corrupto_no_arranca() {
        let t = tempfile::tempdir().unwrap();
        let file = t.path().join("hub.json");
        std::fs::write(&file, "{a medias").unwrap();
        assert!(load(file).is_err());
    }

    #[test]
    fn gris_a_los_35_segundos() {
        let t = Instant::now();
        assert!(is_online(Some(t), t + Duration::from_secs(34)));
        assert!(!is_online(Some(t), t + Duration::from_secs(36)));
        assert!(!is_online(None, t));
    }
}
