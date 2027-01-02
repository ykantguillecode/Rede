//! Atiende un "mándame este archivo" del hub: comprueba que se puede y lo sube en streaming.

use crate::hash;
use bytes::{Bytes, BytesMut};
use futures_util::stream;
use http_body_util::combinators::UnsyncBoxBody;
use http_body_util::{BodyExt, Empty, Full, StreamBody};
use hyper::body::Frame;
use rede_core::config::Config;
use rede_core::path::safe_open;
use rede_core::protocol::Fetch;
use rede_core::protocol::{HASH_HEADER, STATUS_HEADER, UPLOAD_PATH};
use rede_core::tr;
use std::error::Error;
use std::fs::File;
use std::io::{self, ErrorKind, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::sync::OwnedSemaphorePermit;
use tokio::time::Instant;

#[derive(Debug, PartialEq)]
enum Range {
    Full,
    /// Primer y último byte, ambos incluidos.
    Part(u64, u64),
    Unsatisfiable,
}

fn parse_range(header: Option<&str>, size: u64) -> Range {
    let number = |s: &str| {
        s.bytes()
            .all(|b| b.is_ascii_digit())
            .then(|| s.parse::<u64>().ok())
            .flatten()
    };
    let Some(spec) = header.and_then(|h| h.strip_prefix("bytes=")) else {
        return Range::Full;
    };
    // Varios rangos a la vez: se permite ignorarlos y mandar el archivo entero.
    if size == 0 || spec.contains(',') {
        return Range::Full;
    }
    let Some((a, b)) = spec.split_once('-') else {
        return Range::Full;
    };
    match (a, b, number(a), number(b)) {
        ("", _, _, Some(0)) => Range::Unsatisfiable,
        ("", _, _, Some(n)) => Range::Part(size - n.min(size), size - 1),
        (_, "", Some(a), _) if a >= size => Range::Unsatisfiable,
        (_, "", Some(a), _) => Range::Part(a, size - 1),
        (_, _, Some(a), Some(b)) if a > b => Range::Full,
        (_, _, Some(a), Some(_)) if a >= size => Range::Unsatisfiable,
        (_, _, Some(a), Some(b)) => Range::Part(a, b.min(size - 1)),
        _ => Range::Full,
    }
}

/// Etiqueta de esta versión del archivo: cambia si se reescribe o se sustituye por otro.
pub(crate) fn etag(meta: &std::fs::Metadata) -> String {
    let modified = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos());
    #[cfg(unix)]
    let file = std::os::unix::fs::MetadataExt::ino(meta);
    // En Windows std no da un identificador del archivo: la fecha de creación distingue dos copias
    // que conservan tamaño y fecha de modificación.
    #[cfg(windows)]
    let file = std::os::windows::fs::MetadataExt::creation_time(meta);
    format!("\"{:x}-{modified:x}-{file:x}\"", meta.len())
}

/// Hasta este tamaño la huella viaja con el propio archivo.
const INLINE_HASH: u64 = 1 << 20;

/// La huella de un archivo pequeño que se va a mandar entero. Se lee dos veces (aquí y al
/// mandarlo), a trozos; si cambia entre medias, quien lo baja ve que no cuadra y repite.
fn small_hash(answer: &mut Answer) -> Option<String> {
    let whole = answer.status == 200;
    let (file, len) = answer.file.as_mut()?;
    if !whole || *len > INLINE_HASH {
        return None;
    }
    let mut hasher = blake3::Hasher::new();
    let read = hash::feed(&mut hasher, file, *len, || true);
    // En Windows leer por posición mueve el cursor.
    file.seek(SeekFrom::Start(0)).ok()?;
    read.ok()?;
    Some(hasher.finalize().to_hex().to_string())
}

/// La huella, y después se vuelve a mirar: si mientras se leía ha dejado de compartirse, 404.
pub(crate) fn hashed(answer: &mut Answer, still_shared: &StillShared) -> Option<String> {
    let hash = small_hash(answer);
    if answer.file.is_some() && !still_shared() {
        *answer = Answer::refused(404, None);
        return None;
    }
    hash
}

pub(crate) struct Answer {
    pub(crate) status: u16,
    pub(crate) etag: Option<String>,
    pub(crate) content_range: Option<String>,
    /// El archivo, ya colocado en el primer byte a mandar, y cuántos bytes mandar.
    pub(crate) file: Option<(File, u64)>,
}

/// Comprueba de nuevo, mientras se manda, que sigue compartido.
pub(crate) type StillShared = Arc<dyn Fn() -> bool + Send + Sync>;

/// La respuesta a un pedido y su vigilante.
pub(crate) fn ready(home: PathBuf, user_home: PathBuf, fetch: &Fetch) -> (Answer, StillShared) {
    let (answer, root) = prepare(&home, &user_home, fetch);
    (answer, watcher(home, user_home, fetch.share.clone(), root))
}

