//! Lo que la app usa para mirar los archivos del hub: las mismas rutas que la web, con la misma
//! contraseña y sesión, y siempre por TLS con la huella fijada (nunca a un hub sin comprobar).

use crate::tls;
use futures_util::stream;
use http_body_util::{BodyExt, Full, Limited, StreamBody};
use hyper::body::{Body, Bytes, Frame, Incoming};
use hyper::{Method, Response, StatusCode, header};
use hyper_util::rt::TokioIo;
use rede_core::protocol;
use rede_core::tr;
use serde::de::DeserializeOwned;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufWriter};
use tokio::time::timeout;

/// Lo más que se espera sin recibir nada. El hub aguarda a que el otro equipo empiece a enviar.
const SILENCE: Duration = Duration::from_secs(70);

/// Lo que se lee o escribe en disco de una vez.
const CHUNK: usize = 256 * 1024;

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
            ErrorKind::ResourceBusy,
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
    extra: &[(header::HeaderName, String)],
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
    for (name, value) in extra {
        request = request.header(name, value);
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
    let response = request(target, Method::POST, "/login", "", body, &[]).await?;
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
    request(target, Method::POST, "/logout", cookie, String::new(), &[])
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
    let response = request(target, Method::GET, path, cookie, String::new(), &[]).await?;
    if response.status() != StatusCode::OK {
        return Err(refused(response.status()));
    }
    let body = timeout(SILENCE, Limited::new(response.into_body(), limit).collect())
        .await
        .map_err(|_| silent())?
        .map_err(|e| io::Error::other(e.to_string()))?;
    Ok(serde_json::from_slice(&body.to_bytes())?)
}

/// Un trozo de un archivo del hub, para enseñarlo sin bajarlo.
pub struct Piece {
    pub status: StatusCode,
    pub content_range: Option<String>,
    pub body: Bytes,
}

/// Pide `range` (cabecera `Range`) de `path`, sin aceptar más de `limit` bytes de cuerpo. Un archivo
/// que no cabe en `limit` es un error, no un trozo cortado en silencio.
pub async fn fetch_piece(
    target: &Target,
    cookie: &str,
    path: &str,
    range: &str,
    limit: usize,
) -> io::Result<Piece> {
    let extra = [(header::RANGE, range.to_owned())];
    let response = request(target, Method::GET, path, cookie, String::new(), &extra).await?;
    let status = response.status();
    if !matches!(
        status,
        StatusCode::OK | StatusCode::PARTIAL_CONTENT | StatusCode::RANGE_NOT_SATISFIABLE
    ) {
        return Err(refused(status));
    }
    let content_range = response
        .headers()
        .get(header::CONTENT_RANGE)
        .and_then(|v| v.to_str().ok())
        .filter(|v| v.len() <= 100)
        .map(str::to_owned);
    let body = timeout(SILENCE, Limited::new(response.into_body(), limit).collect())
        .await
        .map_err(|_| silent())?
        .map_err(|_| {
            io::Error::new(
                ErrorKind::FileTooLarge,
                tr!(
                    "the file is too big to preview",
                    "el archivo es demasiado grande para verlo aquí"
                ),
            )
        })?
        .to_bytes();
    Ok(Piece {
        status,
        content_range,
        body,
    })
}

/// Manda el archivo `from` al equipo `device`, leyéndolo a trozos. Devuelve el nombre con el
/// que se ha guardado allí.
pub async fn send_file(
    target: &Target,
    cookie: &str,
    device: &str,
    from: &Path,
    progress: impl FnMut(u64) + Send,
) -> io::Result<String> {
    let name = from.file_name().and_then(|n| n.to_str()).ok_or_else(|| {
        io::Error::new(
            ErrorKind::InvalidInput,
            tr!("that is not a file", "eso no es un archivo"),
        )
    })?;
    send_file_as(target, cookie, device, from, name, progress).await
}

/// Como `send_file`, pero allí se llamará `name`.
pub async fn send_file_as(
    target: &Target,
    cookie: &str,
    device: &str,
    from: &Path,
    name: &str,
    progress: impl FnMut(u64) + Send,
) -> io::Result<String> {
    let file = std::fs::File::open(from)?;
    send_open(target, cookie, device, file, name, progress).await
}

