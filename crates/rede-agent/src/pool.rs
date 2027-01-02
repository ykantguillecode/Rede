//! Conexiones HTTP que se dejan abiertas para la siguiente petición: con muchos archivos pequeños,
//! cada uno se ahorraba poco más que abrir TCP y TLS. Van por huella, así que una conexión guardada
//! solo vale para quien ya demostró tener esa clave. El hub sigue comprobando sesión, pase y
//! `unshare` en cada petición.

use crate::tls;
use http_body_util::combinators::UnsyncBoxBody;
use hyper::body::{Bytes, Incoming};
use hyper::client::conn::http1::SendRequest;
use hyper::{Request, Response};
use hyper_util::rt::TokioIo;
use std::error::Error;
use std::io;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};
use tokio::task::AbortHandle;

pub(crate) type Body = UnsyncBoxBody<Bytes, Box<dyn Error + Send + Sync>>;

/// El hub corta a los 10 s una conexión callada: antes de eso se deja de reutilizar.
const IDLE: Duration = Duration::from_secs(5);
/// Por destino. El hub admite 16 por dirección y 64 en total.
const MAX_IDLE: usize = 4;

struct Conn {
    addr: String,
    pin: [u8; 32],
    sender: SendRequest<Body>,
    task: AbortHandle,
    since: Instant,
}

static POOL: Mutex<Vec<Conn>> = Mutex::new(Vec::new());

fn take(addr: &str, pin: [u8; 32]) -> Option<Conn> {
    let mut pool = POOL.lock().unwrap_or_else(PoisonError::into_inner);
    pool.retain(|c| !c.sender.is_closed() && c.since.elapsed() < IDLE);
    // `is_ready`: la respuesta anterior ya se ha leído entera.
    let found = pool
        .iter()
        .position(|c| c.pin == pin && c.addr == addr && c.sender.is_ready())?;
    Some(pool.swap_remove(found))
}

fn put(conn: Conn) {
    let mut pool = POOL.lock().unwrap_or_else(PoisonError::into_inner);
    pool.retain(|c| !c.sender.is_closed() && c.since.elapsed() < IDLE);
    let same = |c: &Conn| c.pin == conn.pin && c.addr == conn.addr;
    if pool.iter().filter(|c| same(c)).count() >= MAX_IDLE
        && let Some(oldest) = pool.iter().position(same)
    {
        // Soltar el emisor no corta la respuesta que esté llegando.
        pool.remove(oldest);
    }
    pool.push(conn);
}

async fn open(addr: &str, pin: [u8; 32]) -> io::Result<Conn> {
    let (stream, _) = tls::connect(addr, Some(pin)).await?;
    let (sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .map_err(io::Error::other)?;
    Ok(Conn {
        addr: addr.to_owned(),
        pin,
        sender,
        task: tokio::spawn(connection).abort_handle(),
        since: Instant::now(),
    })
}

/// Si se abandona la petición (al cancelar un envío), la conexión no puede seguir mandando sola.
struct Abort(Option<AbortHandle>);

impl Drop for Abort {
    fn drop(&mut self) {
        if let Some(task) = &self.0 {
            task.abort();
        }
    }
}

/// Manda `request` por una conexión guardada o por una nueva.
pub(crate) async fn send(
    addr: &str,
    pin: [u8; 32],
    mut request: Request<Body>,
) -> io::Result<Response<Incoming>> {
    loop {
        let (mut conn, reused) = match take(addr, pin) {
            Some(conn) => (conn, true),
            None => (open(addr, pin).await?, false),
        };
        let mut guard = Abort(Some(conn.task.clone()));
        match conn.sender.try_send_request(request).await {
            Ok(response) => {
                guard.0 = None;
                conn.since = Instant::now();
                put(conn);
                return Ok(response);
            }
            // Una guardada que ya estaba cerrada y no llegó a mandar nada: con otra.
            Err(mut e) => match e.take_message() {
                Some(back) if reused => request = back,
                _ => return Err(io::Error::other(e.into_error())),
            },
        }
    }
}
