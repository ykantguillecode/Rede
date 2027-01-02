//! Maletines, los dos extremos: quien pulsa «Actualizar» (`prepare` y `apply`) y el otro equipo, que
//! atiende sus peticiones (`serve`). Las operaciones sobre el disco son las mismas en los dos.
//! Nada se pierde si se corta en cualquier punto: un archivo nuevo entra por un temporal comprobado,
//! el que sustituye o se borra va antes a `~/.rede/trash` y el manifiesto se escribe al final.

use crate::inbox::Link;
use crate::pool::{self, Body};
use crate::upload::{self, StillShared};
use crate::web::{self, Target, Who};
use bytes::{Bytes, BytesMut};
use futures_util::{StreamExt, stream};
use http_body_util::{BodyExt, BodyStream, Empty, StreamBody};
use hyper::body::{Frame, Incoming};
use hyper::{Method, Request, StatusCode, header};
use rede_core::auth::{hex, random_bytes};
use rede_core::briefcase::{self as rules, Action, Item, Listing, Manifest, Plan, Side};
use rede_core::config::{Briefcase, Config, create_home, write_atomic};
use rede_core::device::Key;
use rede_core::incoming::numbered;
use rede_core::path::{hidden_or_link, rel_ok, safe_create, safe_open};
use rede_core::protocol::{self, transfer_id_ok};
use rede_core::tr;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::time::{Instant, timeout, timeout_at};

const TEMP: &str = ".rede-tmp-";
const TRASH_LIFE: u64 = 30 * 24 * 3600;
/// Además de la fecha, porque sin reloj de batería (la Pi) la fecha puede saltar: 30 días encendido.
const TRASH_SWEEPS: u32 = 30 * 24;
const STALL: Duration = Duration::from_secs(90);
/// Mirar una carpeta enorme (se calculan todas las huellas) tarda.
const THINKING: Duration = Duration::from_secs(1800);
/// La cabecera de un mensaje: como mucho, un manifiesto o una lista enteros.
const MAX_HEAD: usize = protocol::MAX_MESSAGE;

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn no(message: String) -> io::Error {
    io::Error::other(message)
}

fn changed() -> io::Error {
    no(tr!(
        "it changed since it was looked at: update again",
        "ha cambiado desde que se miró: vuelve a actualizar"
    ))
}

// ---- El disco ----

fn hash_of(file: File) -> io::Result<String> {
    let mut hasher = blake3::Hasher::new();
    hasher.update_reader(file)?;
    Ok(hasher.finalize().to_hex().to_string())
}

fn stamp(meta: &Metadata) -> (u64, Option<SystemTime>) {
    (meta.len(), meta.modified().ok())
}

/// La huella de lo que hay en `rel`, o `None` si no hay nada.
fn current(root: &Path, rel: &str) -> io::Result<Option<(String, Metadata)>> {
    match safe_open(root, rel) {
        Ok((file, meta)) => Ok(Some((hash_of(file)?, meta))),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn slashed(parts: &Path) -> String {
    let parts: Vec<_> = parts.iter().map(|p| p.to_string_lossy()).collect();
    parts.join("/")
}

/// Todo lo que hay en la carpeta, o un error: nunca una lista a medias.
fn list(root: &Path, id: &str) -> io::Result<Listing> {
    rules::check_marker(root, id)?;
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let old = || {
            entry
                .metadata()
                .and_then(|m| m.modified())
                .is_ok_and(|t| t.elapsed().is_ok_and(|age| age.as_secs() > 24 * 3600))
        };
        // Restos de una actualización cortada de golpe.
        if entry.file_name().to_string_lossy().starts_with(TEMP) && old() {
            let _ = fs::remove_file(entry.path());
        }
    }
    let mut listing = Listing::default();
    #[cfg(unix)]
    let disk = std::os::unix::fs::MetadataExt::dev(&fs::metadata(root)?);
    let mut walk = walkdir::WalkDir::new(root).min_depth(1).into_iter();
    while let Some(entry) = walk.next() {
        let entry = entry.map_err(io::Error::from)?;
        let kind = entry.file_type();
        if entry.file_name().as_encoded_bytes().starts_with(b".") {
            // iCloud cambia `X` por `.X.icloud` al sacarlo del disco: no es que se haya borrado.
            let name = entry.file_name().to_string_lossy();
            let evicted = name
                .strip_prefix('.')
                .and_then(|n| n.strip_suffix(".icloud"));
            if let Some(real) = evicted.filter(|n| !n.is_empty()) {
                let path = entry.path().with_file_name(real);
                let parts = path.strip_prefix(root).map_err(io::Error::other)?;
                listing.blocked.push(slashed(parts));
            }
            if kind.is_dir() {
                walk.skip_current_dir();
            }
            continue;
        }
        let parts = entry.path().strip_prefix(root).map_err(io::Error::other)?;
        let rel = slashed(parts);
        let meta = entry.metadata().map_err(io::Error::from)?;
        // Otro disco montado dentro: si un día no está, parecería que se ha borrado todo.
        #[cfg(unix)]
        let mounted = kind.is_dir() && std::os::unix::fs::MetadataExt::dev(&meta) != disk;
        #[cfg(not(unix))]
        let mounted = false;
        let odd = mounted
            || parts.to_str().is_none()
            || !rel_ok(&rel)
            || !(kind.is_file() || kind.is_dir())
            || hidden_or_link(&meta);
        if odd {
            if kind.is_dir() {
                walk.skip_current_dir();
            }
            listing.blocked.push(rel);
        } else if kind.is_file() {
            let (file, before) = safe_open(root, &rel)?;
            let after = file.try_clone()?;
            let hash = hash_of(file)?;
            if stamp(&after.metadata()?) != stamp(&before) {
                // Se está escribiendo ahora mismo: no se toca.
                listing.blocked.push(rel);
                continue;
            }
            listing.files.push(Item {
                path: rel,
                size: before.len(),
                hash,
            });
        }
        if listing.files.len() > rules::MAX_FILES {
            return Err(no(tr!(
                "too many files for a briefcase",
                "demasiados archivos para un maletín"
            )));
        }
    }
    // Un disco desmontado a mitad dejaría la lista corta.
    rules::check_marker(root, id)?;
    Ok(listing)
}

fn load_manifest(home: &Path, id: &str) -> io::Result<Manifest> {
    match fs::read(rules::manifest_file(home, id)) {
        // Roto es como no tenerlo: sin base no se borra nada.
        Ok(bytes) => Ok(serde_json::from_slice(&bytes).unwrap_or_default()),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(Manifest::new()),
        Err(e) => Err(e),
    }
}

fn save_manifest(home: &Path, id: &str, manifest: &Manifest) -> io::Result<()> {
    create_home(&home.join("briefcases"))?;
    write_atomic(
        &rules::manifest_file(home, id),
        &serde_json::to_vec(manifest)?,
    )
}

/// ¿Es `path` un archivo normal con esa huella?
fn holds(path: &Path, hash: &str) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.is_file())
        && File::open(path)
            .and_then(hash_of)
            .is_ok_and(|found| found == hash)
}

