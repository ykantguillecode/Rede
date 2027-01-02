//! Recibir un archivo que manda otro equipo: solo si aquí se ha elegido una carpeta de entrada,
//! siempre dentro de ella, sin pisar nada y sin dejar nada a medias.

use crate::{hash, pool};
use http_body_util::{BodyExt, Empty};
use hyper::body::{Bytes, Incoming};
use rede_core::config::Config;
use rede_core::incoming::{clean_name, free_space, mark_downloaded, place, transfer_temp};
use rede_core::protocol::{
    AgentMsg, Answer, HASH_TAIL, INBOX_PATH, Offer, Push, Resume, STATUS_HEADER, transfer_id_ok,
};
use rede_core::tr;
use std::collections::{BTreeMap, HashSet};
use std::io::{self, ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncWriteExt, BufWriter};
use tokio::sync::OwnedSemaphorePermit;
use tokio::time::{Instant, timeout};

/// Archivos que se reciben a la vez.
pub(crate) const MAX_RECEIVING: usize = 4;
/// Lo que tiene que quedar libre en el disco después de recibir.
const MARGIN: u64 = 256 << 20;
/// Silencio que se aguanta a mitad de un archivo.
const IDLE: Duration = Duration::from_secs(60);

/// Bytes prometidos a las recepciones en curso: dos a la vez no pueden contar con el mismo hueco.
static RESERVED: AtomicU64 = AtomicU64::new(0);

struct Reserved(u64);

impl Reserved {
    /// Apunta `size` y devuelve también cuánto hay prometido en total, contándolo.
    fn new(size: u64) -> (Reserved, u64) {
        // El tope evita que un tamaño disparatado dé la vuelta al contador.
        let size = size.min(1 << 50);
        let before = RESERVED.fetch_add(size, Ordering::Relaxed);
        (Reserved(size), before + size)
    }
}

impl Drop for Reserved {
    fn drop(&mut self) {
        RESERVED.fetch_sub(self.0, Ordering::Relaxed);
    }
}

/// Envíos que se están recibiendo: el mismo dos veces a la vez no, y la limpieza no los toca.
static ACTIVE: Mutex<Option<HashSet<String>>> = Mutex::new(None);

fn active_ids() -> MutexGuard<'static, Option<HashSet<String>>> {
    ACTIVE.lock().unwrap_or_else(PoisonError::into_inner)
}

struct Active(String);

impl Active {
    fn new(id: &str) -> Option<Active> {
        active_ids()
            .get_or_insert_default()
            .insert(id.to_owned())
            .then(|| Active(id.to_owned()))
    }
}

impl Drop for Active {
    fn drop(&mut self) {
        if let Some(ids) = active_ids().as_mut() {
            ids.remove(&self.0);
        }
    }
}

fn part_of(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!(".rede-{id}.part"))
}

fn note_of(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!(".rede-{id}.json"))
}

fn forget(dir: &Path, id: &str) {
    let _ = std::fs::remove_file(part_of(dir, id));
    let _ = std::fs::remove_file(note_of(dir, id));
}

/// Lo que se sabe de un envío a medias.
#[derive(serde::Serialize, serde::Deserialize)]
struct Note {
    v: u8,
    name: String,
    total: u64,
    stamp: String,
    created: u64,
}

/// Sin seguir enlaces y sin quedarse esperando si alguien ha dejado ahí una tubería.
fn read_note(dir: &Path, id: &str) -> Option<Note> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(
        &mut options,
        libc::O_NOFOLLOW | libc::O_NONBLOCK,
    );
    // FILE_FLAG_OPEN_REPARSE_POINT: se abre el enlace, no a dónde apunta.
    #[cfg(windows)]
    std::os::windows::fs::OpenOptionsExt::custom_flags(&mut options, 0x0020_0000);
    let file = options.open(note_of(dir, id)).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(16 << 10).read_to_end(&mut bytes).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Deja `bytes` en `path` pasando por un temporal nuevo, que solo su dueño puede leer.