/// La misma carpeta con el mismo nombre: reutilizar el nombre para otra también corta.
pub(crate) fn watcher(
    home: PathBuf,
    user_home: PathBuf,
    share: String,
    root: Option<PathBuf>,
) -> StillShared {
    Arc::new(move || {
        Config::load(&home, &user_home).is_ok_and(|c| c.shares.get(&share) == root.as_ref())
    })
}

impl Answer {
    fn refused(status: u16, content_range: Option<String>) -> Self {
        Answer {
            status,
            etag: None,
            content_range,
            file: None,
        }
    }
}

/// La respuesta al pedido y la carpeta de la que sale, para vigilar que siga compartida.
pub(crate) fn prepare(home: &Path, user_home: &Path, fetch: &Fetch) -> (Answer, Option<PathBuf>) {
    let refuse = |status, content_range| (Answer::refused(status, content_range), None);
    // Se lee la config de ahora, no el índice: así `unshare` corta al momento.
    let config = match Config::load(home, user_home) {
        Ok(c) => c,
        Err(e) => {
            eprintln!(
                "{}",
                tr!(
                    "cannot read the config: {e}",
                    "no puedo leer la config: {e}"
                )
            );
            return refuse(404, None);
        }
    };
    let Some(root) = config.shares.get(&fetch.share) else {
        return refuse(404, None);
    };
    let (mut file, meta) = match safe_open(root, &fetch.path) {
        Ok(opened) => opened,
        Err(e) if e.kind() == ErrorKind::PermissionDenied => return refuse(403, None),
        Err(_) => return refuse(404, None),
    };
    let size = meta.len();
    let tag = etag(&meta);
    // Con otra versión a medias, un trozo de esta lo estropearía: va entero.
    let range = fetch
        .range
        .as_deref()
        .filter(|_| fetch.if_range.as_ref().is_none_or(|t| *t == tag));
    let mut answer = match parse_range(range, size) {
        Range::Full => Answer {
            status: 200,
            etag: None,
            content_range: None,
            file: Some((file, size)),
        },
        Range::Unsatisfiable => Answer::refused(416, Some(format!("bytes */{size}"))),
        Range::Part(first, last) => {
            if file.seek(SeekFrom::Start(first)).is_err() {
                return refuse(404, None);
            }
            Answer {
                status: 206,
                etag: None,
                content_range: Some(format!("bytes {first}-{last}/{size}")),
                file: Some((file, last - first + 1)),
            }
        }
    };
    answer.etag = Some(tag);
    (answer, Some(root.clone()))
}

pub(crate) fn body_of(
    file: Option<(File, u64)>,
    still_shared: StillShared,
) -> UnsyncBoxBody<Bytes, io::Error> {
    let Some((file, len)) = file else {
        return Empty::new().map_err(|never| match never {}).boxed_unsync();
    };
    let start = (tokio::fs::File::from_std(file), len, Instant::now());
    let chunks = stream::try_unfold(start, move |(mut file, left, mut checked)| {
        let still_shared = still_shared.clone();
        async move {
            // Se leen exactamente `left` bytes: si el archivo crece, lo nuevo no se manda.
            if left == 0 {
                return Ok(None);
            }
            // Una descarga puede durar horas: un `unshare` también tiene que cortar esta.
            if checked.elapsed() >= Duration::from_secs(1) {
                if !tokio::task::spawn_blocking(move || still_shared()).await? {
                    return Err(io::Error::new(
                        ErrorKind::PermissionDenied,
                        tr!("no longer shared", "se ha dejado de compartir"),
                    ));
                }
                checked = Instant::now();
            }
            let mut buf = BytesMut::with_capacity(left.min(256 << 10) as usize);
            let n = (&mut file)
                .take(left.min(256 << 10))
                .read_buf(&mut buf)
                .await?;
            if n == 0 {
                return Err(io::Error::new(
                    ErrorKind::UnexpectedEof,
                    tr!(
                        "the file shrank while being sent",
                        "el archivo encogió mientras se enviaba"
                    ),
                ));
            }
            Ok(Some((
                Frame::data(buf.freeze()),
                (file, left - n as u64, checked),
            )))
        }
    });
    StreamBody::new(chunks).boxed_unsync()
}