/// Guarda en la papelera lo que hay en `path` antes de sustituirlo o quitarlo. En el mismo disco lo
/// mueve, comprueba allí que es lo que se esperaba (si no, lo devuelve) y dice dónde ha quedado.
/// En otro disco lo copia, `path` sigue en su sitio y devuelve `None`.
fn keep(home: &Path, id: &str, rel: &str, path: &Path, hash: &str) -> io::Result<Option<PathBuf>> {
    let (dir, name) = rel.rsplit_once('/').unwrap_or(("", rel));
    let mut to = home.join("trash").join(id).join(now().to_string());
    to.extend(dir.split('/').filter(|p| !p.is_empty()));
    create_home(&to)?;
    for n in 1..1000 {
        let target = to.join(numbered(name, n));
        if fs::symlink_metadata(&target).is_ok() {
            continue;
        }
        return match fs::rename(path, &target) {
            Ok(()) if holds(&target, hash) => Ok(Some(target)),
            Ok(()) => {
                let _ = move_new(&target, path);
                Err(changed())
            }
            Err(e) if e.kind() == ErrorKind::CrossesDevices => {
                let copied = fs::copy(path, &target).and_then(|_| File::open(&target)?.sync_all());
                if copied.is_err() {
                    let _ = fs::remove_file(&target);
                }
                copied.map(|()| None)
            }
            Err(e) => Err(e),
        };
    }
    Err(no(tr!("the trash is full", "la papelera está llena")))
}

/// Borra de la papelera lo que lleva más de 30 días. Solo lo llama el barrido de cada hora: cada
/// llamada cuenta.
pub(crate) fn sweep_trash(home: &Path) {
    let dirs = |p: PathBuf| fs::read_dir(p).into_iter().flatten().flatten();
    let counts = home.join("trash-sweeps.json");
    let seen: BTreeMap<String, u32> = fs::read(&counts)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();
    let mut left = BTreeMap::new();
    for briefcase in dirs(home.join("trash")) {
        for day in dirs(briefcase.path()) {
            let Some(when) = day.file_name().to_str().and_then(|n| n.parse::<u64>().ok()) else {
                continue;
            };
            let key = format!("{}/{when}", briefcase.file_name().to_string_lossy());
            let sweeps = seen.get(&key).map_or(1, |n| n.saturating_add(1));
            if sweeps >= TRASH_SWEEPS && when.saturating_add(TRASH_LIFE) < now() {
                let _ = fs::remove_dir_all(day.path());
            } else {
                left.insert(key, sweeps);
            }
        }
        let _ = fs::remove_dir(briefcase.path());
    }
    if let Ok(json) = serde_json::to_vec(&left) {
        let _ = write_atomic(&counts, &json);
    }
}

