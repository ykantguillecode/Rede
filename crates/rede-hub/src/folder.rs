//! Una carpeta entera en un `.zip`, montado al vuelo. Cada archivo se pide por la descarga de
//! siempre (mismas comprobaciones y `unshare` al momento) y pasa sin guardarse. Sin comprimir:
//! fotos y vídeos no encogen y la Pi lo pagaría. Si algo se corta, el zip queda a medias con error:
//! nunca parece completo.

use super::{Shared, download, rel_ok, session_id, validate_name, validate_share_name};
use axum::body::{Body, Bytes};
use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use futures_util::{StreamExt, stream};
use rede_core::auth::sha256;
use rede_core::protocol::FileEntry;
use rede_core::tr;
use std::io::{self, Write};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::time::{Instant, sleep, timeout};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

/// Cada uno ocupa además una plaza de descarga mientras pide un archivo.
pub(crate) const MAX_ZIPS: usize = 2;
/// Cuánto se espera a que haya plaza, y a que el navegador siga leyendo.
const PATIENCE: Duration = Duration::from_secs(30);

type Out = mpsc::Sender<io::Result<Bytes>>;

/// Lo que `ZipWriter` va escribiendo, hasta que se manda.
#[derive(Clone, Default)]
struct Buffer(Arc<Mutex<Vec<u8>>>);

