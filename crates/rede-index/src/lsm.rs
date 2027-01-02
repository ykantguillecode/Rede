//! Un LSM mínimo: las escrituras se juntan en memoria (memtable), se vuelcan a segmentos
//! ordenados que ya no se tocan, y un manifiesto dice cuáles valen. Borrar es escribir una lápida.
//! Sin diario (WAL): lo que no llegó a volcarse se vuelve a indexar.

use rede_core::config::{create_home, write_atomic};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

const MANIFEST: &str = "manifest";
/// Con esto en memoria se vuelca.
const MEM_LIMIT: usize = 4 << 20;
/// Con más segmentos que estos se juntan los recientes.
pub const MAX_SEGMENTS: usize = 6;
/// De cada cuántas claves se recuerda la posición.
const SPARSE: usize = 128;
const HASH: usize = 32;
const TOMBSTONE: u32 = u32::MAX;
/// Ni las claves ni los valores de aquí llegan a esto: un tamaño mayor es un segmento roto.
const MAX_LEN: u32 = 64 << 10;

fn corrupt() -> io::Error {
    io::Error::new(ErrorKind::InvalidData, "corrupt index")
}

fn read_at(file: &File, buf: &mut [u8], offset: u64) -> io::Result<usize> {
    #[cfg(unix)]
    return std::os::unix::fs::FileExt::read_at(file, buf, offset);
    #[cfg(windows)]
    return std::os::windows::fs::FileExt::seek_read(file, buf, offset);
}

/// Un segmento: registros `[klen u32][vlen u32][clave][valor]` ordenados y el SHA-256 al final.
pub struct Segment {
    number: u64,
    file: File,
    /// Bytes de registros, sin la suma del final.
    len: u64,
    sparse: Vec<(Vec<u8>, u64)>,
}

/// Lee registros seguidos, con su propio búfer (varios pueden leer el mismo archivo a la vez).
struct Cursor<'a> {
    segment: &'a Segment,
    /// Posición en el archivo del principio del búfer.
    at: u64,
    buf: Vec<u8>,
    used: usize,
}

type Record = (Vec<u8>, Option<Vec<u8>>);

impl Cursor<'_> {
    fn take(&mut self, n: usize) -> io::Result<Vec<u8>> {
        while self.buf.len() - self.used < n {
            self.compact_buffer();
            let have = self.buf.len();
            let left = self.segment.len.saturating_sub(self.at + have as u64);
            let want = (64 << 10).max(n).min(left as usize);
            if want == 0 {
                return Err(corrupt());
            }
            self.buf.resize(have + want, 0);
            let got = read_at(
                &self.segment.file,
                &mut self.buf[have..],
                self.at + have as u64,
            )?;
            self.buf.truncate(have + got);
            if got == 0 {
                return Err(corrupt());
            }
        }
        let out = self.buf[self.used..self.used + n].to_vec();
        self.used += n;
        Ok(out)
    }

    /// Por dónde va, desde el principio del archivo.
    fn position(&self) -> u64 {
        self.at + self.used as u64
    }

    fn next(&mut self) -> io::Result<Option<Record>> {
        if self.position() >= self.segment.len {
            return Ok(None);
        }
        let head = self.take(8)?;
        let klen = u32::from_le_bytes(head[..4].try_into().map_err(|_| corrupt())?);
        let vlen = u32::from_le_bytes(head[4..].try_into().map_err(|_| corrupt())?);
        if klen > MAX_LEN || (vlen != TOMBSTONE && vlen > MAX_LEN) {
            return Err(corrupt());
        }
        let key = self.take(klen as usize)?;
        let value = match vlen {
            TOMBSTONE => None,
            n => Some(self.take(n as usize)?),
        };
        Ok(Some((key, value)))
    }

    /// Suelta lo ya leído.
    fn compact_buffer(&mut self) {
        self.at += self.used as u64;
        self.buf.drain(..self.used);
        self.used = 0;
    }
}