/// Mueve sin pisar nada.
fn move_new(from: &Path, to: &Path) -> io::Result<()> {
    match fs::hard_link(from, to) {
        Ok(()) => fs::remove_file(from),
        Err(e) if e.kind() == ErrorKind::AlreadyExists => Err(changed()),
        // Un disco sin enlaces (FAT).
        Err(_) => match fs::symlink_metadata(to) {
            Err(e) if e.kind() == ErrorKind::NotFound => fs::rename(from, to),
            _ => Err(changed()),
        },
    }
}

#[derive(Clone)]
struct Folder {
    home: PathBuf,
    id: String,
    root: PathBuf,
}

impl Folder {
    fn trash(&self, rel: &str, hash: &str) -> io::Result<()> {
        rules::check_marker(&self.root, &self.id)?;
        let path = self.root.join(rel);
        let (found, meta) = current(&self.root, rel)?.ok_or_else(changed)?;
        if found != hash {
            return Err(changed());
        }
        if keep(&self.home, &self.id, rel, &path, hash)?.is_some() {
            return Ok(());
        }
        if stamp(&fs::symlink_metadata(&path)?) != stamp(&meta) {
            return Err(changed());
        }
        fs::remove_file(path)
    }

    fn rename(&self, rel: &str, to: &str, hash: &str) -> io::Result<()> {
        rules::check_marker(&self.root, &self.id)?;
        if current(&self.root, rel)?.is_none_or(|(found, _)| found != hash) {
            return Err(changed());
        }
        let target = safe_create(&self.root, to)?;
        move_new(&self.root.join(rel), &target)
    }

    /// Coloca el temporal, ya comprobado, si el destino sigue siendo el que se planeó.
    fn place(&self, temp: &Path, rel: &str, expected: Option<&str>) -> io::Result<()> {
        rules::check_marker(&self.root, &self.id)?;
        // Una carpeta vacía donde va un archivo nuevo estorba; con algo dentro no se puede quitar.
        let mut dir = self.root.clone();
        let real = expected.is_none()
            && rel.split('/').all(|part| {
                dir.push(part);
                fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir() && !hidden_or_link(&m))
            });
        if real {
            let _ = fs::remove_dir(&dir);
        }
        let target = safe_create(&self.root, rel)?;
        let found = current(&self.root, rel)?;
        if found.as_ref().map(|(h, _)| h.as_str()) != expected {
            return Err(changed());
        }
        let Some((_, meta)) = found else {
            return move_new(temp, &target);
        };
        fs::set_permissions(temp, meta.permissions())?;
        if let Some(old) = keep(
            &self.home,
            &self.id,
            rel,
            &target,
            expected.unwrap_or_default(),
        )? {
            return move_new(temp, &target).inspect_err(|_| {
                let _ = move_new(&old, &target);
            });
        }
        // shortcut: entre esta mirada y el rename cabe una escritura; la versión de antes ya está
        // en la papelera.
        if stamp(&fs::symlink_metadata(&target)?) != stamp(&meta) {
            return Err(changed());
        }
        fs::rename(temp, target)
    }

    /// Escribe `data` en un temporal, comprueba tamaño y huella y lo coloca en `rel`.
    async fn write(
        &self,
        rel: &str,
        expected: Option<String>,
        hash: &str,
        size: u64,
        data: &mut Body,
    ) -> io::Result<()> {
        rules::check_marker(&self.root, &self.id)?;
        if !rel_ok(rel) {
            return Err(io::Error::from(ErrorKind::PermissionDenied));
        }
        let temp = Temp(
            self.root
                .join(format!("{TEMP}{}", hex(&random_bytes::<16>()?))),
        );
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp.0)?;
        let mut hasher = blake3::Hasher::new();
        let mut written = 0u64;
        while let Some(frame) = timeout(STALL, data.frame())
            .await
            .map_err(io::Error::other)?
        {
            let Ok(chunk) = frame.map_err(io::Error::other)?.into_data() else {
                continue;
            };
            written += chunk.len() as u64;
            if written > size {
                return Err(changed());
            }
            hasher.update(&chunk);
            // shortcut: escribe en el hilo de la tarea; `spawn_blocking` si un disco lento molesta.
            file.write_all(&chunk)?;
        }
        if written != size || hasher.finalize().to_hex().as_str() != hash {
            return Err(changed());
        }
        let (folder, rel) = (self.clone(), rel.to_owned());
        tokio::task::spawn_blocking(move || {
            file.sync_all()?;
            drop(file);
            folder.place(&temp.0, &rel, expected.as_deref())
        })
        .await
        .map_err(io::Error::other)?
    }

    /// Abre `rel` como cuerpo de una petición o una respuesta. Quitar el maletín la corta.
    fn body(&self, user_home: &Path, rel: &str) -> io::Result<(u64, Body)> {
        rules::check_marker(&self.root, &self.id)?;
        let (file, meta) = safe_open(&self.root, rel)?;
        let (folder, user_home) = (self.clone(), user_home.to_owned());
        let still: StillShared = Arc::new(move || {
            Config::load(&folder.home, &user_home)
                .is_ok_and(|c| c.briefcases.contains_key(&folder.id))
                && rules::check_marker(&folder.root, &folder.id).is_ok()
        });
        let body = upload::body_of(Some((file, meta.len())), still);
        Ok((meta.len(), body.map_err(Into::into).boxed_unsync()))
    }
}

