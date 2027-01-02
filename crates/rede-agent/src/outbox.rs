//! La cola de envío: lo que este equipo tiene que mandar a otro que ahora no puede recibirlo. Un
//! `~/.rede/outbox/{id}.json` por envío, con la ruta del archivo, no una copia: se manda la versión
//! que haya cuando el otro equipo aparezca.

use crate::upload;
use crate::web::{self, Offered, Target, Who};
use hyper::{Method, StatusCode, header};
use rede_core::auth::{hex, random_bytes};
use rede_core::config::{self, create_home, write_atomic};
use rede_core::device::Key;
#[cfg(not(unix))]
use rede_core::path::hidden_or_link;
use rede_core::path::safe_open;
use rede_core::protocol::{self, Offer, transfer_id_ok};
use rede_core::tr;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;

/// Cada cuánto se mira la carpeta.
const LOOK: Duration = Duration::from_secs(10);
/// Sin aviso del hub, cada cuánto se reintenta.
const AGAIN: Duration = Duration::from_secs(300);
/// Sin sitio en el otro equipo.
const FULL: Duration = Duration::from_secs(3600);
const LIFE: u64 = 30 * 24 * 3600;

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    /// Un archivo, por su ruta canónica.
    File(PathBuf),
    /// Uno de dentro de una carpeta que se envía.
    Folder { root: PathBuf, rel: String },
}

impl Source {
    /// Un archivo suelto y cuánto mide.
    pub fn file(path: &Path) -> io::Result<(Source, u64)> {
        let path = path.canonicalize()?;
        let meta = std::fs::metadata(&path)?;
        if !meta.is_file() {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                tr!("that is not a file", "eso no es un archivo"),
            ));
        }
        Ok((Source::File(path), meta.len()))
    }

    /// Lo abre solo si sigue siendo lo que se encoló: nada de enlaces puestos después.
    fn open(&self) -> io::Result<File> {
        let moved = || {
            io::Error::new(
                ErrorKind::PermissionDenied,
                tr!(
                    "it is no longer the file that was queued",
                    "ya no es el archivo que se encoló"
                ),
            )
        };
        match self {
            Source::File(path) => {
                if path.canonicalize()? != *path {
                    return Err(moved());
                }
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
                // Antes de abrir: abrir un FIFO se queda colgado.
                let before = std::fs::symlink_metadata(path)?;
                if !before.is_file() {
                    return Err(moved());
                }
                let file = options.open(path)?;
                let after = file.metadata()?;
                #[cfg(unix)]
                let other = {
                    use std::os::unix::fs::MetadataExt;
                    (after.dev(), after.ino()) != (before.dev(), before.ino())
                };
                #[cfg(not(unix))]
                let other = hidden_or_link(&after);
                // Y la ruta sigue llevando al mismo sitio: ninguna carpeta cambiada por un enlace.
                if !after.is_file() || other || path.canonicalize()? != *path {
                    return Err(moved());
                }
                Ok(file)
            }
            Source::Folder { root, rel } => {
                if root.canonicalize()? != *root {
                    return Err(moved());
                }
                Ok(safe_open(root, rel)?.0)
            }
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Debug)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Waiting,
    Sending,
    Failed,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Item {
    pub v: u8,
    pub id: String,
    pub device: String,
    /// El hub que lo autorizó: a otro no se le manda.
    pub hub_pin: String,
    pub source: Source,
    /// Cómo se llamará allí.
    pub name: String,
    pub size: u64,
    pub created: u64,
    pub expires: u64,
    pub state: State,
    pub attempts: u32,
    /// Cuántas veces ha llegado con una huella distinta.
    #[serde(default)]
    pub rejected: u32,
    /// Por qué no ha salido todavía.
    pub error: String,
}

/// Algo que encolar.
pub struct New {
    pub source: Source,
    pub name: String,
    pub size: u64,
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn dir(home: &Path) -> PathBuf {
    home.join("outbox")
}

fn file(home: &Path, id: &str) -> PathBuf {
    dir(home).join(format!("{id}.json"))
}

/// Lo encolado, lo más antiguo primero.
pub fn list(home: &Path) -> Vec<Item> {
    let mut items: Vec<Item> = std::fs::read_dir(dir(home))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let item: Item = serde_json::from_slice(&std::fs::read(entry.path()).ok()?).ok()?;
            let named = transfer_id_ok(&item.id) && entry.path() == file(home, &item.id);
            (item.v == 1 && named).then_some(item)
        })
        .collect();
    items.sort_by(|a, b| (a.created, &a.name).cmp(&(b.created, &b.name)));
    items
}