fn replace(tmp: &Path, path: &Path, bytes: &[u8]) -> io::Result<()> {
    // `create_new` no escribe sobre nada ni sigue enlaces: lo que quedara de antes se quita.
    let _ = std::fs::remove_file(tmp);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let written = options
        .open(tmp)
        .and_then(|mut f| f.write_all(bytes))
        .and_then(|()| std::fs::rename(tmp, path));
    if written.is_err() {
        let _ = std::fs::remove_file(tmp);
    }
    written
}

/// Los últimos envíos que llegaron enteros: si se pierde la respuesta, no se guardan dos veces.
#[derive(serde::Serialize, serde::Deserialize)]
struct Done {
    id: String,
    name: String,
}

const MAX_DONE: usize = 1000;

fn received(home: &Path) -> Vec<Done> {
    std::fs::read(home.join("received.json"))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

fn remember(home: &Path, id: &str, name: &str) -> io::Result<()> {
    static WRITING: Mutex<()> = Mutex::new(());
    let _turn = WRITING.lock().unwrap_or_else(PoisonError::into_inner);
    let mut done = received(home);
    done.push(Done {
        id: id.into(),
        name: name.into(),
    });
    let old = done.len().saturating_sub(MAX_DONE);
    done.drain(..old);
    // Sin `fsync`: tras un corte de luz, como mucho un reintento repite un archivo.
    let tmp = home.join(format!("received.json.tmp.{}", std::process::id()));
    replace(
        &tmp,
        &home.join("received.json"),
        &serde_json::to_vec(&done)?,
    )
}

/// Contesta a un `HubMsg::Offer`: cuánto hay ya de este envío.
pub(crate) fn offer(home: &Path, user_home: &Path, offer: &Offer) -> Answer {
    let have = |status, offset, name| Answer::Have {
        status,
        offset,
        name,
    };
    let no = |status| have(status, 0, String::new());
    let id = &offer.id;
    if !transfer_id_ok(id) || offer.name.len() > 255 || offer.stamp.len() > 100 {
        return no(403);
    }
    if let Some(done) = received(home).into_iter().find(|d| d.id == *id) {
        return have(208, 0, done.name);
    }
    let Some(_active) = Active::new(id) else {
        return no(429);
    };
    let Some(dir) = inbox(home, user_home) else {
        return no(403);
    };
    let part = part_of(&dir, id);
    let old = read_note(&dir, id).filter(|n| n.total == offer.size && n.stamp == offer.stamp);
    // Solo un archivo normal: nunca se continúa escribiendo a través de un enlace.
    let offset = std::fs::symlink_metadata(&part)
        .ok()
        .filter(|m| old.is_some() && m.is_file() && m.len() <= offer.size)
        .map_or(0, |m| m.len());
    if decide(home, user_home, offer.size - offset, true).is_err() {
        return no(507);
    }
    if offset == 0 {
        // Lo que hubiera no sirve (si es un enlace, se quita el enlace y no a dónde apunta).
        let _ = std::fs::remove_file(&part);
    }
    if old.is_none() {
        // Sitio para la nueva: nunca se guardan más de `MAX_LEFT`.
        sweep_to(&dir, MAX_LEFT - 1);
        let note = Note {
            v: 1,
            name: offer.name.clone(),
            total: offer.size,
            stamp: offer.stamp.clone(),
            created: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_secs()),
        };
        let saved = serde_json::to_vec(&note)
            .map_err(io::Error::from)
            .and_then(|bytes| {
                let tmp = dir.join(format!(".rede-{id}.json.tmp.{}", std::process::id()));
                replace(&tmp, &note_of(&dir, id), &bytes)
            });
        if saved.is_err() {
            return no(507);
        }
    }
    have(200, offset, String::new())
}

/// Borra el temporal pase lo que pase, también si se cae la conexión y la tarea se abandona.
/// Si ya se ha colocado, no queda nada que borrar.
struct Leftover(PathBuf);