/// Se borra solo si no ha llegado a su sitio.
struct Temp(PathBuf);

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

// ---- Los mensajes: 4 bytes de largo, JSON y, si toca, el archivo ----

#[derive(Serialize, Deserialize)]
struct Ask {
    id: String,
    op: Op,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Op {
    Open,
    Get {
        path: String,
    },
    Put {
        path: String,
        expected: Option<String>,
        hash: String,
        size: u64,
    },
    Trash {
        path: String,
        hash: String,
    },
    Rename {
        path: String,
        to: String,
        hash: String,
    },
    Commit {
        manifest: Manifest,
    },
}

#[derive(Serialize, Deserialize, Default)]
#[serde(default)]
struct Reply {
    error: Option<String>,
    listing: Option<Listing>,
    base: Manifest,
    /// Cómo se llama quien pregunta, según la config de quien contesta.
    you: String,
    original: bool,
}

fn message(head: &impl Serialize) -> io::Result<Bytes> {
    let json = serde_json::to_vec(head)?;
    if json.len() > MAX_HEAD {
        return Err(no(tr!(
            "too many files for a briefcase",
            "demasiados archivos para un maletín"
        )));
    }
    let mut out = (json.len() as u32).to_be_bytes().to_vec();
    out.extend(json);
    Ok(out.into())
}

fn followed_by(first: Bytes, rest: Option<Body>) -> Body {
    let rest = rest.unwrap_or_else(|| Empty::new().map_err(|never| match never {}).boxed_unsync());
    let first = stream::iter([Ok(Frame::data(first))]);
    StreamBody::new(first.chain(BodyStream::new(rest))).boxed_unsync()
}

/// La cabecera, y el resto del cuerpo tal como siga.
async fn read_head<T: serde::de::DeserializeOwned>(
    mut body: Incoming,
    wait: Duration,
) -> io::Result<(T, Body)> {
    let mut buf = BytesMut::new();
    loop {
        if let Some(len) = buf.first_chunk::<4>() {
            let len = u32::from_be_bytes(*len) as usize;
            if len > MAX_HEAD {
                return Err(ErrorKind::InvalidData.into());
            }
            if buf.len() >= 4 + len {
                let head = serde_json::from_slice(&buf[4..4 + len])?;
                let left = buf.split_off(4 + len).freeze();
                let rest = body.map_err(Into::into).boxed_unsync();
                return Ok((head, followed_by(left, Some(rest))));
            }
        }
        let frame = timeout(wait, body.frame())
            .await
            .map_err(io::Error::other)?
            .ok_or_else(|| io::Error::from(ErrorKind::UnexpectedEof))?
            .map_err(io::Error::other)?;
        if let Ok(data) = frame.into_data() {
            buf.extend_from_slice(&data);
        }
    }
}

// ---- El otro equipo ----

pub(crate) async fn serve(
    link: Link,
    home: PathBuf,
    user_home: PathBuf,
    req_id: String,
    from: String,
) -> io::Result<()> {
    if !transfer_id_ok(&req_id) {
        return Ok(());
    }
    let uri = format!("{}/{req_id}", protocol::AGENT_BRIEFCASE_PATH);
    let request = |method: Method, body: Body| {
        Request::builder()
            .method(method)
            .uri(&uri)
            .header(header::HOST, &link.host)
            .header(header::AUTHORIZATION, format!("Bearer {}", link.token))
            .body(body)
            .map_err(io::Error::other)
    };
    let empty = followed_by(Bytes::new(), None);
    let asked = pool::send(&link.host, link.pin, request(Method::GET, empty)?).await?;
    if asked.status() != StatusCode::OK {
        return Ok(());
    }
    let (ask, mut rest) = read_head::<Ask>(asked.into_body(), STALL).await?;
    let (mut reply, mut file) = (Reply::default(), None);
    match answer(&home, &user_home, &from, ask, &mut rest, &mut reply).await {
        Ok(body) => file = body,
        Err(e) => {
            reply = Reply {
                error: Some(e.to_string()),
                ..Reply::default()
            }
        }
    }
    // Lo que no se haya leído, se lee: contestar con la petición a medias cortaría la respuesta.
    while let Ok(Some(Ok(_))) = timeout(STALL, rest.frame()).await {}
    let body = followed_by(message(&reply)?, file);
    pool::send(&link.host, link.pin, request(Method::POST, body)?).await?;
    Ok(())
}

async fn answer(
    home: &Path,
    user_home: &Path,
    from: &str,
    ask: Ask,
    rest: &mut Body,
    reply: &mut Reply,
) -> io::Result<Option<Body>> {
    // Se relee siempre: quitar el maletín corta en el acto. Solo el equipo con el que se hizo.
    let found = Config::load(home, user_home)?
        .briefcases
        .remove(&ask.id)
        .filter(|b| b.peer == from)
        .ok_or_else(|| {
            no(tr!(
                "that device has no such briefcase with this one",
                "ese equipo no tiene ese maletín con este"
            ))
        })?;
    // Lo que escribe no se cruza con otra actualización, sea de aquí o del otro equipo.
    let _lock = match ask.op {
        Op::Open | Op::Get { .. } => None,
        _ => Some(lock(home, &ask.id)?),
    };
    let folder = Folder {
        home: home.to_owned(),
        id: ask.id,
        root: found.dir,
    };
    let blocking = folder.clone();
    match ask.op {
        Op::Open => {
            let listing = tokio::task::spawn_blocking(move || list(&blocking.root, &blocking.id))
                .await
                .map_err(io::Error::other)??;
            reply.listing = Some(listing);
            reply.base = load_manifest(home, &folder.id)?;
            reply.you = found.peer;
            reply.original = found.original;
        }
        Op::Get { path } => return Ok(Some(folder.body(user_home, &path)?.1)),
        Op::Put {
            path,
            expected,
            hash,
            size,
        } => {
            folder.write(&path, expected, &hash, size, rest).await?;
        }
        Op::Trash { path, hash } => {
            tokio::task::spawn_blocking(move || blocking.trash(&path, &hash))
                .await
                .map_err(io::Error::other)??;
        }
        Op::Rename { path, to, hash } => {
            tokio::task::spawn_blocking(move || blocking.rename(&path, &to, &hash))
                .await
                .map_err(io::Error::other)??;
        }
        Op::Commit { manifest } => {
            save_manifest(home, &folder.id, &manifest)?;
        }
    }
    Ok(None)
}

// ---- Quien actualiza ----

/// Una actualización mirada y sin aplicar.
pub struct Update {
    pub plan: Plan,
    pub peer: String,
    pub dir: PathBuf,
    folder: Folder,
    user_home: PathBuf,
    target: Target,
    cookie: String,
    token: String,
    /// El manifiesto de aquí cuando se miró: si cambia, el plan ya no vale.
    seen: Manifest,
}

#[derive(Serialize, Default)]
pub struct Done {
    pub applied: usize,
    /// «ruta: por qué no».
    pub failed: Vec<String>,
}

/// Dos actualizaciones del mismo maletín a la vez, no.
fn lock(home: &Path, id: &str) -> io::Result<File> {
    create_home(&home.join("briefcases"))?;
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(home.join("briefcases").join(format!("{id}.lock")))?;
    file.try_lock().map_err(|_| {
        no(tr!(
            "that briefcase is already being updated",
            "ese maletín ya se está actualizando"
        ))
    })?;
    Ok(file)
}

/// `2027-01-01`, en UTC.
fn date(seconds: u64) -> String {
    // El algoritmo de Howard Hinnant, con el año empezando en marzo.
    let z = seconds / 86_400 + 719_468;
    let (era, doe) = (z / 146_097, z % 146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let (day, month) = (
        doy - (153 * mp + 2) / 5 + 1,
        if mp < 10 { mp + 3 } else { mp - 9 },
    );
    let year = yoe + era * 400 + u64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}")
}

/// Espera a `work` mientras no pasen `limit` desde el último dato apuntado en `last`.
async fn unless_quiet<T>(
    work: impl Future<Output = T>,
    last: &Mutex<Instant>,
    limit: Duration,
) -> io::Result<T> {
    let mut work = std::pin::pin!(work);
    loop {
        let seen = *last.lock().unwrap_or_else(PoisonError::into_inner);
        if seen.elapsed() >= limit {
            return Err(ErrorKind::TimedOut.into());
        }
        if let Ok(done) = timeout_at(seen + limit, &mut work).await {
            return Ok(done);
        }
    }
}

/// Mira los dos lados y dice qué pasaría. No cambia ningún archivo.
pub async fn prepare(
    home: &Path,
    user_home: &Path,
    id: &str,
    target: &Target,
    cookie: &str,
) -> io::Result<Update> {
    let mut cfg = Config::load(home, user_home)?;
    let Briefcase {
        dir,
        peer,
        original,
    } = cfg.briefcases.remove(id).ok_or_else(|| {
        no(tr!(
            "there is no such briefcase",
            "no hay ningún maletín así"
        ))
    })?;
    let key = Key::load(home)?;
    if key.pin()? != target.pin {
        return Err(no(tr!(
            "this device is paired with another hub",
            "este equipo está emparejado con otro hub"
        )));
    }
    let _lock = lock(home, id)?;
    let folder = Folder {
        home: home.to_owned(),
        id: id.to_owned(),
        root: dir.clone(),
    };
    let mut update = Update {
        plan: Plan::default(),
        peer,
        dir,
        folder: folder.clone(),
        user_home: user_home.to_owned(),
        target: target.clone(),
        cookie: cookie.to_owned(),
        token: key.token,
        seen: load_manifest(home, id)?,
    };
    let here = tokio::task::spawn_blocking(move || list(&folder.root, &folder.id))
        .await
        .map_err(io::Error::other)??;
    let (reply, _) = update.call(Op::Open, None).await?;
    let there = reply.listing.ok_or(ErrorKind::InvalidData)?;
    if reply.original == original {
        return Err(no(tr!(
            "one side has to be the original and the other the copy: remove it on one of them and accept it again",
            "un lado tiene que ser el original y el otro la copia: quítalo en uno y vuelve a aceptarlo"
        )));
    }
    let copy_device = if original { &update.peer } else { &reply.you };
    let label = format!(
        "{}, {copy_device}, {}",
        tr!("conflict", "conflicto"),
        date(now())
    );
    let base = rules::agreed(update.seen.clone(), &reply.base);
    update.plan = rules::plan(&base, &here, &there, original, &label)?;
    Ok(update)
}

impl Update {
    async fn call(&self, op: Op, file: Option<Body>) -> io::Result<(Reply, Body)> {
        let ask = Ask {
            id: self.folder.id.clone(),
            op,
        };
        let uri = format!("{}/{}", protocol::BRIEFCASE_PATH, web::encode(&self.peer));
        let (name, value) = Who::Agent(&self.token).header();
        let last = Arc::new(Mutex::new(Instant::now()));
        let mark = last.clone();
        let file = file.map(|body| {
            body.map_frame(move |frame| {
                *mark.lock().unwrap_or_else(PoisonError::into_inner) = Instant::now();
                frame
            })
            .boxed_unsync()
        });
        let request = Request::post(uri)
            .header(header::HOST, &self.target.addr)
            .header(header::COOKIE, &self.cookie)
            .header(name, value)
            .header(protocol::SEND_HEADER, "1")
            .body(followed_by(message(&ask)?, file))
            .map_err(io::Error::other)?;
        let sent = pool::send(&self.target.addr, self.target.pin, request);
        let response = unless_quiet(sent, &last, THINKING).await??;
        match response.status() {
            StatusCode::OK => {}
            StatusCode::UNAUTHORIZED => {
                return Err(no(tr!("sign in again", "vuelve a entrar")));
            }
            StatusCode::NOT_FOUND => {
                return Err(no(tr!(
                    "no such device (or the hub is too old for briefcases: update it)",
                    "no existe ese equipo (o el hub es antiguo para los maletines: actualízalo)"
                )));
            }
            StatusCode::NOT_IMPLEMENTED => {
                return Err(no(tr!(
                    "update Rede on that device",
                    "actualiza Rede en ese equipo"
                )));
            }
            StatusCode::SERVICE_UNAVAILABLE | StatusCode::TOO_MANY_REQUESTS => {
                return Err(web::not_sent(response.status()));
            }
            status => {
                return Err(no(tr!(
                    "the hub answered {status}",
                    "el hub contestó {status}"
                )));
            }
        }
        let (reply, rest) = read_head::<Reply>(response.into_body(), THINKING).await?;
        match reply.error {
            Some(error) => Err(no(error)),
            None => Ok((reply, rest)),
        }
    }

