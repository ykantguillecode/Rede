//! Recibir un archivo que manda otro equipo: solo si aquí se ha elegido una carpeta de entrada,
//! siempre dentro de ella, sin pisar nada y sin dejar nada a medias.

use crate::tls;
use http_body_util::{BodyExt, Empty};
use hyper::body::{Bytes, Incoming};
use hyper_util::rt::TokioIo;
use rede_core::config::Config;
use rede_core::incoming::{clean_name, free_space, mark_downloaded, place};
use rede_core::protocol::{AgentMsg, INBOX_PATH, Push, STATUS_HEADER};
use rede_core::tr;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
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

/// Atiende un `Push` de principio a fin y devuelve lo que hay que contarle al hub.
pub(crate) async fn receive(
    link: Link,
    home: PathBuf,
    user_home: PathBuf,
    push: Push,
    permit: Option<OwnedSemaphorePermit>,
) -> AgentMsg {
    let req_id = push.req_id.clone();
    let what = push.name.clone();
    let (status, name) = match take(link, home, user_home, push, permit.is_some()).await {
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
    };
    AgentMsg::Received {
        req_id,
        status,
        name,
    }
}

/// Pide el cuerpo del archivo al hub, diciendo si lo quiere.
async fn pick_up(link: &Link, req_id: &str, status: u16) -> io::Result<Incoming> {
    let (tcp, _) = tls::connect(&link.host, Some(link.pin)).await?;
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(tcp))
        .await
        .map_err(io::Error::other)?;
    tokio::spawn(connection);
    let request = hyper::Request::get(format!("{INBOX_PATH}/{req_id}"))
        .header("host", &link.host)
        .header("authorization", format!("Bearer {}", link.token))
        .header(STATUS_HEADER, status)
        .body(Empty::<Bytes>::new())
        .map_err(io::Error::other)?;
    let response = timeout(IDLE, sender.send_request(request))
        .await
        .map_err(|_| io::Error::from(ErrorKind::TimedOut))?
        .map_err(io::Error::other)?;
    if response.status() != hyper::StatusCode::OK {
        return Err(io::Error::other(format!(
            "the hub answered {}",
            response.status()
        )));
    }
    Ok(response.into_body())
}

async fn take(
    link: Link,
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
    let (_reserved, size) = Reserved::new(push.size);
    let (h, u) = (home.clone(), user_home.clone());
    let decided = tokio::task::spawn_blocking(move || decide(&h, &u, size, has_room))
        .await
        .map_err(io::Error::other)?;
    let dir = match decided {
        Ok(dir) => dir,
        Err(status) => {
            // El hub tiene a alguien esperando: la respuesta negativa también se entrega.
            let _ = pick_up(&link, &push.req_id, status).await;
            return Ok((status, String::new()));
        }
    };
    let body = pick_up(&link, &push.req_id, 200).await?;
    let part = dir.join(format!(".rede-{}.part", push.req_id));
    let _leftover = Leftover(part.clone());
    let still_wanted = {
        let dir = dir.clone();
        move || inbox(&home, &user_home).as_ref() == Some(&dir)
    };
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
    let path = placed?;
    println!("{}", tr!("received {}", "recibido {}", path.display()));
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    Ok((201, name.into_owned()))
}

/// Escribe exactamente `size` bytes en un archivo nuevo, que solo su dueño puede leer.
async fn write(
    mut body: impl hyper::body::Body<Data = Bytes, Error: std::fmt::Display> + Unpin,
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
    let mut total = 0u64;
    let mut checked = Instant::now();
    while let Some(frame) = timeout(IDLE, body.frame())
        .await
        .map_err(|_| io::Error::from(ErrorKind::TimedOut))?
    {
        let frame = frame.map_err(|e| io::Error::other(e.to_string()))?;
        let Ok(data) = frame.into_data() else {
            continue;
        };
        total += data.len() as u64;
        if total > size {
            return Err(io::Error::from(ErrorKind::InvalidData));
        }
        if checked.elapsed() >= Duration::from_secs(1) {
            checked = Instant::now();
            if !still_wanted() {
                return Err(io::Error::from(ErrorKind::PermissionDenied));
            }
        }
        file.write_all(&data).await?;
    }
    if total != size || !still_wanted() {
        return Err(io::Error::from(ErrorKind::UnexpectedEof));
    }
    file.flush().await?;
    file.get_ref().sync_all().await
}

/// Lo que dejó a medias un corte de luz. Solo los temporales propios.
pub(crate) fn sweep(dir: &Path) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with(".rede-") && name.ends_with(".part") {
            let _ = std::fs::remove_file(entry.path());
        }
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
    fn al_arrancar_solo_se_borran_los_temporales_propios() {
        let t = tempfile::tempdir().unwrap();
        for name in [".rede-ab.part", "otro.part", ".rede-nota"] {
            std::fs::write(t.path().join(name), "x").unwrap();
        }
        sweep(t.path());
        assert!(!t.path().join(".rede-ab.part").exists());
        assert!(t.path().join("otro.part").exists() && t.path().join(".rede-nota").exists());
    }
}
