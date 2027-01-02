//! Bajada de un archivo grande en varios rangos a la vez (varias peticiones `Range` en paralelo,
//! cada una por su conexión). Los tramos que faltan se apuntan en `to.part.map`, así que se
//! reanuda; todos tienen que traer la misma etiqueta y al final se compara la huella del archivo
//! entero. Ante cualquier cosa rara se baja como siempre, de un tirón.

use super::*;
use std::fs::{File, OpenOptions};
use std::sync::atomic::AtomicBool;

/// El agente admite cuatro subidas a la vez.
pub const MAX_WAYS: usize = 4;
/// Por debajo no compensa repartir.
pub const PARTS_FROM: u64 = 64 << 20;

#[derive(serde::Serialize, serde::Deserialize)]
struct Map {
    etag: String,
    size: u64,
    /// (primer byte que falta, fin) de cada tramo.
    ranges: Vec<(u64, u64)>,
}

/// Por qué deja de pedir un tramo.
pub(super) enum End {
    Done,
    /// No quedan plazas: se sigue con menos a la vez.
    Busy,
    Cut(io::Error),
    /// El archivo ya no es el mismo, o quien contesta no entiende de rangos.
    Changed,
    No(io::Error),
}

pub(super) struct Job {
    pub(super) target: Target,
    pub(super) cookie: String,
    pub(super) path: String,
    pub(super) etag: String,
    pub(super) size: u64,
    /// Probar sin pasar por el hub.
    pub(super) direct: AtomicBool,
}

impl Job {
    /// Pide los bytes de `from` (incluido) a `end` (sin incluir).
    pub(super) async fn ask(&self, from: u64, end: u64) -> Result<Response<Incoming>, End> {
        let mut extra = vec![(header::RANGE, format!("bytes={from}-{}", end - 1))];
        if !self.etag.is_empty() {
            extra.push((header::IF_RANGE, self.etag.clone()));
        }
        let mut shortcut = None;
        if self.direct.load(Ordering::Relaxed) {
            match direct_request(&self.target, &self.cookie, &self.path, &extra).await {
                Ok(response) => shortcut = Some(response),
                Err(_) => self.direct.store(false, Ordering::Relaxed),
            }
        }
        let response = match shortcut {
            Some(response) => response,
            None => request(
                &self.target,
                Method::GET,
                &self.path,
                &self.cookie,
                String::new(),
                &extra,
            )
            .await
            .map_err(End::Cut)?,
        };
        let header = |name| {
            response
                .headers()
                .get(name)
                .and_then(|v: &header::HeaderValue| v.to_str().ok())
                .unwrap_or_default()
        };
        let wanted = format!("bytes {from}-{}/{}", end - 1, self.size);
        match response.status().as_u16() {
            206 if header(header::CONTENT_RANGE) == wanted
                && !header(header::ETAG).is_empty()
                && (self.etag.is_empty() || header(header::ETAG) == self.etag) =>
            {
                Ok(response)
            }
            200 | 206 | 416 | 502 => Err(End::Changed),
            429 | 503 => Err(End::Busy),
            504 => Err(End::Cut(refused(response.status()))),
            _ => Err(End::No(refused(response.status()))),
        }
    }
}

struct Parts {
    job: Job,
    file: Arc<File>,
    next: Vec<AtomicU64>,
    ends: Vec<u64>,
    /// Tramos sin nadie que los pida.
    queue: Mutex<Vec<usize>>,
}

impl Parts {
    fn left(&self) -> u64 {
        let next = self.next.iter().map(|n| n.load(Ordering::Relaxed));
        self.ends.iter().zip(next).map(|(e, n)| e - n).sum()
    }