    async fn act(&self, action: &Action) -> io::Result<()> {
        let folder = self.folder.clone();
        match action.clone() {
            Action::Trash {
                on: Side::Here,
                path,
                hash,
            } => tokio::task::spawn_blocking(move || folder.trash(&path, &hash))
                .await
                .map_err(io::Error::other)?,
            Action::Rename {
                on: Side::Here,
                path,
                to,
                hash,
            } => tokio::task::spawn_blocking(move || folder.rename(&path, &to, &hash))
                .await
                .map_err(io::Error::other)?,
            Action::Trash { path, hash, .. } => {
                self.call(Op::Trash { path, hash }, None).await.map(drop)
            }
            Action::Rename { path, to, hash, .. } => self
                .call(Op::Rename { path, to, hash }, None)
                .await
                .map(drop),
            Action::Copy {
                on: Side::Here,
                from,
                to,
                expected,
                hash,
                size,
            } => {
                let (_, mut data) = self.call(Op::Get { path: from }, None).await?;
                folder.write(&to, expected, &hash, size, &mut data).await
            }
            Action::Copy {
                from,
                to,
                expected,
                hash,
                size,
                ..
            } => {
                let (_, data) = folder.body(&self.user_home, &from)?;
                let put = Op::Put {
                    path: to,
                    expected,
                    hash,
                    size,
                };
                self.call(put, Some(data)).await.map(drop)
            }
        }
    }