#[allow(clippy::too_many_arguments)]
async fn send(
    host: &str,
    token: &str,
    pin: [u8; 32],
    home: PathBuf,
    user_home: PathBuf,
    fetch: Fetch,
    has_room: bool,
    thumb: bool,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Va dentro de una URL: solo se acepta lo que el hub genera de verdad.
    if fetch.req_id.is_empty() || !fetch.req_id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(tr!("invalid request number", "número de pedido no válido").into());
    }
    let uri = format!("{UPLOAD_PATH}/{}", fetch.req_id);
    let share = fetch.share.clone();
    let (h, u) = (home.clone(), user_home.clone());
    let (answer, still_shared, hash) = tokio::task::spawn_blocking(move || {
        // Si ya hay demasiadas subidas, ni se abre el archivo: el hub recibe un 503.
        let (mut answer, root) = if has_room {
            prepare(&h, &u, &fetch)
        } else {
            (Answer::refused(503, None), None)
        };
        let still_shared = watcher(h, u, share, root);
        let hash = (!thumb)
            .then(|| hashed(&mut answer, &still_shared))
            .flatten();
        (answer, still_shared, hash)
    })
    .await?;
    if thumb {
        return send_thumb(host, token, pin, uri, answer, still_shared).await;
    }
    let length = answer.file.as_ref().map_or(0, |(_, len)| *len);
    let mut request = hyper::Request::post(uri)
        .header("host", host)
        .header("authorization", format!("Bearer {token}"))
        .header("content-length", length)
        .header(STATUS_HEADER, answer.status);
    if let Some(tag) = &answer.etag {
        request = request.header("etag", tag);
    }
    if let Some(range) = &answer.content_range {
        request = request.header("content-range", range);
    }
    if let Some(hash) = &hash {
        request = request.header(HASH_HEADER, hash);
    }
    let body = body_of(answer.file, still_shared).map_err(Into::into);
    let request = request.body(body.boxed_unsync())?;
    // shortcut: si el hub desaparece sin cerrar, la escritura espera al timeout de TCP.
    // La respuesta (204, sin cuerpo) llega cuando el hub ya no quiere más.
    crate::pool::send(host, pin, request).await?;
    Ok(())
}

/// En vez del archivo, su miniatura. Se vuelve a mirar `unshare` después de hacerla.
async fn send_thumb(
    host: &str,
    token: &str,
    pin: [u8; 32],
    uri: String,
    answer: Answer,
    still_shared: StillShared,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let mut status = answer.status;
    let mut data = Vec::new();
    if let Some((file, _)) = answer.file {
        let extractor = std::env::current_exe()?;
        let small = tokio::task::spawn_blocking(move || {
            rede_index::extract::thumbnail(file, &extractor)
                .map(|small| small.filter(|_| still_shared()))
        })
        .await??;
        match small {
            Some(small) => data = small,
            None => status = 404,
        }
    }
    let body = Full::new(Bytes::from(data.clone())).map_err(|never| match never {});
    let request = hyper::Request::post(uri)
        .header("host", host)
        .header("authorization", format!("Bearer {token}"))
        .header("content-length", data.len())
        .header(STATUS_HEADER, status)
        .body(body.map_err(Into::into).boxed_unsync())?;
    crate::pool::send(host, pin, request).await?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn run(
    host: String,
    token: String,
    pin: [u8; 32],
    home: PathBuf,
    user_home: PathBuf,
    fetch: Fetch,
    permit: Option<OwnedSemaphorePermit>,
    thumb: bool,
) {
    let what = format!("{}/{}", fetch.share, fetch.path);
    // El permiso se queda aquí hasta que acaba la subida.
    let has_room = permit.is_some();
    if let Err(e) = send(&host, &token, pin, home, user_home, fetch, has_room, thumb).await {
        eprintln!(
            "{}",
            tr!(
                "upload of {what:?} did not finish: {e}",
                "la subida de {what:?} no terminó: {e}"
            )
        );
    }
    drop(permit);
}

#[cfg(test)]
mod tests {
    use super::*;
    use Range::{Full, Part, Unsatisfiable};

    #[test]
    fn rangos() {
        for (header, size, expected) in [
            ("bytes=0-99", 1000, Part(0, 99)),
            ("bytes=900-", 1000, Part(900, 999)),
            ("bytes=-100", 1000, Part(900, 999)),
            ("bytes=-5000", 1000, Part(0, 999)),
            ("bytes=0-5000", 1000, Part(0, 999)),
            ("bytes=1000-", 1000, Unsatisfiable),
            ("bytes=1000-1005", 1000, Unsatisfiable),
            ("bytes=-0", 1000, Unsatisfiable),
            ("bytes=0-10", 0, Full),
            ("bytes=5-3", 1000, Full),
            ("bytes=0-1,5-6", 1000, Full),
            ("items=0-1", 1000, Full),
            ("bytes=abc", 1000, Full),
            ("bytes=+1-5", 1000, Full),
            ("bytes=99999999999999999999999-", 1000, Full),
        ] {
            assert_eq!(parse_range(Some(header), size), expected, "{header}");
        }
        assert_eq!(parse_range(None, 1000), Full);
    }
}