impl Segment {
    fn path(dir: &Path, number: u64) -> PathBuf {
        dir.join(format!("{number:016x}.seg"))
    }

    fn cursor(&self, at: u64) -> Cursor<'_> {
        Cursor {
            segment: self,
            at,
            buf: Vec::new(),
            used: 0,
        }
    }

    /// Abre comprobando la suma entera, sin cargarlo en memoria.
    fn open(dir: &Path, number: u64) -> io::Result<Segment> {
        let file = File::open(Self::path(dir, number))?;
        let len = file
            .metadata()?
            .len()
            .checked_sub(HASH as u64)
            .ok_or_else(corrupt)?;
        let mut hasher = Sha256::new();
        let mut chunk = vec![0u8; 64 << 10];
        let mut at = 0;
        while at < len {
            let want = (len - at).min(chunk.len() as u64) as usize;
            let got = read_at(&file, &mut chunk[..want], at)?;
            if got == 0 {
                return Err(corrupt());
            }
            hasher.update(&chunk[..got]);
            at += got as u64;
        }
        let mut sum = [0u8; HASH];
        if read_at(&file, &mut sum, len)? != HASH || sum[..] != hasher.finalize()[..] {
            return Err(corrupt());
        }
        let mut segment = Segment {
            number,
            file,
            len,
            sparse: Vec::new(),
        };
        let mut sparse = Vec::new();
        let mut cursor = segment.cursor(0);
        let mut n = 0usize;
        loop {
            cursor.compact_buffer();
            let start = cursor.at;
            let Some((key, _)) = cursor.next()? else {
                break;
            };
            if n.is_multiple_of(SPARSE) {
                sparse.push((key, start));
            }
            n += 1;
        }
        segment.sparse = sparse;
        Ok(segment)
    }
}

/// Recorre en orden las claves que empiezan por `prefix`; de cada una vale la del segmento más
/// nuevo (el último) y las borradas no salen. `f` devuelve `false` para parar.
pub fn scan(
    segments: &[Arc<Segment>],
    prefix: &[u8],
    mut f: impl FnMut(&[u8], &[u8]) -> io::Result<bool>,
) -> io::Result<()> {
    walk(segments, prefix, |k, v| v.map_or(Ok(true), |v| f(k, v)))
}

/// Como `scan`, pero las borradas también salen, sin valor.
fn walk(
    segments: &[Arc<Segment>],
    prefix: &[u8],
    mut f: impl FnMut(&[u8], Option<&[u8]>) -> io::Result<bool>,
) -> io::Result<()> {
    let mut sources = Vec::with_capacity(segments.len());
    for segment in segments {
        // El último punto recordado anterior al prefijo.
        let from = segment
            .sparse
            .partition_point(|(k, _)| k.as_slice() < prefix);
        let start = from.checked_sub(1).map_or(0, |i| segment.sparse[i].1);
        let mut cursor = segment.cursor(start);
        let mut head = cursor.next()?;
        while head.as_ref().is_some_and(|(k, _)| k.as_slice() < prefix) {
            cursor.compact_buffer();
            head = cursor.next()?;
        }
        sources.push((cursor, head));
    }
    loop {
        let Some(key) = sources
            .iter()
            .filter_map(|(_, h)| h.as_ref().map(|(k, _)| k))
            .filter(|k| k.starts_with(prefix))
            .min()
            .cloned()
        else {
            return Ok(());
        };
        let mut newest = None;
        for (cursor, head) in &mut sources {
            if head.as_ref().is_some_and(|(k, _)| *k == key) {
                newest = head.take().and_then(|(_, v)| v);
                cursor.compact_buffer();
                *head = cursor.next()?;
            }
        }
        if !f(&key, newest.as_deref())? {
            return Ok(());
        }
    }
}

#[derive(Default)]
struct Manifest {
    segments: Vec<u64>,
    /// Siguiente número libre (para segmentos y para documentos).
    next: u64,
}