    /// Hace lo que dice el plan. `mass`: se ha confirmado aparte que desaparezcan muchos.
    pub async fn apply(mut self, mass: bool) -> io::Result<Done> {
        if self.plan.mass && !mass {
            return Err(no(tr!(
                "many files have disappeared on one side: confirm it separately",
                "han desaparecido muchos archivos en un lado: confírmalo aparte"
            )));
        }
        let home = self.folder.home.clone();
        let _lock = lock(&home, &self.folder.id)?;
        let still = Config::load(&home, &self.user_home)?
            .briefcases
            .get(&self.folder.id)
            .is_some_and(|b| b.dir == self.dir && b.peer == self.peer);
        if !still || load_manifest(&home, &self.folder.id)? != self.seen {
            return Err(changed());
        }
        // Por si se corta a medias: sin base para lo que se va a tocar, nada pasa por borrado.
        if !self.plan.actions.is_empty() {
            let manifest = self.plan.untouched();
            let commit = Op::Commit {
                manifest: manifest.clone(),
            };
            self.call(commit, None).await?;
            save_manifest(&home, &self.folder.id, &manifest)?;
        }
        let mut done = Done::default();
        for action in std::mem::take(&mut self.plan.actions) {
            match self.act(&action).await {
                Ok(()) => {
                    self.plan.done(&action);
                    done.applied += 1;
                }
                Err(e) => {
                    let (Action::Trash { path, .. }
                    | Action::Rename { path, .. }
                    | Action::Copy { to: path, .. }) = &action;
                    done.failed.push(format!("{path}: {e}"));
                }
            }
        }
        // Primero allí: si no llega, aquí queda el de antes y la base es lo común a los dos.
        let manifest = self.plan.base.clone();
        self.call(Op::Commit { manifest }, None).await?;
        save_manifest(&home, &self.folder.id, &self.plan.base)?;
        Ok(done)
    }
}

/// El plan en frases, lo que va a pasar primero: para la terminal y para la app.
pub fn describe(plan: &Plan, peer: &str) -> Vec<String> {
    let place = |side: Side| match side {
        Side::Here => tr!("here", "aquí"),
        Side::There => tr!("on {peer}", "en {peer}"),
    };
    let mut lines: Vec<String> = plan
        .actions
        .iter()
        .map(|action| match action {
            Action::Trash { on, path, .. } => tr!(
                "to the trash {}: {path}",
                "a la papelera {}: {path}",
                place(*on)
            ),
            Action::Rename { on, path, to, .. } => tr!(
                "conflict, keeping both {}: {path} becomes {to}",
                "conflicto, se guardan los dos {}: {path} pasa a {to}",
                place(*on)
            ),
            Action::Copy {
                on, to, expected, ..
            } => {
                let place = place(*on);
                if expected.is_some() {
                    tr!("replace {place}: {to}", "sustituir {place}: {to}")
                } else {
                    tr!("new {place}: {to}", "nuevo {place}: {to}")
                }
            }
        })
        .collect();
    lines.extend(plan.skipped.iter().map(|path| {
        tr!(
            "NOT touched (clashing names, link or unreadable): {path}",
            "NO se toca (nombres que chocan, enlace o ilegible): {path}"
        )
    }));
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use http_body_util::Full;

    fn folder() -> (tempfile::TempDir, Folder) {
        let t = tempfile::tempdir().unwrap();
        let base = t.path().canonicalize().unwrap();
        let (home, root) = (base.join(".rede"), base.join("maleta"));
        fs::create_dir_all(&root).unwrap();
        let id = "ab".repeat(16);
        fs::write(root.join(rules::MARKER), &id).unwrap();
        (t, Folder { home, id, root })
    }

    fn hash(data: &str) -> String {
        blake3::hash(data.as_bytes()).to_hex().to_string()
    }

    fn body(data: &'static str) -> Body {
        Full::new(Bytes::from(data))
            .map_err(|never| match never {})
            .boxed_unsync()
    }

    fn trashed(f: &Folder) -> Vec<String> {
        walkdir::WalkDir::new(f.home.join("trash"))
            .into_iter()
            .flatten()
            .filter(|e| e.file_type().is_file())
            .map(|e| fs::read_to_string(e.path()).unwrap())
            .collect()
    }

    fn names(f: &Folder) -> usize {
        fs::read_dir(&f.root).unwrap().count()
    }

    #[tokio::test]
    async fn un_corte_o_un_cambio_no_tocan_el_destino() {
        let (_t, f) = folder();
        fs::write(f.root.join("f"), "vieja").unwrap();
        let old = Some(hash("vieja"));
        // A medias, huella que no es y destino que ya no es el planeado.
        for (expected, h, size, data) in [
            (old.clone(), hash("nueva"), 5, "nue"),
            (old.clone(), hash("otra!"), 5, "nueva"),
            (Some(hash("x")), hash("nueva"), 5, "nueva"),
            (None, hash("nueva"), 5, "nueva"),
        ] {
            let written = f.write("f", expected, &h, size, &mut body(data)).await;
            assert!(written.is_err());
            assert_eq!(fs::read_to_string(f.root.join("f")).unwrap(), "vieja");
            assert_eq!(names(&f), 2, "quedó un temporal");
        }
        f.write("f", old, &hash("nueva"), 5, &mut body("nueva"))
            .await
            .unwrap();
        assert_eq!(fs::read_to_string(f.root.join("f")).unwrap(), "nueva");
        assert_eq!(trashed(&f), ["vieja"]);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn enlaces_rutas_malas_y_marca() {
        use std::os::unix::fs::symlink;
        let (_t, f) = folder();
        let outside = f.root.parent().unwrap().join("fuera");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("v"), "intacto").unwrap();
        symlink(outside.join("v"), f.root.join("link")).unwrap();
        symlink(&outside, f.root.join("dir")).unwrap();
        for rel in ["link", "dir/v", "dir/nuevo", "../fuera/v", ".oculto"] {
            for expected in [None, Some(hash("intacto"))] {
                let (mut data, wanted) = (body("malo"), hash("malo"));
                let written = f.write(rel, expected, &wanted, 4, &mut data);
                assert!(written.await.is_err(), "{rel}");
            }
            assert!(f.trash(rel, &hash("intacto")).is_err(), "{rel}");
            assert!(f.rename(rel, "z", &hash("intacto")).is_err(), "{rel}");
        }
        assert_eq!(fs::read_to_string(outside.join("v")).unwrap(), "intacto");
        assert_eq!(fs::read_dir(&outside).unwrap().count(), 1);
        let listing = list(&f.root, &f.id).unwrap();
        assert!(listing.files.is_empty() && listing.blocked.len() == 2);
        fs::remove_file(f.root.join(rules::MARKER)).unwrap();
        assert!(list(&f.root, &f.id).is_err());
        let written = f.write("n", None, &hash("x"), 1, &mut body("x")).await;
        assert!(written.is_err() && !f.root.join("n").exists());
    }

    #[test]
    fn apartar_no_pisa_y_la_papelera_caduca() {
        let (_t, f) = folder();
        fs::write(f.root.join("a"), "a").unwrap();
        fs::write(f.root.join("b"), "b").unwrap();
        assert!(f.rename("a", "b", &hash("a")).is_err());
        f.rename("a", "c", &hash("a")).unwrap();
        f.trash("b", &hash("b")).unwrap();
        assert_eq!(trashed(&f), ["b"]);
        sweep_trash(&f.home);
        assert_eq!(trashed(&f), ["b"]);
        let old = f.home.join("trash").join(&f.id).join("100");
        fs::create_dir_all(&old).unwrap();
        fs::write(old.join("viejo"), "v").unwrap();
        // Con fecha vieja (o un reloj que salta) no basta: hacen falta los barridos.
        for _ in 1..TRASH_SWEEPS {
            sweep_trash(&f.home);
        }
        assert!(old.exists());
        sweep_trash(&f.home);
        assert!(!old.exists());
        // Y con los barridos no basta sin la fecha.
        sweep_trash(&f.home);
        assert_eq!(trashed(&f), ["b"]);
        assert_eq!(date(0), "1970-01-01");
        assert_eq!(date(1_798_761_600), "2027-01-01");
    }

    #[tokio::test]
    async fn carpeta_vacia_icloud_y_lo_movido_que_no_era() {
        let (_t, f) = folder();
        fs::create_dir(f.root.join("d")).unwrap();
        let mut data = body("x");
        f.write("d", None, &hash("x"), 1, &mut data).await.unwrap();
        assert_eq!(fs::read_to_string(f.root.join("d")).unwrap(), "x");
        fs::create_dir(f.root.join("e")).unwrap();
        fs::write(f.root.join("e/dentro"), "y").unwrap();
        let written = f.write("e", None, &hash("x"), 1, &mut body("x")).await;
        assert!(written.is_err() && f.root.join("e/dentro").exists());
        // Movido a la papelera y resulta no ser lo esperado: vuelve.
        assert!(keep(&f.home, &f.id, "d", &f.root.join("d"), &hash("otro")).is_err());
        assert_eq!(fs::read_to_string(f.root.join("d")).unwrap(), "x");
        assert!(trashed(&f).is_empty());
        fs::write(f.root.join(".foto.jpg.icloud"), "").unwrap();
        fs::write(f.root.join("e/.nota.icloud"), "").unwrap();
        let mut blocked = list(&f.root, &f.id).unwrap().blocked;
        blocked.sort();
        assert_eq!(blocked, ["e/nota", "foto.jpg"]);
    }

    #[tokio::test]
    async fn el_plazo_cuenta_desde_el_ultimo_dato() {
        let limit = Duration::from_millis(200);
        let last = Mutex::new(Instant::now());
        let busy = async {
            for _ in 0..6 {
                tokio::time::sleep(limit / 4).await;
                *last.lock().unwrap() = Instant::now();
            }
        };
        assert!(unless_quiet(busy, &last, limit).await.is_ok());
        let quiet = tokio::time::sleep(limit * 3);
        assert!(unless_quiet(quiet, &last, limit).await.is_err());
    }
}
