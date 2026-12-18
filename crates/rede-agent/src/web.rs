//! Lo que la app usa para mirar los archivos del hub: las mismas rutas que la web, con la misma
//! contraseña y sesión, y siempre por TLS con la huella fijada (nunca a un hub sin comprobar).

use crate::tls;
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::{Bytes, Incoming};
use hyper::{Method, Response, StatusCode, header};
use hyper_util::rt::TokioIo;
use rede_core::tr;
use serde::de::DeserializeOwned;
use std::io::{self, ErrorKind};
use std::path::Path;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::time::timeout;

/// Lo más que se espera sin recibir nada. El hub aguarda a que el otro equipo empiece a enviar.
const SILENCE: Duration = Duration::from_secs(70);

/// Dónde está el hub y qué huella tiene que presentar.
#[derive(Clone)]
pub struct Target {
    pub addr: String,
    pub pin: [u8; 32],
}

fn silent() -> io::Error {
    io::Error::new(
        ErrorKind::TimedOut,
        tr!("the hub does not answer", "el hub no contesta"),
    )
}

fn refused(status: StatusCode) -> io::Error {
    let (kind, message) = match status.as_u16() {
        401 => (
            ErrorKind::PermissionDenied,
            tr!("sign in again", "vuelve a entrar"),
        ),
        403 | 404 => (
            ErrorKind::NotFound,
            tr!("that is no longer shared", "eso ya no se comparte"),
        ),
        429 => (
            ErrorKind::Other,
            tr!(
                "too many at once or too many attempts: wait a moment",
                "demasiadas cosas a la vez o demasiados intentos: espera un poco"
            ),
        ),
        503 => (
            ErrorKind::NotConnected,
            tr!(
                "that device is off, or the hub has no password yet",
                "ese equipo está apagado, o el hub aún no tiene contraseña"
            ),
        ),
        s => (
            ErrorKind::Other,
            tr!("the hub answered {s}", "el hub contestó {s}"),
        ),
    };
    io::Error::new(kind, message)
}

async fn request(
    target: &Target,
    method: Method,
    path: &str,
    cookie: &str,
    body: String,
) -> io::Result<Response<Incoming>> {
    let (stream, _) = tls::connect(&target.addr, Some(target.pin)).await?;
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .map_err(io::Error::other)?;
    tokio::spawn(connection);
    let mut request = hyper::Request::builder()
        .method(method)
        .uri(path)
        .header(header::HOST, &target.addr);
    if !cookie.is_empty() {
        request = request.header(header::COOKIE, cookie);
    }
    if !body.is_empty() {
        request = request.header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
    }
    let request = request
        .body(Full::new(Bytes::from(body)))
        .map_err(io::Error::other)?;
    timeout(SILENCE, sender.send_request(request))
        .await
        .map_err(|_| silent())?
        .map_err(io::Error::other)
}

/// Cada byte fuera de lo seguro va como `%XX`: los nombres de archivo pueden llevar de todo.
pub fn encode(text: &str) -> String {
    text.bytes()
        .map(|b| match b {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                char::from(b).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// Entra con la contraseña del hub y devuelve la cookie de la sesión.
pub async fn login(target: &Target, password: &str) -> io::Result<String> {
    let body = format!("password={}", encode(password));
    let response = request(target, Method::POST, "/login", "", body).await?;
    if response.status() == StatusCode::UNAUTHORIZED {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            tr!("wrong hub password", "la contraseña del hub no es esa"),
        ));
    }
    response
        .headers()
        .get(header::SET_COOKIE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .map(str::to_owned)
        .ok_or_else(|| refused(response.status()))
}

pub async fn logout(target: &Target, cookie: &str) -> io::Result<()> {
    request(target, Method::POST, "/logout", cookie, String::new())
        .await
        .map(drop)
}

/// Pide datos (la lista de equipos o de archivos), sin aceptar más de `limit` bytes.
pub async fn get_json<T: DeserializeOwned>(
    target: &Target,
    cookie: &str,
    path: &str,
    limit: usize,
) -> io::Result<T> {
    let response = request(target, Method::GET, path, cookie, String::new()).await?;
    if response.status() != StatusCode::OK {
        return Err(refused(response.status()));
    }
    let body = timeout(SILENCE, Limited::new(response.into_body(), limit).collect())
        .await
        .map_err(|_| silent())?
        .map_err(|e| io::Error::other(e.to_string()))?;
    Ok(serde_json::from_slice(&body.to_bytes())?)
}

/// Descarga a `to`, trozo a trozo y pasando por `to.part`: a medias no queda un archivo que
/// parezca entero.
pub async fn download(
    target: &Target,
    cookie: &str,
    path: &str,
    to: &Path,
    mut progress: impl FnMut(u64),
) -> io::Result<u64> {
    let response = request(target, Method::GET, path, cookie, String::new()).await?;
    if response.status() != StatusCode::OK {
        return Err(refused(response.status()));
    }
    let mut name = to.file_name().unwrap_or_default().to_owned();
    name.push(".part");
    let part = to.with_file_name(name);
    // `create_new` no sigue un enlace que alguien haya dejado con ese nombre.
    let _ = tokio::fs::remove_file(&part).await;
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&part)
        .await?;
    let mut body = response.into_body();
    let mut total = 0u64;
    let written = async {
        while let Some(frame) = timeout(SILENCE, body.frame()).await.map_err(|_| silent())? {
            // Un cuerpo cortado antes de tiempo sale aquí como error.
            if let Ok(data) = frame.map_err(io::Error::other)?.into_data() {
                file.write_all(&data).await?;
                total += data.len() as u64;
                progress(total);
            }
        }
        file.flush().await?;
        tokio::fs::rename(&part, to).await
    }
    .await;
    match written {
        Ok(()) => Ok(total),
        Err(e) => {
            let _ = tokio::fs::remove_file(&part).await;
            Err(e)
        }
    }
}
