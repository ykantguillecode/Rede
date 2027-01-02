//! El índice de este equipo: lo mantiene al día un hilo de poca prioridad y contesta las
//! búsquedas del hub. Todo resultado se vuelve a mirar contra la config de ahora.

use crate::Snapshot as Shared;
use rede_core::config::{Config, INDEX_DIR};
use rede_core::incoming::free_space;
use rede_core::path::safe_open;
use rede_core::protocol::{Answer, SearchHit, Shares};
use rede_core::tr;
use rede_index::{Index, Snapshot, extract};
use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError, TryRecvError};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};
use tokio::sync::{Semaphore, watch};

/// Cada cuánto se mira si hay algo que indexar.
const TICK: Duration = Duration::from_secs(2);
/// Lo que puede tardar una búsqueda.
const DEADLINE: Duration = Duration::from_secs(2);
/// Con menos sitio libre que esto no se indexa más.
const MIN_FREE: u64 = 512 << 20;
/// Lo que espera una búsqueda a que acabe la anterior.
const WAIT: Duration = Duration::from_secs(1);
/// De una en una: cada búsqueda ocupa memoria según lo grande que sea el índice.
static ONE: Semaphore = Semaphore::const_new(1);

/// Lo último indexado, para quien busca.
pub(crate) type Slot = Arc<Mutex<Snapshot>>;

fn publish(slot: &Slot, snapshot: Snapshot) {
    *slot.lock().unwrap_or_else(PoisonError::into_inner) = snapshot;
}

/// Pone en marcha el hilo. Para cuando se suelta lo que devuelve.
pub(crate) fn start(
    home: PathBuf,
    user_home: PathBuf,
    files: watch::Receiver<Shared>,
    slot: Slot,
) -> mpsc::Sender<()> {
    let (stop, stopped) = mpsc::channel();
    std::thread::spawn(move || {
        // En Linux la prioridad es de cada hilo (y la heredan los procesos hijos); en otros
        // sistemas `nice` bajaría la de todo el agente.
        #[cfg(target_os = "linux")]
        // SAFETY: `nice` no toca memoria.
        unsafe {
            libc::nice(10);
        }
        run(&home, &user_home, &files, &slot, &stopped);
    });
    stop
}

fn run(
    home: &Path,
    user_home: &Path,
    files: &watch::Receiver<Shared>,
    slot: &Slot,
    stopped: &mpsc::Receiver<()>,
) {
    let mut index = None;
    // Con qué índice de archivos y carpetas se hizo la última vuelta entera.
    let mut done = None;
    loop {
        let cfg = Config::load(home, user_home);
        match cfg {
            Ok(cfg) if cfg.index => {
                let (hash, shares) = {
                    let now = files.borrow();
                    (now.hash.clone(), now.shares.clone())
                };
                let state = (hash, cfg.shares.clone());
                // El directorio puede haberse borrado por fuera (`index off` y `on` seguidos).
                if !home.join(INDEX_DIR).exists() {
                    (index, done) = (None, None);
                }
                if done.as_ref() != Some(&state) {
                    match round(&mut index, home, user_home, &cfg, &shares, slot, stopped) {
                        Ok(finished) => done = finished.then_some(state),
                        Err(e) => {
                            eprintln!("{}", tr!("cannot index: {e}", "no puedo indexar: {e}"));
                            // Se reintenta cuando algo cambie, no cada 2 s.
                            (index, done) = (None, Some(state));
                        }
                    }
                }
            }
            Ok(_) => {
                (index, done) = (None, None);
                publish(slot, Snapshot::default());
                if home.join(INDEX_DIR).exists() {
                    let _ = std::fs::remove_dir_all(home.join(INDEX_DIR));
                }
            }
            // Sin config no se sabe qué está compartido: no se toca nada.
            Err(_) => {}
        }
        if stopped.recv_timeout(TICK) != Err(RecvTimeoutError::Timeout) {
            return;
        }
    }
}