impl Drop for Leftover {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Lo que hace falta para hablar con el hub.
pub(crate) struct Link {
    pub host: String,
    pub token: String,
    pub pin: [u8; 32],
}

/// La carpeta de entrada de ahora mismo (se relee: apagarla corta en el acto).
fn inbox(home: &Path, user_home: &Path) -> Option<PathBuf> {
    let dir = Config::load(home, user_home).ok()?.inbox?;
    // Si la carpeta se ha cambiado por un enlace a otro sitio, ya no es la que se eligió.
    (std::fs::canonicalize(&dir).ok()? == dir).then_some(dir)
}

/// Qué contestar: la carpeta donde escribir, o por qué no.
fn decide(home: &Path, user_home: &Path, size: u64, has_room: bool) -> Result<PathBuf, u16> {
    if !has_room {
        return Err(429);
    }
    let dir = inbox(home, user_home).ok_or(403u16)?;
    match free_space(&dir) {
        Ok(free) if free >= size.saturating_add(MARGIN) => Ok(dir),
        _ => Err(507),
    }
}

/// De dónde sale el cuerpo: se recoge del hub, o ya viene en la petición de quien envía.
pub(crate) enum Source {
    Hub(Link),
    Direct(Incoming),
}

/// La bandeja está encendida.
pub(crate) fn open(home: &Path, user_home: &Path) -> bool {
    inbox(home, user_home).is_some()
}

/// Atiende un `Push` de principio a fin y devuelve lo que hay que contarle al hub.
pub(crate) async fn receive(
    link: Link,
    home: PathBuf,
    user_home: PathBuf,
    push: Push,
    permit: Option<OwnedSemaphorePermit>,
) -> AgentMsg {
    let req_id = push.req_id.clone();
    let source = Source::Hub(link);
    let (status, name) = outcome(source, home, user_home, push, permit.is_some()).await;
    AgentMsg::Received {
        req_id,
        status,
        name,
    }
}

/// (código, nombre con el que ha quedado).
pub(crate) async fn outcome(
    source: Source,
    home: PathBuf,
    user_home: PathBuf,
    push: Push,
    has_room: bool,
) -> (u16, String) {
    let what = push.name.clone();
    match take(source, home, user_home, push, has_room).await {
        Ok(done) => done,
        Err(e) => {
            eprintln!(
                "{}",
                tr!(
                    "could not receive {what:?}: {e}",
                    "no he podido recibir {what:?}: {e}"
                )
            );
            (500, String::new())
        }
    }
}

/// El cuerpo del archivo. Al hub se le dice además si se quiere; a quien envía directo se lo dice
/// la respuesta.
async fn pick_up(source: Source, req_id: &str, status: u16) -> io::Result<Incoming> {
    let link = match source {
        Source::Hub(link) => link,
        Source::Direct(body) => return Ok(body),
    };
    let request = hyper::Request::get(format!("{INBOX_PATH}/{req_id}"))
        .header("host", &link.host)
        .header("authorization", format!("Bearer {}", link.token))
        .header(STATUS_HEADER, status)
        .body(
            Empty::<Bytes>::new()
                .map_err(|never| match never {})
                .boxed_unsync(),
        )
        .map_err(io::Error::other)?;
    // Por una conexión guardada si la hay: con muchos archivos pequeños se nota.
    let response = timeout(IDLE, pool::send(&link.host, link.pin, request))
        .await
        .map_err(|_| io::Error::from(ErrorKind::TimedOut))??;
    if response.status() != hyper::StatusCode::OK {
        return Err(io::Error::other(format!(
            "the hub answered {}",
            response.status()
        )));
    }
    Ok(response.into_body())
}

async fn take(
    source: Source,
    home: PathBuf,
    user_home: PathBuf,
    push: Push,
    has_room: bool,
) -> io::Result<(u16, String)> {
    // Va dentro de una URL y del nombre del temporal: solo lo que el hub genera de verdad.
    if push.req_id.is_empty()
        || push.req_id.len() > 64
        || !push.req_id.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err(io::Error::from(ErrorKind::InvalidData));
    }
    let id = push.resume.as_ref().map_or(&push.req_id, |r| &r.id).clone();
    if push.resume.is_some() && !transfer_id_ok(&id) {
        return Err(io::Error::from(ErrorKind::InvalidData));
    }
    let (_reserved, size) = Reserved::new(push.size);
    let (h, u) = (home.clone(), user_home.clone());
    let decided = tokio::task::spawn_blocking(move || decide(&h, &u, size, has_room))
        .await
        .map_err(io::Error::other)?;
    let dir = match decided {
        Ok(dir) => dir,
        Err(status) => {
            // El hub tiene a alguien esperando: la respuesta negativa también se entrega.
            let _ = pick_up(source, &push.req_id, status).await;
            return Ok((status, String::new()));
        }
    };
    let Some(active) = Active::new(&id) else {
        let _ = pick_up(source, &push.req_id, 429).await;
        return Ok((429, String::new()));
    };
    // Con el id ya apartado: si ya llegó entero, no se guarda otra vez.
    if push.resume.is_some()
        && let Some(done) = received(&home).into_iter().find(|d| d.id == id)
    {
        let _ = pick_up(source, &push.req_id, 429).await;
        return Ok((201, done.name));
    }
    let body = pick_up(source, &push.req_id, 200).await?;
    if let Some(resume) = &push.resume {
        let still_wanted = wanted(&home, &user_home, &dir);
        return resumed(body, &home, dir, &push, resume, active, still_wanted).await;
    }
    let part = part_of(&dir, &push.req_id);
    let _leftover = Leftover(part.clone());
    let still_wanted = wanted(&home, &user_home, &dir);
    let written = write(body, &part, push.size, still_wanted).await;
    let placed = match written {
        Ok(()) => {
            let (part, name) = (part.clone(), clean_name(&push.name));
            tokio::task::spawn_blocking(move || {
                mark_downloaded(&part);
                place(&part, &dir, &name)
            })
            .await
            .map_err(io::Error::other)
            .and_then(|r| r)
        }
        Err(e) => Err(e),
    };
    Ok((201, announce(&placed?)))
}