impl Manifest {
    /// `siguiente seg seg …` y su SHA-256 en la línea de abajo.
    fn encode(&self) -> String {
        let body = std::iter::once(&self.next)
            .chain(&self.segments)
            .map(u64::to_string)
            .collect::<Vec<_>>()
            .join(" ");
        format!(
            "{body}\n{}\n",
            rede_core::auth::hex(&rede_core::auth::sha256(&body))
        )
    }

    fn decode(text: &str) -> io::Result<Manifest> {
        let (body, sum) = text.split_once('\n').ok_or_else(corrupt)?;
        if sum.trim_end() != rede_core::auth::hex(&rede_core::auth::sha256(body)) {
            return Err(corrupt());
        }
        let mut numbers = body.split(' ').map(|n| n.parse().map_err(|_| corrupt()));
        Ok(Manifest {
            next: numbers.next().ok_or_else(corrupt)??,
            segments: numbers.collect::<io::Result<_>>()?,
        })
    }
}

pub struct Db {
    dir: PathBuf,
    mem: BTreeMap<Vec<u8>, Option<Vec<u8>>>,
    mem_bytes: usize,
    segments: Vec<Arc<Segment>>,
    next: u64,
}

impl Db {
    /// Abre o crea. Si algo está roto se borra todo: es solo una caché de lo que hay en disco.
    pub fn open(dir: &Path) -> io::Result<Db> {
        match Self::try_open(dir) {
            Err(e) if matches!(e.kind(), ErrorKind::InvalidData | ErrorKind::NotFound) => {
                fs::remove_dir_all(dir)?;
                Self::try_open(dir)
            }
            opened => opened,
        }
    }

    fn try_open(dir: &Path) -> io::Result<Db> {
        create_home(dir)?;
        let manifest = match fs::read_to_string(dir.join(MANIFEST)) {
            Ok(text) => Manifest::decode(&text)?,
            Err(e) if e.kind() == ErrorKind::NotFound => Manifest::default(),
            Err(e) => return Err(e),
        };
        let segments = manifest
            .segments
            .iter()
            .map(|&n| Segment::open(dir, n).map(Arc::new))
            .collect::<io::Result<Vec<_>>>()?;
        // Restos de un volcado o una compactación a medias.
        let keep: HashSet<PathBuf> = manifest
            .segments
            .iter()
            .map(|&n| Segment::path(dir, n))
            .chain([dir.join(MANIFEST)])
            .collect();
        for entry in fs::read_dir(dir)? {
            let path = entry?.path();
            if !keep.contains(&path) {
                let _ = fs::remove_file(path);
            }
        }
        Ok(Db {
            dir: dir.to_owned(),
            mem: BTreeMap::new(),
            mem_bytes: 0,
            segments,
            next: manifest.next,
        })
    }

    /// Un número que no se ha usado (tras un corte puede repetirse uno que no llegó al disco).
    pub fn number(&mut self) -> u64 {
        self.next += 1;
        self.next
    }

    pub fn put(&mut self, key: Vec<u8>, value: Option<Vec<u8>>) {
        self.mem_bytes += key.len() + value.as_ref().map_or(0, Vec::len) + 64;
        self.mem.insert(key, value);
    }

    /// ¿Toca volcar?
    pub fn full(&self) -> bool {
        self.mem_bytes >= MEM_LIMIT
    }

    /// Lo volcado hasta ahora. Quien busca se queda con esto, y no le afecta lo que venga después.
    pub fn snapshot(&self) -> Vec<Arc<Segment>> {
        self.segments.clone()
    }

