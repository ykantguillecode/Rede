//! Lo que la app usa para mirar los archivos del hub: las mismas rutas que la web, con la misma
//! contraseña y sesión, y siempre por TLS con la huella fijada (nunca a un hub sin comprobar).

use crate::{hash, pool, upload};
use futures_util::stream;
use http_body_util::{BodyExt, Full, Limited, StreamBody};
use hyper::body::{Body, Bytes, Frame, Incoming};
use hyper::{Method, Response, StatusCode, header};
use rede_core::protocol;
use rede_core::tr;
use serde::de::DeserializeOwned;
use std::collections::HashSet;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::Duration;
use tokio::io::{AsyncWriteExt, BufWriter};
use tokio::task::JoinSet;
use tokio::time::timeout;

mod bench;
mod ranges;
pub use bench::bench;
pub use ranges::{MAX_WAYS, PARTS_FROM, download_ranges};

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

/// Con qué se presenta quien envía: la sesión del dueño, o el pase del agente para lo encolado.
#[derive(Clone, Copy)]
pub(crate) enum Who<'a> {
    Session(&'a str),
    Agent(&'a str),
}

impl Who<'_> {
    pub(crate) fn header(self) -> (header::HeaderName, String) {
        match self {
            Who::Session(cookie) => (header::COOKIE, cookie.to_owned()),
            Who::Agent(token) => (header::AUTHORIZATION, format!("Bearer {token}")),
        }
    }
}

pub(crate) async fn request(
    target: &Target,
    method: Method,
    path: &str,
    cookie: &str,
    body: String,
    extra: &[(header::HeaderName, String)],
) -> io::Result<Response<Incoming>> {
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
    let body = Full::new(Bytes::from(body)).map_err(|never| match never {});
    let request = request
        .body(body.boxed_unsync())
        .map_err(io::Error::other)?;
    timeout(SILENCE, pool::send(&target.addr, target.pin, request))
        .await
        .map_err(|_| silent())?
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

/// Añade o borra algo del tablón del hub.
async fn write_note(
    target: &Target,
    cookie: &str,
    method: Method,
    path: &str,
    text: String,
) -> io::Result<()> {
    let extra = [(
        header::HeaderName::from_static(protocol::SEND_HEADER),
        "1".to_owned(),
    )];
    let response = request(target, method, path, cookie, text, &extra).await?;
    if !response.status().is_success() {
        return Err(refused(response.status()));
    }
    Ok(())
}

pub async fn add_note(target: &Target, cookie: &str, text: String) -> io::Result<()> {
    write_note(target, cookie, Method::POST, protocol::NOTES_PATH, text).await
}

pub async fn remove_note(target: &Target, cookie: &str, id: u64) -> io::Result<()> {
    let path = format!("{}/{id}", protocol::NOTES_PATH);
    write_note(target, cookie, Method::DELETE, &path, String::new()).await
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
/// Si quien recibe sabe reanudar, un corte sigue por donde iba y el archivo se comprueba.
pub async fn send_open(
    target: &Target,
    cookie: &str,
    device: &str,
    file: std::fs::File,
    name: &str,
    mut progress: impl FnMut(u64) + Send,
) -> io::Result<String> {
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            tr!("that is not a file", "eso no es un archivo"),
        ));
    }
    let file = Arc::new(file);
    let mut id = new_id()?;
    let mut stamp = upload::etag(&meta);
    let mut retries = RETRIES.iter();
    // Con algo ya mandado, que el otro equipo se apague un momento no es el final.
    let (mut started, mut damaged) = (false, false);
    let mut may_shortcut = true;
    loop {
        // Si el archivo ha cambiado, lo que haya llegado no sirve.
        let meta = file.metadata()?;
        let (size, now) = (meta.len(), upload::etag(&meta));
        if now != stamp {
            (id, stamp) = (new_id()?, now);
        }
        // Seguir uno pequeño no merece preguntar antes: si quien recibe ya ha dicho que sabe, se
        // manda desde cero con su huella. Tras un corte sí se pregunta.
        let known = (target.pin, device.to_owned());
        let direct = !started && !damaged && size <= NO_OFFER && resumes().contains(&known);
        let offered = protocol::Offer {
            id: id.clone(),
            name: name.to_owned(),
            size,
            stamp: stamp.clone(),
        };
        let asked = match direct {
            true => Ok(Offered::From(0)),
            false => offer(target, Who::Session(cookie), device, &offered).await,
        };
        let cut = match asked {
            Ok(Offered::Old) => {
                let body = StreamBody::new(chunks(file, 0, size, None));
                let (who, to) = (Who::Session(cookie), protocol::SEND_PATH);
                let response =
                    send_body(target, who, to, device, name, size, &[], body, progress).await?;
                return saved(response, name).await;
            }
            Ok(Offered::Saved(name)) => return Ok(name),
            Ok(Offered::From(offset)) => {
                if !direct {
                    resumes().insert(known.clone());
                }
                // Los grandes, directos si se puede; una vez: si falla, sigue por el hub.
                let mut shortcut = may_shortcut && size > NO_OFFER;
                let sent = push(
                    target,
                    Who::Session(cookie),
                    device,
                    &offered,
                    offset,
                    &file,
                    &mut shortcut,
                    &mut progress,
                )
                .await;
                if shortcut {
                    may_shortcut = false;
                    match &sent {
                        Ok(r) if r.status() == StatusCode::CREATED => {
                            SENT_DIRECT.fetch_add(1, Ordering::Relaxed);
                        }
                        _ => {
                            started = true;
                            continue;
                        }
                    }
                }
                // Con la oferta hecha o el archivo a medio ir, un corte se reintenta.
                let off = matches!(&sent, Ok(r) if r.status() == StatusCode::SERVICE_UNAVAILABLE);
                if direct && off {
                    return Err(not_sent(StatusCode::SERVICE_UNAVAILABLE));
                }
                started = true;
                match sent {
                    Ok(response) => match response.status().as_u16() {
                        // El otro equipo (o el hub) es ahora de antes: se vuelve a preguntar.
                        404 | 501 if direct => {
                            resumes().remove(&known);
                            started = false;
                            continue;
                        }
                        422 if !damaged => {
                            damaged = true;
                            id = new_id()?;
                            continue;
                        }
                        429 | 502..=504 => not_sent(response.status()),
                        _ => return saved(response, name).await,
                    },
                    Err(e) => e,
                }
            }
            Ok(Offered::No(status)) => {
                if !(started && matches!(status.as_u16(), 429 | 502..=504)) {
                    return Err(not_sent(status));
                }
                not_sent(status)
            }
            Err(e) if started && e.kind() != ErrorKind::PermissionDenied => e,
            Err(e) => return Err(e),
        };
        match retries.next() {
            Some(wait) => tokio::time::sleep(Duration::from_secs(*wait)).await,
            None => return Err(cut),
        }
    }
}