/// Como `send_file_as`, con el archivo ya abierto por quien ha comprobado de dónde sale.
pub async fn send_open(
    target: &Target,
    cookie: &str,
    device: &str,
    file: std::fs::File,
    name: &str,
    progress: impl FnMut(u64) + Send,
) -> io::Result<String> {
    let file = tokio::fs::File::from_std(file);
    let meta = file.metadata().await?;
    if !meta.is_file() {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            tr!("that is not a file", "eso no es un archivo"),
        ));
    }
    let size = meta.len();
    // Exactamente `size` bytes: si el archivo crece mientras tanto, lo nuevo no va.
    let chunks = stream::try_unfold((file.take(size), 0u64), move |(mut file, sent)| {
        let mut buf = vec![0u8; CHUNK];
        async move {
            let n = file.read(&mut buf).await?;
            if n == 0 {
                return if sent == size {
                    Ok(None)
                } else {
                    Err(io::Error::from(ErrorKind::UnexpectedEof))
                };
            }
            buf.truncate(n);
            Ok(Some((
                Frame::data(Bytes::from(buf)),
                (file, sent + n as u64),
            )))
        }
    });
    let body = StreamBody::new(chunks);
    send_body(target, cookie, device, name, size, body, progress).await
}

/// Pasa un archivo del hub a otro equipo sin escribirlo en este.
// shortcut: los bytes vienen aquí y vuelven al hub; si molesta, que el hub copie él de equipo a
// equipo.
pub async fn forward(
    target: &Target,
    cookie: &str,
    path: &str,
    device: &str,
    name: &str,
    progress: impl FnMut(u64) + Send,
) -> io::Result<String> {
    let response = request(target, Method::GET, path, cookie, String::new(), &[]).await?;
    if response.status() != StatusCode::OK {
        return Err(refused(response.status()));
    }
    let size = response
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok()?.parse::<u64>().ok())
        .ok_or_else(|| io::Error::from(ErrorKind::InvalidData))?;
    let body = response.into_body();
    send_body(target, cookie, device, name, size, body, progress).await
}

async fn send_body<B>(
    target: &Target,
    cookie: &str,
    device: &str,
    name: &str,
    size: u64,
    body: B,
    mut progress: impl FnMut(u64) + Send,
) -> io::Result<String>
where
    B: Body<Data = Bytes> + Send + 'static,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    let moved = Arc::new(AtomicU64::new(0));
    let count = moved.clone();
    let body = body.map_frame(move |frame| {
        if let Some(data) = frame.data_ref() {
            count.fetch_add(data.len() as u64, Ordering::Relaxed);
        }
        frame
    });
    let (stream, _) = tls::connect(&target.addr, Some(target.pin)).await?;
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .map_err(io::Error::other)?;
    tokio::spawn(connection);
    let path = format!(
        "{}/{}/{}",
        protocol::SEND_PATH,
        encode(device),
        encode(name)
    );
    let request = hyper::Request::post(path)
        .header(header::HOST, &target.addr)
        .header(header::COOKIE, cookie)
        .header(header::CONTENT_LENGTH, size)
        .header(protocol::SEND_HEADER, "1")
        .body(body)
        .map_err(io::Error::other)?;
    progress(0);
    let answer = sender.send_request(request);
    tokio::pin!(answer);
    // La respuesta llega al final: lo que se vigila es que el archivo avance.
    let mut tick = tokio::time::interval(SILENCE);
    tick.tick().await;
    let mut seen = 0;
    let mut waited = 0;
    let response = loop {
        tokio::select! {
            r = &mut answer => break r.map_err(io::Error::other)?,
            _ = tick.tick() => {
                let now = moved.load(Ordering::Relaxed);
                // Con todo enviado, el otro equipo aún está guardando: unos plazos más, para
                // no rendirse antes que el hub (5 minutos).
                if now == size {
                    waited += 1;
                }
                if now == seen && (now < size || waited > 5) {
                    return Err(silent());
                }
                seen = now;
            }
            _ = tokio::time::sleep(Duration::from_millis(200)) => progress(moved.load(Ordering::Relaxed)),
        }
    };
    progress(moved.load(Ordering::Relaxed));
    if response.status() != StatusCode::CREATED {
        return Err(not_sent(response.status()));
    }
    let body = timeout(SILENCE, Limited::new(response.into_body(), 4096).collect())
        .await
        .map_err(|_| silent())?
        .map_err(|e| io::Error::other(e.to_string()))?;
    let json: serde_json::Value = serde_json::from_slice(&body.to_bytes())?;
    Ok(json["name"].as_str().unwrap_or(name).to_owned())
}

fn not_sent(status: StatusCode) -> io::Error {
    let (kind, message) = match status.as_u16() {
        404 => (
            ErrorKind::Other,
            tr!(
                "no such device (or the hub is too old to send files: update it)",
                "no existe ese equipo (o el hub es antiguo y no sabe enviar: actualízalo)"
            ),
        ),
        403 | 409 => (
            ErrorKind::Other,
            tr!(
                "that device does not receive files: turn it on there",
                "ese equipo no recibe archivos: enciéndelo allí"
            ),
        ),
        507 => (
            ErrorKind::Other,
            tr!(
                "there is not enough room on that device",
                "no cabe en ese equipo"
            ),
        ),
        429 | 503 => (
            ErrorKind::ResourceBusy,
            tr!(
                "that device is off or busy",
                "ese equipo está apagado u ocupado"
            ),
        ),
        502 | 504 => (
            ErrorKind::Other,
            tr!("the file did not arrive", "el archivo no ha llegado"),
        ),
        _ => return refused(status),
    };
    io::Error::new(kind, message)
}