/// Pone el índice al día con `files`. `false`: se ha dejado a medias y hay que volver.
fn round(
    index: &mut Option<Index>,
    home: &Path,
    user_home: &Path,
    cfg: &Config,
    files: &Shares,
    slot: &Slot,
    stopped: &mpsc::Receiver<()>,
) -> io::Result<bool> {
    let index = match index {
        Some(index) => index,
        None => index.insert(Index::open(&home.join(INDEX_DIR))?),
    };
    publish(slot, index.snapshot());
    let extractor = std::env::current_exe()?;
    // Lo que quedó en memoria de una vuelta a medias: `known` solo ve lo volcado, y sin esto lo de
    // una carpeta que se ha dejado de compartir acabaría en el disco sin purgarse.
    index.flush()?;
    let mut known = index.known()?;
    let roots: Vec<&str> = cfg.shares.values().filter_map(|r| r.to_str()).collect();
    for (share, list) in files {
        let Some(root) = cfg.shares.get(share) else {
            continue;
        };
        let Some(name) = root.to_str() else { continue };
        for f in list {
            let Some(kind) = extract::kind_of(&f.path, f.size) else {
                continue;
            };
            let before = known.remove(&(name.to_owned(), f.path.clone()));
            if before.is_some_and(|e| (e.size, e.mtime) == (f.size, f.mtime)) {
                continue;
            }
            if stopped.try_recv() != Err(TryRecvError::Empty) {
                return Ok(false);
            }
            // Puede haber dejado de compartirse, o haberse apagado el índice, mientras tanto.
            let now = Config::load(home, user_home)?;
            if !now.index || now.shares != cfg.shares {
                return Ok(false);
            }
            if free_space(home)? < MIN_FREE {
                return Err(io::Error::from(io::ErrorKind::StorageFull));
            }
            let Ok((file, _)) = safe_open(root, &f.path) else {
                continue;
            };
            // No se ha podido ni intentar: sin apuntar, y se sigue con los demás.
            let words = match extract::words_of(kind, file, &extractor) {
                Ok(words) => words,
                Err(e) => {
                    eprintln!("{}", tr!("cannot index: {e}", "no puedo indexar: {e}"));
                    continue;
                }
            };
            if index.add(name, &f.path, f.size, f.mtime, &words)? {
                publish(slot, index.snapshot());
            }
        }
    }
    // Lo de una carpeta que ya no se comparte no se queda ni en el disco.
    let purge = known
        .keys()
        .any(|(root, _)| !roots.contains(&root.as_str()));
    for (root, path) in known.keys() {
        index.remove(root, path);
    }
    index.tidy(purge)?;
    publish(slot, index.snapshot());
    Ok(true)
}

fn refused(status: u16) -> Answer {
    Answer::Search {
        status,
        docs: 0,
        df: Vec::new(),
        hits: Vec::new(),
    }
}

fn find(home: &Path, user_home: &Path, slot: &Slot, query: &str) -> Answer {
    let Ok(cfg) = Config::load(home, user_home) else {
        return refused(503);
    };
    let terms = rede_core::text::terms(query);
    if !cfg.index || terms.is_empty() {
        return refused(404);
    }
    let snapshot = slot.lock().unwrap_or_else(PoisonError::into_inner).clone();
    let deadline = Instant::now() + DEADLINE;
    let allowed = |root: &str| cfg.shares.values().any(|r| r.to_str() == Some(root));
    let Ok(found) = rede_index::search(&snapshot, &terms, allowed, deadline) else {
        return refused(503);
    };
    // Mientras se buscaba puede haberse dejado de compartir algo: vale la config de ahora.
    let Ok(cfg) = Config::load(home, user_home) else {
        return refused(503);
    };
    if !cfg.index {
        return refused(404);
    }
    let shares: BTreeMap<&str, (&str, &Path)> = cfg
        .shares
        .iter()
        .filter_map(|(name, root)| Some((root.to_str()?, (name.as_str(), root.as_path()))))
        .collect();
    let hits = found
        .hits
        .into_iter()
        .filter_map(|hit| {
            let (share, root) = shares.get(hit.root.as_str())?;
            // Borrado, cambiado por un enlace o escondido desde que se indexó: no sale.
            safe_open(root, &hit.rel).ok()?;
            Some(SearchHit {
                share: (*share).to_owned(),
                path: hit.rel,
                size: hit.size,
                mtime: hit.mtime,
                len: hit.len,
                tf: hit.tf,
            })
        })
        .collect();
    Answer::Search {
        status: 200,
        docs: found.docs,
        df: found.df,
        hits,
    }
}

/// Contesta a un `HubMsg::Search`.
pub(crate) async fn answer(home: PathBuf, user_home: PathBuf, slot: Slot, query: String) -> Answer {
    let Ok(_one) = tokio::time::timeout(WAIT, ONE.acquire()).await else {
        return refused(503);
    };
    tokio::task::spawn_blocking(move || find(&home, &user_home, &slot, &query))
        .await
        .unwrap_or_else(|_| refused(503))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lo_que_estaba_en_memoria_al_dejar_de_compartir_no_queda_en_disco() {
        let t = tempfile::tempdir().unwrap();
        let mut words = extract::Words::default();
        words.feed(b"secretisimo");
        words.finish();
        let mut index = Some(Index::open(&t.path().join(INDEX_DIR)).unwrap());
        // Una vuelta a medias: apuntado y sin volcar.
        let added = index.as_mut().unwrap().add("/fuera", "a.txt", 1, 1, &words);
        assert!(!added.unwrap());
        let (_stop, stopped) = mpsc::channel();
        let (cfg, files, slot) = (Config::default(), Shares::default(), Slot::default());
        round(
            &mut index,
            t.path(),
            t.path(),
            &cfg,
            &files,
            &slot,
            &stopped,
        )
        .unwrap();
        for entry in std::fs::read_dir(t.path().join(INDEX_DIR)).unwrap() {
            let bytes = std::fs::read(entry.unwrap().path()).unwrap();
            assert!(!bytes.windows(11).any(|w| w == b"secretisimo"));
        }
    }
}