/// Envíos que han llegado sin pasar por el hub (para las pruebas).
#[doc(hidden)]
pub static SENT_DIRECT: AtomicU64 = AtomicU64::new(0);

/// Hasta este tamaño no se pregunta cuánto hay ya.
const NO_OFFER: u64 = 8 << 20;

/// (huella del hub, equipo).
type Peer = ([u8; 32], String);

/// Los que ya han contestado a una oferta: entienden un envío reanudable.
fn resumes() -> std::sync::MutexGuard<'static, HashSet<Peer>> {
    static KNOWN: LazyLock<Mutex<HashSet<Peer>>> = LazyLock::new(Default::default);
    KNOWN.lock().unwrap_or_else(PoisonError::into_inner)
}

fn new_id() -> io::Result<String> {
    Ok(rede_core::auth::hex(&rede_core::auth::random_bytes::<16>()?))
}

pub(crate) enum Offered {
    /// El hub o quien recibe son de antes: se manda entero, como siempre.
    Old,
    /// Ya había llegado, con este nombre.
    Saved(String),
    /// Hay que mandar desde aquí.
    From(u64),
    /// No, con este código.
    No(StatusCode),
}

pub(crate) async fn offer(
    target: &Target,
    who: Who<'_>,
    device: &str,
    offered: &protocol::Offer,
) -> io::Result<Offered> {
    let prefix = match who {
        Who::Session(_) => protocol::OFFER_PATH,
        Who::Agent(_) => protocol::AGENT_OFFER_PATH,
    };
    let path = format!("{prefix}/{}", encode(device));
    let extra = [
        (
            header::HeaderName::from_static(protocol::SEND_HEADER),
            "1".to_owned(),
        ),
        who.header(),
    ];
    let body = serde_json::to_string(offered)?;
    let response = request(target, Method::POST, &path, "", body, &extra).await?;
    let status = response.status();
    if response.headers().contains_key(protocol::QUEUE_HEADER) {
        return Ok(Offered::No(StatusCode::GONE));
    }
    match status.as_u16() {
        404 | 501 => return Ok(Offered::Old),
        200 | 208 => {}
        _ => return Ok(Offered::No(status)),
    }
    let json = small_json(response).await?;
    let bad = || io::Error::from(ErrorKind::InvalidData);
    if status == StatusCode::OK {
        let offset = json["offset"].as_u64().filter(|o| *o <= offered.size);
        offset.map(Offered::From).ok_or_else(bad)
    } else {
        let name = json["name"].as_str();
        name.map(|n| Offered::Saved(n.to_owned())).ok_or_else(bad)
    }
}