/// Lo que se espera a que el otro equipo conteste directamente antes de ir por el hub.
const DIRECT_WAIT: Duration = Duration::from_secs(3);

#[derive(serde::Deserialize)]
struct Offer {
    addr: std::net::SocketAddr,
    pin: String,
    token: String,
}

/// Pide al hub que presente al agente y le pide el archivo a él, con la huella que dé el hub. La
/// sesión nunca va al agente.
async fn direct_request(
    target: &Target,
    cookie: &str,
    path: &str,
    extra: &[(header::HeaderName, String)],
) -> io::Result<Response<Incoming>> {
    let no = || io::Error::from(ErrorKind::Unsupported);
    let rest = path.strip_prefix(protocol::DOWNLOAD_PATH).ok_or_else(no)?;
    let ask = format!("{}{rest}", protocol::DIRECT_PATH);
    let response = request(target, Method::POST, &ask, cookie, String::new(), &[]).await?;
    if response.status() != StatusCode::OK {
        return Err(no());
    }
    let body = timeout(
        DIRECT_WAIT,
        Limited::new(response.into_body(), 1024).collect(),
    )
    .await
    .map_err(|_| silent())?
    .map_err(|e| io::Error::other(e.to_string()))?;
    let offer: Offer = serde_json::from_slice(&body.to_bytes())?;
    let agent = Target {
        addr: offer.addr.to_string(),
        pin: rede_core::auth::from_hex32(&offer.pin).ok_or_else(no)?,
    };
    let url = format!("{}/{}", protocol::DIRECT_AGENT_PATH, encode(&offer.token));
    let send = request(&agent, Method::GET, &url, "", String::new(), extra);
    let response = timeout(DIRECT_WAIT, send).await.map_err(|_| silent())??;
    match response.status() {
        StatusCode::OK | StatusCode::PARTIAL_CONTENT => Ok(response),
        _ => Err(no()),
    }
}

/// Esperas entre reintentos de una descarga cortada.
const RETRIES: [u64; 3] = [1, 4, 15];

enum Attempt {
    /// Un corte: merece la pena volver a intentarlo.
    Cut(io::Error),
    /// El hub ha dicho que no, o el problema es de este equipo.
    No(io::Error),
}

impl From<io::Error> for Attempt {
    fn from(e: io::Error) -> Self {
        Attempt::No(e)
    }
}

fn beside(to: &Path, suffix: &str) -> PathBuf {
    let mut name = to.file_name().unwrap_or_default().to_owned();
    name.push(suffix);
    to.with_file_name(name)
}

/// Descarga a `to`, trozo a trozo y pasando por `to.part`: a medias no queda un archivo que
/// parezca entero. Si se corta, sigue por donde iba (ahora o la próxima vez), siempre que el
/// archivo del otro equipo no haya cambiado.
pub async fn download(
    target: &Target,
    cookie: &str,
    path: &str,
    to: &Path,
    progress: impl FnMut(u64),
) -> io::Result<u64> {
    fetch_file(target, cookie, path, to, progress, None).await
}

/// Como `download`, pero primero intenta hablar con el equipo que tiene el archivo, sin pasar por
/// el hub; `on_direct` avisa si lo consigue. Si no, o si se corta, sigue por el hub.
pub async fn download_direct(
    target: &Target,
    cookie: &str,
    path: &str,
    to: &Path,
    progress: impl FnMut(u64),
    on_direct: &mut (dyn FnMut() + Send),
) -> io::Result<u64> {
    fetch_file(target, cookie, path, to, progress, Some(on_direct)).await
}

async fn fetch_file(
    target: &Target,
    cookie: &str,
    path: &str,
    to: &Path,
    mut progress: impl FnMut(u64),
    mut direct: Option<&mut (dyn FnMut() + Send)>,
) -> io::Result<u64> {
    let mut retries = RETRIES.iter();
    loop {
        // Solo el primer intento va directo.
        let shortcut = direct.take();
        match attempt(target, cookie, path, to, &mut progress, shortcut).await {
            Ok(total) => return Ok(total),
            Err(Attempt::No(e)) => return Err(e),
            Err(Attempt::Cut(e)) => match retries.next() {
                Some(wait) => tokio::time::sleep(Duration::from_secs(*wait)).await,
                None => return Err(e),
            },
        }
    }
}

