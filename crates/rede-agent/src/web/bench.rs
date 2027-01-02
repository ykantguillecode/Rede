//! Una bajada cronometrada, para `rede bench`.

use super::ranges::{End, Job, MAX_WAYS, parallel, split};
use super::*;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

/// Baja una vez `path` (de `size` bytes) en `ways` tramos. Con `to`, por el mismo camino que la
/// app (escribe, comprueba la huella y luego borra); sin él, solo se cuenta lo que llega. Falla si
/// no se ha podido hacer tal como se pide, en vez de medir otra cosa.
pub async fn bench(
    target: &Target,
    cookie: &str,
    path: &str,
    size: u64,
    ways: usize,
    direct: bool,
    to: Option<&Path>,
) -> io::Result<Duration> {
    let ways = ways.clamp(1, MAX_WAYS);
    let since = Instant::now();
    let Some(to) = to else {
        drain(target, cookie, path, size, ways, direct).await?;
        return Ok(since.elapsed());
    };
    let mut reached = false;
    let mut told = || reached = true;
    let on_direct: Option<&mut (dyn FnMut() + Send)> = match direct {
        true => Some(&mut told),
        false => None,
    };
    let done = if ways == 1 {
        fetch_file(target, cookie, path, to, |_| {}, on_direct).await
    } else {
        parallel(target, cookie, path, to, size, ways, &mut |_| {}, on_direct)
            .await
            .and_then(|done| done.ok_or_else(unfit))
    };
    let took = since.elapsed();
    for suffix in ["", ".part", ".part.etag", ".part.map"] {
        let _ = std::fs::remove_file(beside(to, suffix));
    }
    let done = done?;
    if direct && !reached {
        return Err(no_direct());
    }
    if !done.verified || done.bytes != size {
        return Err(unfit());
    }
    Ok(took)
}

fn unfit() -> io::Error {
    io::Error::other(tr!(
        "the file could not be downloaded in that way (changed, busy or no fingerprint)",
        "no se ha podido bajar así (ha cambiado, está ocupado o no hay huella)"
    ))
}

fn no_direct() -> io::Error {
    io::Error::new(
        ErrorKind::Unsupported,
        tr!(
            "that device cannot be reached directly",
            "a ese equipo no se llega directamente"
        ),
    )
}

async fn drain(
    target: &Target,
    cookie: &str,
    path: &str,
    size: u64,
    ways: usize,
    direct: bool,
) -> io::Result<()> {
    let job = Arc::new(Job {
        target: target.clone(),
        cookie: cookie.to_owned(),
        path: path.to_owned(),
        etag: String::new(),
        size,
        direct: AtomicBool::new(direct),
    });
    let mut tasks = JoinSet::new();
    for (from, end) in split(size, ways) {
        let job = job.clone();
        tasks.spawn(async move {
            let response = job.ask(from, end).await.map_err(|e| match e {
                End::Cut(e) | End::No(e) => e,
                _ => unfit(),
            })?;
            let mut body = response.into_body();
            let mut got = 0;
            while let Some(frame) = timeout(SILENCE, body.frame()).await.map_err(|_| silent())? {
                got += frame
                    .map_err(io::Error::other)?
                    .data_ref()
                    .map_or(0, |d| d.len() as u64);
            }
            match got == end - from {
                true => Ok(()),
                false => Err(unfit()),
            }
        });
    }
    while let Some(done) = tasks.join_next().await {
        done.map_err(io::Error::other)??;
    }
    if direct && !job.direct.load(Ordering::Relaxed) {
        return Err(no_direct());
    }
    Ok(())
}