async fn small_json(response: Response<Incoming>) -> io::Result<serde_json::Value> {
    let body = timeout(SILENCE, Limited::new(response.into_body(), 4096).collect())
        .await
        .map_err(|_| silent())?
        .map_err(|e| io::Error::other(e.to_string()))?;
    Ok(serde_json::from_slice(&body.to_bytes())?)
}

/// Manda desde `offset`, con la huella del archivo entero al final.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn push(
    target: &Target,
    who: Who<'_>,
    device: &str,
    offered: &protocol::Offer,
    offset: u64,
    file: &Arc<std::fs::File>,
    // Pide intentarlo sin pasar por el hub; sale diciendo si ha ido así.
    shortcut: &mut bool,
    progress: &mut (impl FnMut(u64) + Send),
) -> io::Result<Response<Incoming>> {
    let size = offered.size;
    let before = file.clone();
    let hasher = tokio::task::spawn_blocking(move || {
        let mut hasher = blake3::Hasher::new();
        hash::feed(&mut hasher, &before, offset, || true)?;
        Ok::<_, io::Error>(hasher)
    })
    .await
    .map_err(io::Error::other)??;
    let extra = [
        (protocol::TRANSFER_HEADER, offered.id.clone()),
        (protocol::OFFSET_HEADER, offset.to_string()),
        (protocol::TOTAL_HEADER, size.to_string()),
    ];
    let body = StreamBody::new(chunks(file.clone(), offset, size, Some(hasher)));
    // Con la huella ya hecha: el otro equipo solo espera unos segundos.
    let direct = match *shortcut {
        true => introduced(target, who.header(), device, offered, &extra).await,
        false => None,
    };
    *shortcut = direct.is_some();
    let prefix = match who {
        Who::Session(_) => protocol::RESUME_PATH,
        Who::Agent(_) => protocol::AGENT_SEND_PATH,
    };
    // La sesión nunca va al agente: allí solo va el pedido.
    let (target, who, prefix, device) = match &direct {
        Some((agent, token)) => (
            agent,
            Who::Session(""),
            protocol::DIRECT_AGENT_PATH,
            token.as_str(),
        ),
        None => (target, who, prefix, device),
    };
    send_body(
        target,
        who,
        prefix,
        device,
        &offered.name,
        size - offset + protocol::HASH_TAIL,
        &extra,
        body,
        |moved| progress((offset + moved).min(size)),
    )
    .await
}