/// Guarda el estado de uno, salvo que se haya cancelado mientras tanto.
fn save(home: &Path, item: &Item) {
    let write = || {
        let _lock = config::lock(home)?;
        let path = file(home, &item.id);
        if path.exists() {
            write_atomic(&path, &serde_json::to_vec(item)?)?;
        }
        Ok::<_, io::Error>(())
    };
    if let Err(e) = write() {
        eprintln!("outbox: {e}");
    }
}

fn delete(home: &Path, id: &str) -> io::Result<()> {
    let _lock = config::lock(home)?;
    std::fs::remove_file(file(home, id))
}

/// El cerrojo que tiene el agente mientras atiende la cola.
fn alive(home: &Path) -> Option<File> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(false);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let file = options.open(home.join("agent.lock")).ok()?;
    file.try_lock().ok()?;
    Some(file)
}

/// ¿Hay un agente en marcha con esta carpeta?
pub fn agent_running(home: &Path) -> bool {
    alive(home).is_none()
}

/// Encola `new` para `device`. La sesión autoriza y el pase de este equipo dice quién envía.
pub async fn queue(
    home: &Path,
    target: &Target,
    cookie: &str,
    device: &str,
    new: Vec<New>,
) -> io::Result<()> {
    let no = |message: String| Err(io::Error::new(ErrorKind::NotConnected, message));
    let key = Key::load(home)?;
    if key.pin()? != target.pin {
        return no(tr!(
            "that device is off, and this one is paired with another hub: it cannot be queued",
            "ese equipo está apagado, y este está emparejado con otro hub: no se puede encolar"
        ));
    }
    if alive(home).is_some() {
        return no(tr!(
            "that device is off, and the agent of this one is not running (or is old): nothing would send it later",
            "ese equipo está apagado, y el agente de este no está en marcha (o es antiguo): nadie lo mandaría después"
        ));
    }
    let created = now();
    let mut items = Vec::new();
    for New { source, name, size } in new {
        items.push(Item {
            v: 1,
            id: hex(&random_bytes::<16>()?),
            device: device.to_owned(),
            hub_pin: hex(&target.pin),
            source,
            name,
            size,
            created,
            expires: created + LIFE,
            state: State::Waiting,
            attempts: 0,
            rejected: 0,
            error: String::new(),
        });
    }
    // Primero el hub: si el agente viera el archivo antes, le dirían que no está autorizado.
    let ids: Vec<_> = items
        .iter()
        .map(|i| serde_json::json!({ "id": i.id, "name": i.name }))
        .collect();
    let path = format!("{}/{}", protocol::QUEUE_PATH, web::encode(device));
    let extra = [
        (
            header::HeaderName::from_static(protocol::SEND_HEADER),
            "1".to_owned(),
        ),
        Who::Agent(&key.token).header(),
        Who::Session(cookie).header(),
    ];
    let body = serde_json::json!({ "items": ids }).to_string();
    let response = web::request(target, Method::POST, &path, "", body, &extra).await?;
    match response.status() {
        StatusCode::OK => {}
        StatusCode::NOT_FOUND => {
            return no(tr!(
                "no such device, or the hub is too old to queue: update it",
                "no existe ese equipo, o el hub es antiguo y no sabe encolar: actualízalo"
            ));
        }
        StatusCode::INSUFFICIENT_STORAGE => {
            return no(tr!("the queue is full", "la cola está llena"));
        }
        status => return Err(web::not_sent(status)),
    }
    create_home(&dir(home))?;
    for item in items {
        write_atomic(&file(home, &item.id), &serde_json::to_vec(&item)?)?;
    }
    Ok(())
}

