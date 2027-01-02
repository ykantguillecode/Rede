//! Huellas BLAKE3 de lo compartido: solo cuando alguien las pide, de una en una y sin cargar el
//! archivo en memoria. Aquí está también lo que usan el envío y la recepción para calcularlas.

use crate::upload::{self, StillShared};
use rede_core::protocol::{Answer, Fetch};
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{self, ErrorKind};
use std::path::PathBuf;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;

/// Lo que se lee de una vez.
const CHUNK: usize = 256 * 1024;
const MAX_CACHED: usize = 10_000;
/// Cálculos esperando turno, cada uno con su archivo abierto.
const MAX_PENDING: usize = 16;
/// Lo que se espera antes de contestar «calculando»: los archivos pequeños salen a la primera.
const WAIT: Duration = Duration::from_secs(3);

/// (carpeta, ruta) -> (etiqueta de esa versión, huella; vacía: no se pudo leer).
type Key = (PathBuf, String);
static CACHE: Mutex<Option<HashMap<Key, (String, String)>>> = Mutex::new(None);
static PENDING: Mutex<Option<HashSet<Key>>> = Mutex::new(None);
static ONE: Semaphore = Semaphore::const_new(1);

pub(crate) fn read_at(file: &File, buf: &mut [u8], offset: u64) -> io::Result<usize> {
    #[cfg(unix)]
    return std::os::unix::fs::FileExt::read_at(file, buf, offset);
    #[cfg(windows)]
    return std::os::windows::fs::FileExt::seek_read(file, buf, offset);
}

pub(crate) fn write_at(file: &File, buf: &[u8], offset: u64) -> io::Result<()> {
    #[cfg(unix)]
    return std::os::unix::fs::FileExt::write_all_at(file, buf, offset);
    #[cfg(windows)]
    {
        let mut done = 0;
        while done < buf.len() {
            let at = offset + done as u64;
            done += std::os::windows::fs::FileExt::seek_write(file, &buf[done..], at)?;
        }
        Ok(())
    }
}

/// Añade a la huella los primeros `len` bytes del archivo, mientras `go_on` diga que sí.
pub(crate) fn feed(
    hasher: &mut blake3::Hasher,
    file: &File,
    len: u64,
    mut go_on: impl FnMut() -> bool,
) -> io::Result<()> {
    let mut buf = vec![0u8; CHUNK];
    let mut at = 0;
    while at < len {
        if !go_on() {
            return Err(io::Error::from(ErrorKind::PermissionDenied));
        }
        let want = (len - at).min(CHUNK as u64) as usize;
        match read_at(file, &mut buf[..want], at)? {
            0 => return Err(io::Error::from(ErrorKind::UnexpectedEof)),
            n => {
                hasher.update(&buf[..n]);
                at += n as u64;
            }
        }
    }
    Ok(())
}

fn reply(status: u16, etag: String, blake3: String) -> Answer {
    Answer::Hash {
        status,
        etag,
        blake3,
    }
}

fn cached(key: &Key, tag: &str) -> Option<Answer> {
    let cache = CACHE.lock().unwrap_or_else(PoisonError::into_inner);
    let (of, hash) = cache.as_ref()?.get(key)?;
    (of == tag).then(|| match hash.as_str() {
        "" => reply(404, String::new(), String::new()),
        hash => reply(200, tag.to_owned(), hash.to_owned()),
    })
}

/// Libera el turno pase lo que pase.
struct Pending(Key);

impl Drop for Pending {
    fn drop(&mut self) {
        if let Some(set) = PENDING
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_mut()
        {
            set.remove(&self.0);
        }
    }
}

fn compute(key: Key, tag: String, file: File, len: u64, still_shared: StillShared) {
    if !still_shared() {
        return;
    }
    let mut hasher = blake3::Hasher::new();
    let mut checked = Instant::now();
    let read = feed(&mut hasher, &file, len, || {
        if checked.elapsed() < Duration::from_secs(1) {
            return true;
        }
        checked = Instant::now();
        still_shared()
    });
    let same = file.metadata().is_ok_and(|m| upload::etag(&m) == tag);
    let hash = match read {
        Ok(()) if same => hasher.finalize().to_hex().to_string(),
        // Cambió o se dejó de compartir: no se apunta nada.
        Err(e) if e.kind() == ErrorKind::PermissionDenied => return,
        _ if !same => return,
        _ => String::new(),
    };
    let mut cache = CACHE.lock().unwrap_or_else(PoisonError::into_inner);
    let cache = cache.get_or_insert_default();
    // shortcut: al llenarse se vacía entera; si molesta, echar solo los menos usados.
    if cache.len() >= MAX_CACHED {
        cache.clear();
    }
    cache.insert(key, (tag, hash));
}

/// Contesta a un `HubMsg::Hash`. Se comprueba como una descarga (config de ahora), aunque la
/// huella ya se sepa.
pub(crate) async fn answer(home: PathBuf, user_home: PathBuf, mut fetch: Fetch) -> Answer {
    (fetch.range, fetch.if_range) = (None, None);
    let none = |status| reply(status, String::new(), String::new());
    let (h, u, f) = (home.clone(), user_home.clone(), fetch.clone());
    let Ok((opened, root)) = tokio::task::spawn_blocking(move || upload::prepare(&h, &u, &f)).await
    else {
        return none(503);
    };
    let (Some((file, len)), Some(tag), Some(root)) = (opened.file, opened.etag, root) else {
        return none(opened.status);
    };
    let key = (root.clone(), fetch.path);
    let still_shared = upload::watcher(home, user_home, fetch.share, Some(root));
    // Antes de dar una huella se vuelve a mirar: ha podido dejar de compartirse mientras tanto.
    let checked = |answer: Answer| match answer {
        Answer::Hash { status: 200, .. } if !still_shared() => none(404),
        answer => answer,
    };
    if let Some(known) = cached(&key, &tag) {
        return checked(known);
    }
    {
        let mut pending = PENDING.lock().unwrap_or_else(PoisonError::into_inner);
        let pending = pending.get_or_insert_default();
        if pending.len() >= MAX_PENDING || !pending.insert(key.clone()) {
            return reply(202, tag, String::new());
        }
    }
    let turn = Pending(key.clone());
    let (k, t, shared) = (key.clone(), tag.clone(), still_shared.clone());
    let work = tokio::spawn(async move {
        let _turn = turn;
        let _one = ONE.acquire().await;
        let _ = tokio::task::spawn_blocking(move || compute(k, t, file, len, shared)).await;
    });
    // Si no acaba a tiempo, la tarea sigue sola.
    let _ = tokio::time::timeout(WAIT, work).await;
    checked(cached(&key, &tag).unwrap_or_else(|| reply(202, tag, String::new())))
}