/// Pide al hub que presente al equipo que recibe. `None`: no se puede, o no se llega a él.
async fn introduced(
    target: &Target,
    who: (header::HeaderName, String),
    device: &str,
    offered: &protocol::Offer,
    resume: &[(&'static str, String)],
) -> Option<(Target, String)> {
    let path = format!(
        "{}/{}/{}",
        protocol::DIRECT_SEND_PATH,
        encode(device),
        encode(&offered.name)
    );
    let mut extra = vec![
        (
            header::HeaderName::from_static(protocol::SEND_HEADER),
            "1".to_owned(),
        ),
        who,
    ];
    for (name, value) in resume {
        extra.push((header::HeaderName::from_static(name), value.clone()));
    }
    let response = request(target, Method::POST, &path, "", String::new(), &extra)
        .await
        .ok()?;
    let (agent, token) = presented(response).await.ok()?;
    // Un cortafuegos puede tragarse la conexión: se prueba antes de confiarle el archivo.
    timeout(DIRECT_WAIT, tokio::net::TcpStream::connect(&agent.addr))
        .await
        .ok()?
        .ok()?;
    Some((agent, token))
}

/// El archivo de `from` a `size` a trozos, exactamente eso (si crece, lo nuevo no va); con
/// `hasher`, la huella al final. Lee por posición: dos intentos no se pisan el cursor.
fn chunks(
    file: Arc<std::fs::File>,
    from: u64,
    size: u64,
    hasher: Option<blake3::Hasher>,
) -> impl futures_util::Stream<Item = io::Result<Frame<Bytes>>> + Send + 'static {
    stream::try_unfold((from, hasher), move |(at, mut hasher)| {
        let file = file.clone();
        async move {
            if at == size {
                return Ok(hasher.map(|h| {
                    let tail = Bytes::copy_from_slice(h.finalize().as_bytes());
                    (Frame::data(tail), (at, None))
                }));
            }
            tokio::task::spawn_blocking(move || {
                let mut buf = vec![0u8; (size - at).min(CHUNK as u64) as usize];
                let n = hash::read_at(&file, &mut buf, at)?;
                if n == 0 {
                    return Err(io::Error::from(ErrorKind::UnexpectedEof));
                }
                buf.truncate(n);
                if let Some(hasher) = &mut hasher {
                    hasher.update(&buf);
                }
                Ok(Some((
                    Frame::data(Bytes::from(buf)),
                    (at + n as u64, hasher),
                )))
            })
            .await
            .map_err(io::Error::other)?
        }
    })
}

/// Pide al hub que copie un archivo (`path` = su ruta de descarga) a la bandeja de `device`.
/// `None`: el hub es anterior y no sabe.
async fn copy_by_hub(
    target: &Target,
    cookie: &str,
    path: &str,
    device: &str,
    name: &str,
    progress: &mut (impl FnMut(u64) + Send),
) -> io::Result<Option<String>> {
    let Some(file) = path.strip_prefix(protocol::DOWNLOAD_PATH) else {
        return Ok(None);
    };
    let path = format!(
        "{}{file}?to={}&name={}",
        protocol::COPY_PATH,
        encode(device),
        encode(name)
    );
    let extra = [(
        header::HeaderName::from_static(protocol::SEND_HEADER),
        "1".to_owned(),
    )];
    let response = request(target, Method::POST, &path, cookie, String::new(), &extra).await?;
    match response.status() {
        StatusCode::OK => {}
        // Un hub anterior no tiene la ruta. Si es el archivo el que falta, lo dirá la descarga.
        StatusCode::NOT_FOUND => return Ok(None),
        status => return Err(refused(status)),
    }
    let mut body = response.into_body();
    let mut text = Vec::new();
    progress(0);
    loop {
        while let Some(end) = text.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = text.drain(..=end).collect();
            let line = String::from_utf8_lossy(&line[..end]);
            if let Some(saved) = line.strip_prefix("ok ") {
                return Ok(Some(saved.to_owned()));
            }
            if let Some(code) = line.strip_prefix("error ") {
                let status = code.parse().ok().and_then(|c| StatusCode::from_u16(c).ok());
                return Err(refused(status.unwrap_or(StatusCode::BAD_GATEWAY)));
            }
            if let Ok(moved) = line.parse() {
                progress(moved);
            }
        }
        let frame = timeout(SILENCE, body.frame())
            .await
            .map_err(|_| silent())?
            .ok_or_else(|| io::Error::from(ErrorKind::UnexpectedEof))?
            .map_err(io::Error::other)?;
        if let Some(data) = frame.data_ref() {
            text.extend_from_slice(data);
        }
        if text.len() > 4096 {
            return Err(ErrorKind::InvalidData.into());
        }
    }
}

/// Pasa un archivo del hub a otro equipo sin escribirlo en este.
pub async fn forward(
    target: &Target,
    cookie: &str,
    path: &str,
    device: &str,
    name: &str,
    mut progress: impl FnMut(u64) + Send,
) -> io::Result<String> {
    if let Some(saved) = copy_by_hub(target, cookie, path, device, name, &mut progress).await? {
        return Ok(saved);
    }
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
    let (who, to) = (Who::Session(cookie), protocol::SEND_PATH);
    let response = send_body(target, who, to, device, name, size, &[], body, progress).await?;
    saved(response, name).await
}