/// Quita uno de la cola; si se está mandando, se corta. Avisar al hub es de cortesía: sin el
/// archivo aquí no hay nada que mandar, y allí caduca solo.
pub async fn cancel(home: &Path, id: &str) -> io::Result<()> {
    let missing = || {
        io::Error::new(
            ErrorKind::NotFound,
            tr!(
                "there is no such queued send",
                "no hay ningún envío así en espera"
            ),
        )
    };
    if !transfer_id_ok(id) {
        return Err(missing());
    }
    delete(home, id).map_err(|_| missing())?;
    forget_on_hub(home, id).await;
    Ok(())
}

/// Dice al hub que ya no hace falta apuntarlo. Si no llega, allí caduca solo.
async fn forget_on_hub(home: &Path, id: &str) {
    if let Ok(key) = Key::load(home)
        && let Ok(pin) = key.pin()
    {
        let path = format!("{}/{id}", protocol::QUEUE_PATH);
        let extra = [Who::Agent(&key.token).header()];
        let target = Target { addr: key.hub, pin };
        let asked = web::request(&target, Method::DELETE, &path, "", String::new(), &extra);
        let _ = tokio::time::timeout(Duration::from_secs(5), asked).await;
    }
}

/// En qué ha quedado un intento.
enum Outcome {
    Sent,
    Wait(Duration, String),
    /// Llegó con una huella distinta.
    Corrupt(String),
    Never(String),
}

/// Veces que se repite un envío que llega mal.
const MAX_REJECTED: u32 = 3;

fn refused(status: StatusCode) -> Outcome {
    let why = web::not_sent(status).to_string();
    match status {
        StatusCode::GONE => Outcome::Never(tr!(
            "the hub no longer authorises it: queue it again",
            "el hub ya no lo autoriza: vuelve a encolarlo"
        )),
        StatusCode::INSUFFICIENT_STORAGE => Outcome::Wait(FULL, why),
        // Quien recibe ya ha borrado lo que tenía: el siguiente intento empieza de cero.
        StatusCode::UNPROCESSABLE_ENTITY => Outcome::Corrupt(why),
        _ => Outcome::Wait(AGAIN, why),
    }
}

async fn attempt(target: &Target, token: &str, item: &Item, file: File) -> io::Result<Outcome> {
    let meta = file.metadata()?;
    let offered = Offer {
        id: item.id.clone(),
        name: item.name.clone(),
        size: meta.len(),
        // Si ha cambiado desde el intento anterior, quien recibe empieza de cero.
        stamp: upload::etag(&meta),
    };
    let who = Who::Agent(token);
    let offset = match web::offer(target, who, &item.device, &offered).await? {
        Offered::From(offset) => offset,
        Offered::Saved(_) => return Ok(Outcome::Sent),
        Offered::No(status) => return Ok(refused(status)),
        Offered::Old => {
            let why = tr!(
                "update Rede on that device (or on the hub)",
                "actualiza Rede en ese equipo (o en el hub)"
            );
            return Ok(Outcome::Wait(AGAIN, why));
        }
    };
    let file = Arc::new(file);
    let response = web::push(
        target,
        who,
        &item.device,
        &offered,
        offset,
        &file,
        &mut false,
        &mut |_| {},
    )
    .await?;
    Ok(match response.status() {
        StatusCode::CREATED => Outcome::Sent,
        _ if response.headers().contains_key(protocol::QUEUE_HEADER) => refused(StatusCode::GONE),
        status => refused(status),
    })
}