impl Write for Buffer {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

async fn flush(buffer: &Buffer, out: &Out) -> io::Result<()> {
    let data = std::mem::take(&mut *buffer.0.lock().unwrap_or_else(PoisonError::into_inner));
    if data.is_empty() {
        return Ok(());
    }
    match timeout(PATIENCE, out.send(Ok(data.into()))).await {
        Ok(Ok(())) => Ok(()),
        _ => Err(io::ErrorKind::BrokenPipe.into()),
    }
}

fn options(size: u64, mtime: i64) -> SimpleFileOptions {
    let options = SimpleFileOptions::default()
        .compression_method(CompressionMethod::Stored)
        .large_file(size >= u64::from(u32::MAX));
    let date = time::OffsetDateTime::from_unix_timestamp(mtime)
        .ok()
        .and_then(|d| {
            zip::DateTime::from_date_and_time(
                u16::try_from(d.year()).ok()?,
                d.month().into(),
                d.day(),
                d.hour(),
                d.minute(),
                d.second(),
            )
            .ok()
        });
    match date {
        Some(date) => options.last_modified_time(date),
        None => options,
    }
}

/// El archivo por la descarga normal, esperando si el hub está ocupado.
async fn fetch(state: &Shared, device: &str, share: &str, path: &str) -> Response {
    let give_up = Instant::now() + PATIENCE;
    loop {
        let parts = Path((device.to_owned(), share.to_owned(), path.to_owned()));
        let res = download::download(State(state.clone()), parts, HeaderMap::new()).await;
        if res.status() != StatusCode::SERVICE_UNAVAILABLE || Instant::now() >= give_up {
            return res;
        }
        sleep(Duration::from_millis(500)).await;
    }
}

#[allow(clippy::too_many_arguments)]
async fn write_zip(
    state: Shared,
    device: String,
    share: String,
    session: [u8; 32],
    skip: usize,
    top: String,
    files: Vec<FileEntry>,
    out: &Out,
) -> io::Result<()> {
    let buffer = Buffer::default();
    let mut zip = ZipWriter::new_stream(buffer.clone());
    let mut missing = String::new();
    for file in files {
        // Salir o cambiar la contraseña tiene que cortar un zip que puede durar horas.
        if !state.lock().await.sessions.contains_key(&session) {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let res = fetch(&state, &device, &share, &file.path).await;
        // Dejado de compartir o borrado desde que se hizo la lista.
        if matches!(res.status(), StatusCode::FORBIDDEN | StatusCode::NOT_FOUND) {
            missing.push_str(&file.path);
            missing.push('\n');
            continue;
        }
        let length = res
            .headers()
            .get(header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok()?.parse::<u64>().ok());
        let (StatusCode::OK, Some(length)) = (res.status(), length) else {
            return Err(io::Error::other(format!("{}: {}", file.path, res.status())));
        };
        let name = format!("{top}/{}", &file.path[skip..]);
        zip.start_file(name, options(length, file.mtime))?;
        let mut body = res.into_body().into_data_stream();
        let mut got = 0;
        while let Some(chunk) = body.next().await {
            let chunk = chunk.map_err(io::Error::other)?;
            got += chunk.len() as u64;
            zip.write_all(&chunk)?;
            flush(&buffer, out).await?;
        }
        // Si el equipo se cae a mitad, el cuerpo acaba sin error: se nota en la cuenta.
        if got != length {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
    }
    if !missing.is_empty() {
        let name = tr!("NOT-INCLUDED.txt", "NO-INCLUIDOS.txt");
        zip.start_file(format!("{top}/{name}"), options(0, 0))?;
        zip.write_all(missing.as_bytes())?;
    }
    zip.finish()?;
    flush(&buffer, out).await
}

pub(crate) async fn share(
    state: State<Shared>,
    Path((device, share)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    archive(state.0, &headers, device, share, None).await
}

pub(crate) async fn folder(
    state: State<Shared>,
    Path((device, share, dir)): Path<(String, String, String)>,
    headers: HeaderMap,
) -> Response {
    archive(state.0, &headers, device, share, Some(dir)).await
}

async fn archive(
    state: Shared,
    headers: &HeaderMap,
    device: String,
    share: String,
    dir: Option<String>,
) -> Response {
    let Some(session) = session_id(headers).map(|id| sha256(&id)) else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    if validate_name(&device).is_err()
        || validate_share_name(&share).is_err()
        || dir.as_deref().is_some_and(|d| !rel_ok(d))
    {
        return StatusCode::FORBIDDEN.into_response();
    }
    let prefix = dir.as_deref().map_or_else(String::new, |d| format!("{d}/"));
    let (shares, slot) = {
        let hub = state.lock().await;
        let Some(known) = hub.devices.get(&device) else {
            return StatusCode::NOT_FOUND.into_response();
        };
        if !hub.conns.contains_key(&device) {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                tr!("that device is off", "ese equipo está apagado"),
            )
                .into_response();
        }
        let Ok(slot) = hub.zip_slots.clone().try_acquire_owned() else {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                tr!(
                    "too many downloads at once",
                    "demasiadas descargas a la vez"
                ),
            )
                .into_response();
        };
        (known.shares.clone(), slot)
    };
    let files: Vec<FileEntry> = shares
        .get(&share)
        .into_iter()
        .flatten()
        .filter(|f| f.path.starts_with(&prefix))
        .cloned()
        .collect();
    if files.is_empty() {
        return StatusCode::NOT_FOUND.into_response();
    }
    let top = dir
        .as_deref()
        .and_then(|d| d.rsplit('/').next())
        .unwrap_or(&share)
        .to_owned();
    let disposition = download::disposition(&format!("{top}.zip"));

    let (out, rx) = mpsc::channel::<io::Result<Bytes>>(4);
    tokio::spawn(async move {
        let _slot = slot;
        let done = write_zip(
            state,
            device,
            share,
            session,
            prefix.len(),
            top,
            files,
            &out,
        )
        .await;
        if let Err(e) = done {
            // El cuerpo termina con error: el navegador no lo da por bueno.
            let _ = timeout(PATIENCE, out.send(Err(e))).await;
        }
    });
    let body = stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    });
    let mut res = Response::new(Body::from_stream(body));
    let h = res.headers_mut();
    for (name, value) in [
        (header::CONTENT_TYPE, "application/zip"),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (
            header::CONTENT_SECURITY_POLICY,
            "sandbox; default-src 'none'",
        ),
        (header::CACHE_CONTROL, "no-store"),
    ] {
        h.insert(name, HeaderValue::from_static(value));
    }
    h.insert(header::CONTENT_DISPOSITION, disposition);
    res
}