    /// Escribe un segmento con lo que `fill` vaya dando, ya en orden.
    fn write(
        &mut self,
        fill: impl FnOnce(&mut dyn FnMut(&[u8], Option<&[u8]>) -> io::Result<()>) -> io::Result<()>,
    ) -> io::Result<Segment> {
        // Sin volver a crear la carpeta: si la han borrado (`index off`), que falle.
        let number = self.number();
        let mut options = OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut out = BufWriter::new(options.open(Segment::path(&self.dir, number))?);
        let mut hasher = Sha256::new();
        fill(&mut |key, value| {
            let mut record = Vec::with_capacity(8 + key.len() + value.map_or(0, <[u8]>::len));
            record.extend((key.len() as u32).to_le_bytes());
            record.extend(value.map_or(TOMBSTONE, |v| v.len() as u32).to_le_bytes());
            record.extend(key);
            record.extend(value.unwrap_or_default());
            hasher.update(&record);
            out.write_all(&record)
        })?;
        out.write_all(&hasher.finalize())?;
        out.into_inner()?.sync_all()?;
        Segment::open(&self.dir, number)
    }

    /// El manifiesto nuevo es lo que hace valer los segmentos: hasta aquí un corte no cambia nada.
    fn commit(&mut self, segments: Vec<Arc<Segment>>) -> io::Result<()> {
        let manifest = Manifest {
            segments: segments.iter().map(|s| s.number).collect(),
            next: self.next,
        };
        write_atomic(&self.dir.join(MANIFEST), manifest.encode().as_bytes())?;
        self.segments = segments;
        Ok(())
    }

    pub fn flush(&mut self) -> io::Result<()> {
        if self.mem.is_empty() {
            return Ok(());
        }
        let mem = std::mem::take(&mut self.mem);
        self.mem_bytes = 0;
        let segment = self.write(|add| mem.iter().try_for_each(|(k, v)| add(k, v.as_deref())))?;
        let mut segments = self.segments.clone();
        segments.push(Arc::new(segment));
        self.commit(segments)
    }

    /// Junta todos los segmentos en uno, sin lápidas y sin lo que `keep` no quiera. `keep` ve las
    /// claves en orden.
    pub fn compact(&mut self, keep: impl FnMut(&[u8], &[u8]) -> bool) -> io::Result<()> {
        self.flush()?;
        self.merge(0, keep)
    }

    /// Si hay demasiados segmentos, junta los más nuevos mientras el siguiente hacia atrás sea de
    /// tamaño parecido, para no reescribir cada vez lo grande. `keep` solo cuenta si entran todos.
    pub fn tier(&mut self, keep: impl FnMut(&[u8], &[u8]) -> bool) -> io::Result<()> {
        let n = self.segments.len();
        if n <= MAX_SEGMENTS {
            return Ok(());
        }
        let mut from = n - 2;
        let mut size = self.segments[from].len + self.segments[n - 1].len;
        while from > 0 && self.segments[from - 1].len <= 2 * size {
            from -= 1;
            size += self.segments[from].len;
        }
        self.merge(from, keep)
    }