/// ¿Sigue siendo `dir` la carpeta de entrada?
fn wanted(home: &Path, user_home: &Path, dir: &Path) -> impl Fn() -> bool + use<> {
    let (home, user_home, dir) = (home.to_owned(), user_home.to_owned(), dir.to_owned());
    move || inbox(&home, &user_home).as_ref() == Some(&dir)
}

fn announce(path: &Path) -> String {
    println!("{}", tr!("received {}", "recibido {}", path.display()));
    path.file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned()
}

/// Abre el temporal de un envío reanudable, para añadir al final y releerlo.
async fn open_part(part: &Path, offset: u64) -> io::Result<tokio::fs::File> {
    let mut options = tokio::fs::OpenOptions::new();
    options.read(true).append(true);
    #[cfg(unix)]
    options.mode(0o600);
    // Tampoco si lo han cambiado por un enlace después de mirarlo.
    #[cfg(unix)]
    options.custom_flags(libc::O_NOFOLLOW);
    // FILE_FLAG_OPEN_REPARSE_POINT: se abre el enlace, no a dónde apunta.
    #[cfg(windows)]
    options.custom_flags(0x0020_0000);
    if offset == 0 {
        // `create_new`: nunca escribe sobre algo que ya esté, ni sigue un enlace.
        options.create_new(true);
    } else if !std::fs::symlink_metadata(part)?.is_file() {
        return Err(io::Error::from(ErrorKind::InvalidData));
    }
    let file = options.open(part).await?;
    if file.metadata().await?.len() != offset {
        return Err(io::Error::from(ErrorKind::InvalidData));
    }
    Ok(file)
}