#[allow(clippy::too_many_arguments)]
async fn send_body<B>(
    target: &Target,
    who: Who<'_>,
    prefix: &str,
    device: &str,
    name: &str,
    size: u64,
    extra: &[(&str, String)],
    body: B,
    mut progress: impl FnMut(u64) + Send,
) -> io::Result<Response<Incoming>>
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
    let path = format!("{prefix}/{}/{}", encode(device), encode(name));
    let mut request = hyper::Request::post(path);
    for (name, value) in extra {
        request = request.header(*name, value);
    }
    let (name, value) = who.header();
    let request = request
        .header(header::HOST, &target.addr)
        .header(name, value)
        .header(header::CONTENT_LENGTH, size)
        .header(protocol::SEND_HEADER, "1")
        .body(body.map_err(Into::into).boxed_unsync())
        .map_err(io::Error::other)?;
    progress(0);
    let answer = pool::send(&target.addr, target.pin, request);
    tokio::pin!(answer);
    // La respuesta llega al final: lo que se vigila es que el archivo avance.
    let mut tick = tokio::time::interval(SILENCE);
    tick.tick().await;
    let mut seen = 0;
    let mut waited = 0;
    let response = loop {
        tokio::select! {
            r = &mut answer => break r?,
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
    Ok(response)
}

/// El nombre con el que se ha guardado, o por qué no.
async fn saved(response: Response<Incoming>, name: &str) -> io::Result<String> {
    if response.status() != StatusCode::CREATED {
        return Err(not_sent(response.status()));
    }
    let json = small_json(response).await?;
    Ok(json["name"].as_str().unwrap_or(name).to_owned())
}

pub(crate) fn not_sent(status: StatusCode) -> io::Error {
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
        422 => (
            ErrorKind::Other,
            tr!("the file arrived damaged", "el archivo ha llegado dañado"),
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
struct Presented {
    addr: std::net::SocketAddr,
    pin: String,
    token: String,
}

/// Dónde espera el agente que presenta el hub, y con qué pedido.
async fn presented(response: Response<Incoming>) -> io::Result<(Target, String)> {
    let no = || io::Error::from(ErrorKind::Unsupported);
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
    let offer: Presented = serde_json::from_slice(&body.to_bytes())?;
    let agent = Target {
        addr: offer.addr.to_string(),
        pin: rede_core::auth::from_hex32(&offer.pin).ok_or_else(no)?,
    };
    Ok((agent, offer.token))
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
    let (agent, token) = presented(response).await?;
    let url = format!("{}/{}", protocol::DIRECT_AGENT_PATH, encode(&token));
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
    /// Lo bajado no cuadra con la huella del otro equipo: otra vez desde cero, ya.
    Redo,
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

/// Una descarga terminada.
#[derive(Debug, PartialEq)]
pub struct Downloaded {
    pub bytes: u64,
    /// La huella coincide con la del equipo que lo tiene. `false`: no ha podido darla.
    pub verified: bool,
}

/// Lo que se espera antes de volver a preguntar por una huella que se está calculando.
const HASH_POLL: Duration = Duration::from_secs(2);

/// Lo que se espera como mucho por la huella de un archivo de `len` bytes.
fn hash_wait(len: u64) -> Duration {
    Duration::from_secs(60 + len / 10_000_000)
}

/// (etiqueta, huella) que el equipo da del archivo de `url` (la dirección de su huella). La huella
/// va vacía si el archivo cambia mientras se calcula. `None`: no puede decirlo.
async fn remote_hash(target: Target, cookie: String, url: String) -> Option<(String, String)> {
    let mut first = String::new();
    loop {
        let response = request(&target, Method::GET, &url, &cookie, String::new(), &[])
            .await
            .ok()?;
        let status = response.status().as_u16();
        // 429: el hub tiene demasiadas preguntas a la vez.
        if !matches!(status, 200 | 202 | 429) {
            return None;
        }
        let json = small_json(response).await.unwrap_or_default();
        let text = |key: &str| json[key].as_str().unwrap_or_default().to_owned();
        let tag = text("etag");
        if status == 200 {
            return Some((tag, text("blake3")));
        }
        if first.is_empty() {
            first = tag;
        } else if !tag.is_empty() && tag != first {
            return Some((tag, String::new()));
        }
        tokio::time::sleep(HASH_POLL).await;
    }
}

/// La dirección de la huella de lo que se baja de `path`.
fn hash_url(path: &str) -> Option<String> {
    let rest = path.strip_prefix(protocol::DOWNLOAD_PATH)?;
    Some(format!("{}{rest}", protocol::HASH_PATH))
}

/// La huella de un archivo de este equipo.
async fn local_hash(path: PathBuf, len: u64) -> io::Result<blake3::Hasher> {
    tokio::task::spawn_blocking(move || {
        let mut hasher = blake3::Hasher::new();
        hash::feed(&mut hasher, &std::fs::File::open(path)?, len, || true)?;
        Ok(hasher)
    })
    .await
    .map_err(io::Error::other)?
}

/// ¿Alguno de `locals` (todos de `len` bytes) es igual que el archivo de `path`? `None`: no se
/// puede saber.
pub async fn same_file(
    target: &Target,
    cookie: &str,
    path: &str,
    locals: &[PathBuf],
    len: u64,
) -> io::Result<Option<bool>> {
    let Some(url) = hash_url(path) else {
        return Ok(None);
    };
    let asked = remote_hash(target.clone(), cookie.to_owned(), url);
    let Ok(Some((_, theirs))) = timeout(hash_wait(len), asked).await else {
        return Ok(None);
    };
    for local in locals {
        let mine = local_hash(local.clone(), len).await?.finalize();
        if mine.to_hex().as_str() == theirs {
            return Ok(Some(true));
        }
    }
    Ok(Some(false))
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
) -> io::Result<Downloaded> {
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
) -> io::Result<Downloaded> {
    fetch_file(target, cookie, path, to, progress, Some(on_direct)).await
}

async fn fetch_file(
    target: &Target,
    cookie: &str,
    path: &str,
    to: &Path,
    mut progress: impl FnMut(u64),
    mut direct: Option<&mut (dyn FnMut() + Send)>,
) -> io::Result<Downloaded> {
    let mut retries = RETRIES.iter();
    let mut redone = false;
    loop {
        // Solo el primer intento va directo.
        let shortcut = direct.take();
        match attempt(target, cookie, path, to, &mut progress, shortcut, redone).await {
            Ok(done) => return Ok(done),
            Err(Attempt::Redo) => redone = true,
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
    redone: bool,
) -> Result<Downloaded, Attempt> {
    let part = beside(to, ".part");
    let note = beside(to, ".part.etag");
    let discard = || {
        let _ = std::fs::remove_file(&part);
        let _ = std::fs::remove_file(&note);
        // De una bajada por tramos anterior.
        let _ = std::fs::remove_file(beside(to, ".part.map"));
    };
    let tag = std::fs::read_to_string(&note).unwrap_or_default();
    // Solo un archivo normal: nunca se continúa escribiendo a través de un enlace.
    let have = std::fs::symlink_metadata(&part)
        .ok()
        .filter(|m| m.is_file() && !tag.is_empty())
        .map_or(0, |m| m.len());
    // La huella de lo que ya había, antes de pedir: con la respuesta abierta no se puede parar.
    let mut hasher = match have {
        0 => blake3::Hasher::new(),
        _ => local_hash(part.clone(), have).await?,
    };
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
    // Los pequeños la traen consigo. Para los demás se pide ya, mientras llega el archivo, y así
    // no añade espera; al soltar `asking` se abandona.
    let sent = header_text(header::HeaderName::from_static(protocol::HASH_HEADER));
    let mut asking = JoinSet::new();
    if sent.is_empty()
        && let Some(url) = hash_url(path)
    {
        asking.spawn(remote_hash(target.clone(), cookie.to_owned(), url));
    }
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
        hasher.reset();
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
                hasher.update(&data);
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
    let mine = hasher.finalize().to_hex();
    let theirs = match etag.is_empty() {
        true => None,
        false if !sent.is_empty() => Some((etag.clone(), sent)),
        false => timeout(hash_wait(total), asking.join_next())
            .await
            .ok()
            .flatten()
            .and_then(|r| r.ok().flatten()),
    };
    let verified = match theirs {
        None => false,
        Some((tag, hash)) if tag == etag && hash == mine.as_str() => true,
        Some(_) if !redone => {
            discard();
            return Err(Attempt::Redo);
        }
        Some((tag, _)) if tag == etag => {
            discard();
            return Err(Attempt::No(io::Error::new(
                ErrorKind::InvalidData,
                tr!("the file arrived damaged", "el archivo ha llegado dañado"),
            )));
        }
        // Cambia sin parar (un registro, por ejemplo): vale lo bajado, sin comprobar.
        Some(_) => false,
    };
    tokio::fs::rename(&part, to).await?;
    let _ = tokio::fs::remove_file(&note).await;
    Ok(Downloaded {
        bytes: total,
        verified,
    })
}