    /// Junta los segmentos desde `from`. Si queda alguno más antiguo, se conserva todo, lápidas
    /// incluidas: tapan lo que haya en él.
    fn merge(&mut self, from: usize, mut keep: impl FnMut(&[u8], &[u8]) -> bool) -> io::Result<()> {
        let old = self.segments[from..].to_vec();
        let merged = self.write(|add| {
            walk(&old, b"", |k, v| {
                if from > 0 || v.is_some_and(|v| keep(k, v)) {
                    add(k, v)?;
                }
                Ok(true)
            })
        })?;
        let mut segments = self.segments[..from].to_vec();
        segments.push(Arc::new(merged));
        self.commit(segments)?;
        for segment in old {
            // En Windows falla si alguien lo está leyendo: se borra al volver a abrir.
            let _ = fs::remove_file(Segment::path(&self.dir, segment.number));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all(db: &Db, prefix: &str) -> Vec<(String, String)> {
        let mut out = Vec::new();
        scan(&db.snapshot(), prefix.as_bytes(), |k, v| {
            let text = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
            out.push((text(k), text(v)));
            Ok(true)
        })
        .unwrap();
        out
    }

    fn put(db: &mut Db, key: String, value: Option<&str>) {
        db.put(key.into_bytes(), value.map(|v| v.as_bytes().to_vec()));
    }

    #[test]
    fn lo_nuevo_manda_las_lapidas_borran_y_compactar_no_cambia_nada() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join("i");
        let mut db = Db::open(&dir).unwrap();
        for i in 0..1000 {
            put(&mut db, format!("a{i:04}"), Some("v"));
        }
        put(&mut db, "b".into(), Some("viejo"));
        db.flush().unwrap();
        put(&mut db, "a0500".into(), None);
        put(&mut db, "b".into(), Some("nuevo"));
        db.flush().unwrap();
        let before = all(&db, "a");
        assert_eq!(before.len(), 999);
        assert_eq!(all(&db, "a09").len(), 100);
        assert_eq!(all(&db, "b"), [("b".into(), "nuevo".into())]);
        db.compact(|_, _| true).unwrap();
        assert_eq!(all(&db, "a"), before);
        let db = Db::open(&dir).unwrap();
        assert_eq!((db.segments.len(), all(&db, "a")), (1, before));
    }

    #[test]
    fn un_segmento_roto_vacia_el_indice() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join("i");
        let mut db = Db::open(&dir).unwrap();
        put(&mut db, "a".into(), Some("v"));
        db.flush().unwrap();
        let path = Segment::path(&dir, db.segments[0].number);
        drop(db);
        let good = fs::read(&path).unwrap();
        let mut flipped = good.clone();
        flipped[9] ^= 1;
        for bad in [flipped, good[..good.len() - 1].to_vec(), Vec::new()] {
            fs::write(&path, bad).unwrap();
            let db = Db::open(&dir).unwrap();
            assert!(all(&db, "").is_empty());
            let mut db = db;
            put(&mut db, "a".into(), Some("v"));
            db.flush().unwrap();
            // Los números vuelven a empezar: es el mismo nombre de archivo.
            assert!(path.exists());
        }
    }

    #[test]
    fn un_corte_al_compactar_deja_lo_de_antes() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join("i");
        let mut db = Db::open(&dir).unwrap();
        put(&mut db, "a".into(), Some("1"));
        db.flush().unwrap();
        put(&mut db, "b".into(), Some("2"));
        db.flush().unwrap();
        drop(db);
        // El segmento juntado a medio escribir, sin manifiesto que lo nombre.
        let half = Segment::path(&dir, 99);
        fs::write(&half, b"a medias").unwrap();
        fs::write(dir.join("manifest.tmp.1"), b"x").unwrap();
        let db = Db::open(&dir).unwrap();
        assert_eq!(all(&db, "").len(), 2);
        assert!(!half.exists() && !dir.join("manifest.tmp.1").exists());
    }

    #[test]
    fn juntar_los_recientes_no_reescribe_lo_grande_y_conserva_las_lapidas() {
        let t = tempfile::tempdir().unwrap();
        let mut db = Db::open(&t.path().join("i")).unwrap();
        for i in 0..5000 {
            put(&mut db, format!("a{i:04}"), Some("v"));
        }
        db.flush().unwrap();
        let big = db.segments[0].number;
        put(&mut db, "a0000".into(), None);
        db.flush().unwrap();
        for i in 0..40 {
            put(&mut db, format!("b{i:02}"), Some("v"));
            db.flush().unwrap();
            db.tier(|_, _| true).unwrap();
            assert!(db.segments.len() <= MAX_SEGMENTS);
        }
        assert_eq!(db.segments[0].number, big);
        assert_eq!((all(&db, "a").len(), all(&db, "b").len()), (4999, 40));
    }

    #[cfg(unix)]
    #[test]
    fn solo_lo_lee_su_dueno() {
        use std::os::unix::fs::PermissionsExt;
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join("i");
        let mut db = Db::open(&dir).unwrap();
        put(&mut db, "a".into(), Some("v"));
        db.flush().unwrap();
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&dir), 0o700);
        for entry in fs::read_dir(&dir).unwrap() {
            assert_eq!(mode(&entry.unwrap().path()), 0o600);
        }
    }
}