/// Un envío que se puede cortar: lo recibido se queda para seguir, y solo se coloca si la huella
/// del archivo entero es la que manda quien envía.
async fn resumed(
    body: Incoming,
    home: &Path,
    dir: PathBuf,
    push: &Push,
    resume: &Resume,
    active: Active,
    still_wanted: impl Fn() -> bool + Send + 'static,
) -> io::Result<(u16, String)> {
    let Resume { id, offset, total } = resume;
    let left = total
        .checked_sub(*offset)
        .filter(|left| left.checked_add(HASH_TAIL) == Some(push.size))
        .ok_or_else(|| io::Error::from(ErrorKind::InvalidData))?;
    // Sin nota solo vale empezar de cero (un archivo pequeño, sin oferta): no se podrá seguir.
    let note = read_note(&dir, id);
    let kept = note.is_some();
    if note.map_or(*offset > 0, |n| n.total != *total) {
        return Err(io::Error::from(ErrorKind::InvalidData));
    }
    let part = part_of(&dir, id);
    let file = open_part(&part, *offset).await?;
    // Sin nota no se puede seguir: el temporal se borra pase lo que pase.
    let leftover = (!kept).then(|| Leftover(part.clone()));
    let mut file = BufWriter::with_capacity(256 << 10, file);
    // Al seguir uno a medias la huella se calcula al final, del disco: hacerlo antes de leer la red
    // pararía el envío más de lo que el hub aguarda.
    let mut hasher = (*offset == 0).then(blake3::Hasher::new);
    let poured = pour(
        body,
        &mut file,
        left,
        HASH_TAIL as usize,
        hasher.as_mut(),
        &still_wanted,
    )
    .await;
    // Aunque se haya cortado: lo recibido tiene que estar en disco para poder seguir.
    let flushed = file.flush().await;
    let tail = match poured {
        Ok(tail) => tail,
        Err(e) => {
            if !kept || !still_wanted() {
                forget(&dir, id);
            }
            return Err(e);
        }
    };
    flushed?;
    let file = file.into_inner().into_std().await;
    let total = *total;
    // Releer uno grande tarda: apagar la bandeja mientras tanto también corta.
    let (file, digest, still_wanted) = tokio::task::spawn_blocking(move || {
        let digest = match hasher {
            Some(hasher) => Ok(hasher.finalize()),
            None => {
                let mut hasher = blake3::Hasher::new();
                let mut checked = Instant::now();
                hash::feed(&mut hasher, &file, total, || {
                    if checked.elapsed() < Duration::from_secs(1) {
                        return true;
                    }
                    checked = Instant::now();
                    still_wanted()
                })
                .map(|()| hasher.finalize())
            }
        };
        (file, digest, still_wanted)
    })
    .await
    .map_err(io::Error::other)?;
    let digest = match digest {
        Ok(digest) => digest,
        Err(e) => {
            if !kept || !still_wanted() {
                forget(&dir, id);
            }
            return Err(e);
        }
    };
    if tail != digest.as_bytes() {
        forget(&dir, id);
        return Ok((422, String::new()));
    }
    let (home, id, name) = (home.to_owned(), id.clone(), clean_name(&push.name));
    let path = tokio::task::spawn_blocking(move || {
        // Se sueltan al acabar aquí, no si se cancela la tarea: otra oferta no puede cambiar el
        // temporal mientras este se coloca. Primero se borra el resto y luego se libera el id.
        let _held = (leftover, active);
        file.sync_all()?;
        drop(file);
        mark_downloaded(&part);
        if !still_wanted() {
            forget(&dir, &id);
            return Err(io::Error::from(ErrorKind::PermissionDenied));
        }
        let path = place(&part, &dir, &name)?;
        let saved = path.file_name().unwrap_or_default().to_string_lossy();
        // El archivo ya está: si no se puede apuntar, un reintento como mucho lo repetiría.
        let _ = remember(&home, &id, &saved);
        let _ = std::fs::remove_file(note_of(&dir, &id));
        Ok::<_, io::Error>(path)
    })
    .await
    .map_err(io::Error::other)??;
    Ok((201, announce(&path)))
}