    fn queue(&self) -> std::sync::MutexGuard<'_, Vec<usize>> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn save(&self, map: &Path) -> io::Result<()> {
        let next = self.next.iter().map(|n| n.load(Ordering::Relaxed));
        let now = Map {
            etag: self.job.etag.clone(),
            size: self.job.size,
            ranges: next.zip(self.ends.iter().copied()).collect(),
        };
        rede_core::config::write_atomic(map, &serde_json::to_vec(&now)?)
    }

    async fn receive(&self, i: usize, response: Response<Incoming>) -> Result<(), End> {
        let mut body = response.into_body();
        let mut at = self.next[i].load(Ordering::Relaxed);
        let mut buf = Vec::with_capacity(CHUNK * 2);
        let result = loop {
            let frame = match timeout(SILENCE, body.frame()).await {
                Err(_) => break Err(End::Cut(silent())),
                Ok(None) => break Ok(()),
                Ok(Some(Err(e))) => break Err(End::Cut(io::Error::other(e))),
                Ok(Some(Ok(frame))) => frame,
            };
            let Ok(data) = frame.into_data() else {
                continue;
            };
            // Nunca fuera de su tramo.
            if (buf.len() + data.len()) as u64 > self.ends[i] - at {
                break Err(End::Changed);
            }
            buf.extend_from_slice(&data);
            if buf.len() >= CHUNK {
                at = self.write(i, at, &mut buf).await?;
            }
        };
        // Aunque se haya cortado: lo recibido vale.
        at = self.write(i, at, &mut buf).await?;
        match result {
            Ok(()) if at < self.ends[i] => Err(End::Cut(io::Error::from(ErrorKind::UnexpectedEof))),
            other => other,
        }
    }

    /// Escribe y solo entonces lo da por hecho.
    async fn write(&self, i: usize, at: u64, buf: &mut Vec<u8>) -> Result<u64, End> {
        let (file, mut data) = (self.file.clone(), std::mem::take(buf));
        let (data, end) = tokio::task::spawn_blocking(move || {
            hash::write_at(&file, &data, at)?;
            let end = at + data.len() as u64;
            data.clear();
            Ok::<_, io::Error>((data, end))
        })
        .await
        .map_err(|e| End::No(io::Error::other(e)))?
        .map_err(End::No)?;
        *buf = data;
        self.next[i].store(end, Ordering::Relaxed);
        Ok(end)
    }

    async fn work(self: Arc<Self>, mut first: Option<(usize, Response<Incoming>)>) -> End {
        loop {
            let (i, response) = match first.take() {
                Some(asked) => asked,
                None => {
                    let Some(i) = self.queue().pop() else {
                        return End::Done;
                    };
                    let from = self.next[i].load(Ordering::Relaxed);
                    match self.job.ask(from, self.ends[i]).await {
                        Ok(response) => (i, response),
                        Err(end) => {
                            self.queue().push(i);
                            return end;
                        }
                    }
                }
            };
            if let Err(end) = self.receive(i, response).await {
                self.queue().push(i);
                return end;
            }
        }
    }
}

/// `size` bytes repartidos en `ways` tramos seguidos.
pub(super) fn split(size: u64, ways: usize) -> Vec<(u64, u64)> {
    let ways = (ways as u64).clamp(1, size.max(1));
    (0..ways)
        .map(|i| (size * i / ways, size * (i + 1) / ways))
        .collect()
}

/// Como `download` (o `download_direct` con `on_direct`), pero los archivos de más de
/// `PARTS_FROM` llegan en hasta `ways` tramos a la vez. `size` es el que dice la lista.
#[allow(clippy::too_many_arguments)]
pub async fn download_ranges(
    target: &Target,
    cookie: &str,
    path: &str,
    to: &Path,
    size: u64,
    ways: usize,
    mut progress: impl FnMut(u64),
    mut on_direct: Option<&mut (dyn FnMut() + Send)>,
) -> io::Result<Downloaded> {
    let ways = ways.min(MAX_WAYS);
    if size > PARTS_FROM && ways > 1 {
        let shortcut: Option<&mut (dyn FnMut() + Send)> = match on_direct {
            Some(ref mut f) => Some(&mut **f),
            None => None,
        };
        let done = parallel(
            target,
            cookie,
            path,
            to,
            size,
            ways,
            &mut progress,
            shortcut,
        )
        .await?;
        if let Some(done) = done {
            return Ok(done);
        }
    }
    fetch_file(target, cookie, path, to, progress, on_direct).await
}