async fn attempt(
    target: &Target,
    cookie: &str,
    path: &str,
    to: &Path,
    progress: &mut impl FnMut(u64),
    direct: Option<&mut (dyn FnMut() + Send)>,
) -> Result<u64, Attempt> {
    let part = beside(to, ".part");
    let note = beside(to, ".part.etag");
    let discard = || {
        let _ = std::fs::remove_file(&part);
        let _ = std::fs::remove_file(&note);
    };
    let tag = std::fs::read_to_string(&note).unwrap_or_default();
    // Solo un archivo normal: nunca se continúa escribiendo a través de un enlace.
    let have = std::fs::symlink_metadata(&part)
        .ok()
        .filter(|m| m.is_file() && !tag.is_empty())
        .map_or(0, |m| m.len());
    let mut extra = Vec::new();
    if have > 0 {
        extra.push((header::RANGE, format!("bytes={have}-")));
        extra.push((header::IF_RANGE, tag.clone()));
    }
    let shortcut = match direct {
        Some(on_direct) => match direct_request(target, cookie, path, &extra).await {
            Ok(response) => {
                on_direct();
                Some(response)
            }
            Err(_) => None,
        },
        None => None,
    };
    let response = match shortcut {
        Some(response) => Ok(response),
        None => request(target, Method::GET, path, cookie, String::new(), &extra).await,
    };
    let response = response.map_err(|e| match e.kind() {
        ErrorKind::PermissionDenied => Attempt::No(e),
        _ => Attempt::Cut(e),
    })?;
    let header_text = |name| {
        response
            .headers()
            .get(name)
            .and_then(|v: &header::HeaderValue| v.to_str().ok())
            .unwrap_or_default()
            .to_owned()
    };
    let (etag, range) = (
        header_text(header::ETAG),
        header_text(header::CONTENT_RANGE),
    );
    let resumed = match response.status() {
        StatusCode::OK => false,
        StatusCode::PARTIAL_CONTENT
            if have > 0 && etag == tag && range.starts_with(&format!("bytes {have}-")) =>
        {
            true
        }
        // Lo que había no sirve: fuera y desde el principio.
        StatusCode::PARTIAL_CONTENT | StatusCode::RANGE_NOT_SATISFIABLE if have > 0 => {
            discard();
            return Err(Attempt::Cut(refused(response.status())));
        }
        status => {
            // Ya no se comparte: lo que hubiera a medias tampoco se queda.
            if matches!(status, StatusCode::FORBIDDEN | StatusCode::NOT_FOUND) {
                discard();
            }
            let e = refused(status);
            return Err(match status {
                StatusCode::BAD_GATEWAY | StatusCode::GATEWAY_TIMEOUT => Attempt::Cut(e),
                _ => Attempt::No(e),
            });
        }
    };
    let mut options = tokio::fs::OpenOptions::new();
    if resumed {
        options.append(true);
        // Tampoco si lo han cambiado por un enlace después de mirarlo.
        #[cfg(unix)]
        options.custom_flags(libc::O_NOFOLLOW);
    } else {
        discard();
        // `create_new` no sigue un enlace que alguien haya dejado con ese nombre.
        options.write(true).create_new(true);
        if !etag.is_empty() {
            let mut new = tokio::fs::OpenOptions::new();
            let mut saved = new.write(true).create_new(true).open(&note).await?;
            saved.write_all(etag.as_bytes()).await?;
            saved.flush().await?;
        }
    }
    // Junta los trozos pequeños de la red: cada escritura pasa por otro hilo.
    let mut file = BufWriter::with_capacity(CHUNK, options.open(&part).await?);
    let mut body = response.into_body();
    let mut total = if resumed { have } else { 0 };
    progress(total);
    let read = async {
        loop {
            let next = timeout(SILENCE, body.frame())
                .await
                .map_err(|_| Attempt::Cut(silent()))?;
            // Un cuerpo cortado antes de tiempo sale aquí como error.
            let Some(frame) = next else {
                return Ok::<_, Attempt>(());
            };
            let frame = frame.map_err(|e| Attempt::Cut(io::Error::other(e)))?;
            if let Ok(data) = frame.into_data() {
                file.write_all(&data).await?;
                total += data.len() as u64;
                progress(total);
            }
        }
    }
    .await;
    // Aunque se haya cortado: lo recibido tiene que estar en disco para poder seguir.
    let flushed = file.flush().await;
    if let Err(e) = read {
        // Sin etiqueta no se puede reanudar con seguridad, así que no se guarda nada.
        if etag.is_empty() {
            discard();
        }
        return Err(e);
    }
    flushed?;
    tokio::fs::rename(&part, to).await?;
    let _ = tokio::fs::remove_file(&note).await;
    Ok(total)
}