/// Escribe exactamente `size` bytes en un archivo nuevo, que solo su dueño puede leer.
async fn write(
    body: impl hyper::body::Body<Data = Bytes, Error: std::fmt::Display> + Unpin,
    part: &Path,
    size: u64,
    still_wanted: impl Fn() -> bool,
) -> io::Result<()> {
    // `create_new`: nunca escribe sobre algo que ya esté, ni sigue un enlace.
    let mut options = tokio::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);
    let mut file = BufWriter::with_capacity(256 << 10, options.open(part).await?);
    pour(body, &mut file, size, 0, None, &still_wanted).await?;
    file.flush().await?;
    file.get_ref().sync_all().await
}

/// Del cuerpo, `size` bytes van al archivo (y a la huella) y los `tail` siguientes se devuelven:
/// ni uno más ni uno menos.
async fn pour(
    mut body: impl hyper::body::Body<Data = Bytes, Error: std::fmt::Display> + Unpin,
    file: &mut BufWriter<tokio::fs::File>,
    size: u64,
    tail: usize,
    mut hasher: Option<&mut blake3::Hasher>,
    still_wanted: &impl Fn() -> bool,
) -> io::Result<Vec<u8>> {
    let mut total = 0u64;
    let mut end = Vec::new();
    let mut checked = Instant::now();
    while let Some(frame) = timeout(IDLE, body.frame())
        .await
        .map_err(|_| io::Error::from(ErrorKind::TimedOut))?
    {
        let frame = frame.map_err(|e| io::Error::other(e.to_string()))?;
        let Ok(mut data) = frame.into_data() else {
            continue;
        };
        let rest = data.split_off((size - total).min(data.len() as u64) as usize);
        if end.len() + rest.len() > tail {
            return Err(io::Error::from(ErrorKind::InvalidData));
        }
        end.extend_from_slice(&rest);
        total += data.len() as u64;
        if checked.elapsed() >= Duration::from_secs(1) {
            checked = Instant::now();
            if !still_wanted() {
                return Err(io::Error::from(ErrorKind::PermissionDenied));
            }
        }
        if let Some(hasher) = hasher.as_deref_mut() {
            hasher.update(&data);
        }
        file.write_all(&data).await?;
    }
    if total != size || end.len() != tail || !still_wanted() {
        return Err(io::Error::from(ErrorKind::UnexpectedEof));
    }
    Ok(end)
}

/// Restos que se guardan para poder seguir un envío, como mucho.
const MAX_LEFT: usize = 32;
const KEEP: Duration = Duration::from_secs(7 * 24 * 3600);

/// Lo que dejaron a medias los cortes. Solo los temporales propios, y nunca los que están en uso.
pub(crate) fn sweep(dir: &Path) {
    sweep_to(dir, MAX_LEFT);
}