/// `None`: así no se puede; que se baje de un tirón.
#[allow(clippy::too_many_arguments)]
pub(super) async fn parallel(
    target: &Target,
    cookie: &str,
    path: &str,
    to: &Path,
    size: u64,
    ways: usize,
    progress: &mut impl FnMut(u64),
    on_direct: Option<&mut (dyn FnMut() + Send)>,
) -> io::Result<Option<Downloaded>> {
    let part = beside(to, ".part");
    let note = beside(to, ".part.etag");
    let map = beside(to, ".part.map");
    let discard = || {
        let _ = std::fs::remove_file(&part);
        let _ = std::fs::remove_file(&map);
    };
    // Hay una bajada de un tirón a medias: que siga ella.
    if note.symlink_metadata().is_ok() {
        return Ok(None);
    }
    let old: Option<Map> = std::fs::read(&map)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        // Solo un archivo normal: nunca se escribe a través de un enlace.
        .filter(|m: &Map| {
            std::fs::symlink_metadata(&part).is_ok_and(|p| p.is_file() && p.len() == size)
                && m.size == size
                && !m.etag.is_empty()
                && m.ranges.len() <= MAX_WAYS
                && m.ranges
                    .iter()
                    .all(|&(next, end)| next <= end && end <= size)
        });
    let fresh = old.is_none();
    let mut job = Job {
        target: target.clone(),
        cookie: cookie.to_owned(),
        path: path.to_owned(),
        etag: String::new(),
        size,
        direct: on_direct.is_some().into(),
    };
    let (ranges, mut first) = match old {
        Some(old) => {
            job.etag = old.etag;
            (old.ranges, None)
        }
        None => {
            let ranges = split(size, ways);
            // El primer tramo dice la etiqueta que tienen que traer los demás.
            let Ok(response) = job.ask(ranges[0].0, ranges[0].1).await else {
                return Ok(None);
            };
            job.etag = response
                .headers()
                .get(header::ETAG)
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default()
                .to_owned();
            (ranges, Some((0, response)))
        }
    };
    // Al reanudar aún no se sabe si se llega directo: se cuenta al acabar.
    let mut told = on_direct;
    if fresh
        && job.direct.load(Ordering::Relaxed)
        && let Some(told) = told.take()
    {
        told();
    }
    let mut options = OpenOptions::new();
    options.read(true).write(true);
    if fresh {
        discard();
        options.create_new(true);
    } else {
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::custom_flags(&mut options, libc::O_NOFOLLOW);
    }
    let file = options.open(&part)?;
    file.set_len(size)?;
    let etag = job.etag.clone();
    let mut asking = JoinSet::new();
    if let Some(url) = hash_url(path) {
        asking.spawn(remote_hash(target.clone(), cookie.to_owned(), url));
    }
    let parts = Arc::new(Parts {
        next: ranges.iter().map(|r| r.0.into()).collect(),
        ends: ranges.iter().map(|r| r.1).collect(),
        job,
        file: Arc::new(file),
        queue: Mutex::default(),
    });
    parts.save(&map)?;
    progress(size - parts.left());
    let mut width = ways;
    let mut retries = RETRIES.iter();
    loop {
        let skip = first.as_ref().map(|(i, _)| *i);
        *parts.queue() = (0..parts.ends.len())
            .rev()
            .filter(|&i| Some(i) != skip && parts.next[i].load(Ordering::Relaxed) < parts.ends[i])
            .collect();
        let pending = parts.queue().len() + usize::from(first.is_some());
        if pending == 0 {
            break;
        }
        let mut workers = JoinSet::new();
        for _ in 0..width.min(pending) {
            workers.spawn(parts.clone().work(first.take()));
        }
        let mut tick = tokio::time::interval(Duration::from_millis(200));
        let mut saved = tokio::time::Instant::now();
        let (mut busy, mut cut) = (0, None);
        loop {
            tokio::select! {
                ended = workers.join_next() => match ended {
                    None => break,
                    Some(Err(e)) => return Err(io::Error::other(e)),
                    Some(Ok(End::Done)) => {}
                    Some(Ok(End::Busy)) => busy += 1,
                    Some(Ok(End::Cut(e))) => cut = Some(e),
                    Some(Ok(End::Changed)) => {
                        workers.shutdown().await;
                        discard();
                        return Ok(None);
                    }
                    Some(Ok(End::No(e))) => {
                        workers.shutdown().await;
                        parts.save(&map)?;
                        // Ya no se comparte: lo que hubiera a medias tampoco se queda.
                        if e.kind() == ErrorKind::NotFound {
                            discard();
                        }
                        return Err(e);
                    }
                },
                _ = tick.tick() => {
                    progress(size - parts.left());
                    if saved.elapsed() >= Duration::from_secs(1) {
                        saved = tokio::time::Instant::now();
                        parts.save(&map)?;
                    }
                }
            }
        }
        progress(size - parts.left());
        parts.save(&map)?;
        if parts.left() == 0 {
            break;
        }
        width = width.saturating_sub(busy).max(1);
        match retries.next() {
            Some(wait) => tokio::time::sleep(Duration::from_secs(*wait)).await,
            None => return Err(cut.unwrap_or_else(|| refused(StatusCode::TOO_MANY_REQUESTS))),
        }
    }
    if parts.job.direct.load(Ordering::Relaxed)
        && let Some(told) = told
    {
        told();
    }
    let mine = local_hash(part.clone(), size).await?.finalize().to_hex();
    let theirs = timeout(hash_wait(size), asking.join_next())
        .await
        .ok()
        .flatten()
        .and_then(|r| r.ok().flatten());
    let verified = match theirs {
        None => false,
        Some((tag, hash)) if tag == etag && hash == mine.as_str() => true,
        Some(_) => {
            discard();
            return Ok(None);
        }
    };
    tokio::fs::rename(&part, to).await?;
    let _ = tokio::fs::remove_file(&map).await;
    Ok(Some(Downloaded {
        bytes: size,
        verified,
    }))
}

#[cfg(test)]
mod tests {
    use super::split;

    #[test]
    fn los_tramos_cubren_el_archivo_sin_solaparse() {
        for (size, ways) in [(10, 4), (1, 4), (100, 1), ((1 << 30) + 7, 3)] {
            let parts = split(size, ways);
            assert_eq!(parts[0].0, 0);
            assert_eq!(parts.last().unwrap().1, size);
            assert!(parts.windows(2).all(|w| w[0].1 == w[1].0));
            assert!(parts.iter().all(|p| p.0 < p.1) && parts.len() <= ways);
        }
    }
}