/// Atiende la cola: un intento cuando el envío es nuevo, cuando el hub avisa de que el destino ya
/// puede, y si no cada 5 minutos.
// shortcut: de uno en uno; un archivo enorme retrasa los de otros equipos. Uno por destino si molesta.
pub(crate) async fn run(
    home: PathBuf,
    token: String,
    pin: [u8; 32],
    address: watch::Receiver<String>,
    mut ready: mpsc::Receiver<String>,
) {
    let mut lock = None;
    // Cuándo toca el siguiente intento; `true`: ni un aviso lo adelanta.
    let mut next: HashMap<String, (Instant, bool)> = HashMap::new();
    let mut tick = tokio::time::interval(LOOK);
    loop {
        let mut woken = HashSet::new();
        tokio::select! {
            _ = tick.tick() => {}
            Some(device) = ready.recv() => { woken.insert(device); }
        }
        while let Ok(device) = ready.try_recv() {
            woken.insert(device);
        }
        if lock.is_none() {
            lock = alive(&home);
            if lock.is_none() {
                continue;
            }
            // Lo que se quedó a medias al parar.
            for mut item in list(&home) {
                if item.state == State::Sending {
                    item.state = State::Waiting;
                    save(&home, &item);
                }
            }
        }
        for mut item in list(&home) {
            let due = match next.get(&item.id) {
                None => true,
                Some((at, held)) => {
                    *at <= Instant::now() || (!held && woken.contains(&item.device))
                }
            };
            // Puede haberse cancelado mientras salían los anteriores.
            if item.state == State::Failed || !due || !file(&home, &item.id).exists() {
                continue;
            }
            let outcome = if item.expires <= now() {
                Outcome::Never(tr!(
                    "it has waited too long",
                    "lleva demasiado tiempo esperando"
                ))
            } else if item.hub_pin != hex(&pin) {
                Outcome::Wait(
                    AGAIN,
                    tr!(
                        "this device is now paired with another hub",
                        "este equipo está ahora emparejado con otro hub"
                    ),
                )
            } else {
                match item.source.open() {
                    // Un enlace o algo que no es un archivo no se arregla solo; un USB desmontado o
                    // demasiados archivos abiertos, sí.
                    Err(e) if e.kind() == ErrorKind::PermissionDenied => {
                        Outcome::Never(e.to_string())
                    }
                    Err(e) => Outcome::Wait(AGAIN, e.to_string()),
                    Ok(opened) => {
                        item.state = State::Sending;
                        item.attempts += 1;
                        save(&home, &item);
                        let target = Target {
                            addr: crate::host_port(&address.borrow()).to_owned(),
                            pin,
                        };
                        let cancelled = async {
                            while file(&home, &item.id).exists() {
                                tokio::time::sleep(Duration::from_millis(500)).await;
                            }
                        };
                        tokio::select! {
                            sent = attempt(&target, &token, &item, opened) => {
                                sent.unwrap_or_else(|e| Outcome::Wait(AGAIN, e.to_string()))
                            }
                            () = cancelled => continue,
                        }
                    }
                }
            };
            match outcome {
                Outcome::Sent => {
                    let _ = delete(&home, &item.id);
                    forget_on_hub(&home, &item.id).await;
                    next.remove(&item.id);
                }
                Outcome::Wait(pause, why) => {
                    next.insert(item.id.clone(), (Instant::now() + pause, pause == FULL));
                    (item.state, item.error) = (State::Waiting, why);
                    save(&home, &item);
                }
                Outcome::Corrupt(why) => {
                    item.rejected += 1;
                    item.state = if item.rejected < MAX_REJECTED {
                        // Ni un aviso del hub lo adelanta.
                        next.insert(item.id.clone(), (Instant::now() + LOOK, true));
                        State::Waiting
                    } else {
                        State::Failed
                    };
                    item.error = why;
                    save(&home, &item);
                }
                Outcome::Never(why) => {
                    (item.state, item.error) = (State::Failed, why);
                    save(&home, &item);
                }
            }
        }
    }
}