fn sweep_to(dir: &Path, max: usize) {
    // id -> (hay .part, hay .json, último cambio). El cerrojo se mantiene: que no empiece ninguno.
    let active = active_ids();
    let mut left = BTreeMap::<String, (bool, bool, SystemTime)>::new();
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let Some((id, ext)) = name.to_str().and_then(transfer_temp) else {
            continue;
        };
        if active.as_ref().is_some_and(|a| a.contains(id)) {
            continue;
        }
        // Una nota a medio escribir que nadie está escribiendo.
        if ext.starts_with("json.tmp.") {
            let _ = std::fs::remove_file(entry.path());
            continue;
        }
        // `DirEntry::metadata` no sigue enlaces.
        let changed = entry
            .metadata()
            .and_then(|m| m.modified())
            .unwrap_or(UNIX_EPOCH);
        let seen = left
            .entry(id.to_owned())
            .or_insert((false, false, UNIX_EPOCH));
        seen.0 |= ext == "part";
        seen.1 |= ext == "json";
        seen.2 = seen.2.max(changed);
    }
    let mut kept = Vec::new();
    for (id, (part, note, changed)) in left {
        if changed.elapsed().is_ok_and(|age| age > KEEP) || (part && !note) {
            forget(dir, &id);
        } else {
            kept.push((changed, id));
        }
    }
    kept.sort();
    for (_, id) in kept.iter().take(kept.len().saturating_sub(max)) {
        forget(dir, id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use http_body_util::Full;

    fn home_with_inbox() -> (tempfile::TempDir, PathBuf, PathBuf, PathBuf) {
        let t = tempfile::tempdir().unwrap();
        let user = t.path().canonicalize().unwrap();
        let home = user.join(".rede");
        let dir = user.join("recibido");
        std::fs::create_dir_all(&dir).unwrap();
        let mut cfg = Config::default();
        cfg.set_inbox(&home, &user, Some(&dir)).unwrap();
        cfg.save(&home).unwrap();
        (t, home, user, dir)
    }

    #[test]
    fn solo_se_acepta_si_hay_sitio_y_esta_encendido() {
        let (_t, home, user, dir) = home_with_inbox();
        assert_eq!(decide(&home, &user, 1, true), Ok(dir.clone()));
        assert_eq!(decide(&home, &user, 1, false), Err(429));
        assert_eq!(decide(&home, &user, u64::MAX, true), Err(507));
        #[cfg(unix)]
        {
            // La carpeta cambiada por un enlace a otro sitio ya no vale.
            let other = user.join("otra");
            std::fs::create_dir(&other).unwrap();
            std::fs::remove_dir(&dir).unwrap();
            std::os::unix::fs::symlink(&other, &dir).unwrap();
            assert_eq!(decide(&home, &user, 1, true), Err(403));
        }
        Config::default().save(&home).unwrap();
        assert_eq!(decide(&home, &user, 1, true), Err(403));
    }

    #[tokio::test]
    async fn lo_que_no_mide_lo_anunciado_no_vale() {
        let t = tempfile::tempdir().unwrap();
        let body = || Full::new(Bytes::from_static(b"hola"));
        for (name, size) in [("corto", 9), ("largo", 2)] {
            assert!(
                write(body(), &t.path().join(name), size, || true)
                    .await
                    .is_err()
            );
        }
        assert!(
            write(body(), &t.path().join("off"), 4, || false)
                .await
                .is_err()
        );
        let ok = t.path().join("bien");
        write(body(), &ok, 4, || true).await.unwrap();
        assert_eq!(std::fs::read(&ok).unwrap(), b"hola");
        assert!(write(body(), &ok, 4, || true).await.is_err(), "no pisa");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(ok.metadata().unwrap().permissions().mode() & 0o177, 0);
        }
    }

    #[test]
    fn la_limpieza_no_toca_lo_ajeno_ni_lo_activo() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path();
        let id = |n: usize| format!("{n:032x}");
        let old = SystemTime::now() - KEEP - Duration::from_secs(60);
        let age = |path: PathBuf, when| {
            std::fs::File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(when)
                .unwrap();
        };
        let foreign = [".rede-ab.part", "otro.part", ".rede-nota", "a.json"];
        for name in foreign {
            std::fs::write(dir.join(name), "x").unwrap();
            age(dir.join(name), old);
        }
        // Viejo, sin nota, y en uso aunque sea viejo.
        for (n, note) in [(1, true), (2, false), (3, true)] {
            std::fs::write(part_of(dir, &id(n)), "x").unwrap();
            if note {
                std::fs::write(note_of(dir, &id(n)), "x").unwrap();
            }
        }
        for n in [1, 3] {
            age(part_of(dir, &id(n)), old);
            age(note_of(dir, &id(n)), old);
        }
        let _busy = Active::new(&id(3)).unwrap();
        assert!(Active::new(&id(3)).is_none(), "el mismo a la vez no");
        sweep(dir);
        assert!(!part_of(dir, &id(1)).exists() && !note_of(dir, &id(1)).exists());
        assert!(!part_of(dir, &id(2)).exists());
        assert!(part_of(dir, &id(3)).exists() && note_of(dir, &id(3)).exists());
        assert!(foreign.iter().all(|n| dir.join(n).exists()));

        // De los recientes sobran los más viejos.
        for n in 0..MAX_LEFT + 2 {
            let note = note_of(dir, &id(100 + n));
            std::fs::write(&note, "x").unwrap();
            age(
                note,
                SystemTime::now() - Duration::from_secs(1000 - n as u64),
            );
        }
        sweep(dir);
        assert!(!note_of(dir, &id(100)).exists() && !note_of(dir, &id(101)).exists());
        assert!(note_of(dir, &id(102)).exists());
    }

    /// Un `.part` cambiado por un enlace no escribe fuera.
    #[cfg(unix)]
    #[tokio::test]
    async fn un_enlace_en_el_sitio_del_temporal_no_escribe_fuera() {
        let (_t, home, user, dir) = home_with_inbox();
        let outside = user.join("fuera");
        std::fs::write(&outside, "ab").unwrap();
        let id = "ab".repeat(16);
        let part = part_of(&dir, &id);
        std::os::unix::fs::symlink(&outside, &part).unwrap();
        assert!(open_part(&part, 2).await.is_err());
        assert!(open_part(&part, 0).await.is_err());
        let sent = Offer {
            id,
            name: "x".into(),
            size: 4,
            stamp: "s".into(),
        };
        let Answer::Have { status, offset, .. } = offer(&home, &user, &sent) else {
            panic!("no es Have");
        };
        assert_eq!((status, offset), (200, 0));
        assert!(std::fs::symlink_metadata(&part).is_err(), "enlace fuera");
        assert_eq!(std::fs::read(&outside).unwrap(), b"ab");
    }

    #[test]
    fn apagar_o_cambiar_la_bandeja_borra_lo_que_habia_a_medias() {
        let (_t, home, user, dir) = home_with_inbox();
        let other = user.join("otra");
        std::fs::create_dir(&other).unwrap();
        let id = "ab".repeat(16);
        let temps = [
            part_of(&dir, &id),
            note_of(&dir, &id),
            dir.join(format!(".rede-{id}.json.tmp.7")),
        ];
        let keep = [dir.join("foto.jpg"), dir.join(".rede-ab.part")];
        for to in [Some(other.as_path()), None] {
            let mut cfg = Config::default();
            cfg.set_inbox(&home, &user, Some(&dir)).unwrap();
            for file in temps.iter().chain(&keep) {
                std::fs::write(file, "x").unwrap();
            }
            // Volver a elegir la misma no borra nada.
            cfg.set_inbox(&home, &user, Some(&dir)).unwrap();
            assert!(temps.iter().all(|f| f.exists()));
            let old = cfg.set_inbox(&home, &user, to).unwrap().unwrap();
            assert_eq!(old, dir);
            rede_core::incoming::forget_transfers(&old);
            assert!(!temps.iter().any(|f| f.exists()));
            assert!(keep.iter().all(|f| f.exists()));
        }
    }

    #[test]
    fn una_oferta_nueva_no_pasa_del_tope_ni_lee_por_un_enlace() {
        let (_t, home, user, dir) = home_with_inbox();
        for n in 0..MAX_LEFT + 5 {
            let id = format!("{n:032x}");
            let sent = Offer {
                id,
                name: "x".into(),
                size: 4,
                stamp: "s".into(),
            };
            offer(&home, &user, &sent);
        }
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), MAX_LEFT);
        #[cfg(unix)]
        {
            let id = "cd".repeat(16);
            let real = user.join("nota");
            std::fs::write(
                &real,
                r#"{"v":1,"name":"x","total":4,"stamp":"s","created":0}"#,
            )
            .unwrap();
            std::os::unix::fs::symlink(&real, note_of(&dir, &id)).unwrap();
            assert!(read_note(&dir, &id).is_none());
        }
    }
}
