//! Búsqueda en el contenido de lo compartido: palabras por documento en un LSM propio y TF-IDF.
//! Cada equipo indexa lo suyo; el hub solo reparte la consulta y junta las respuestas.

pub mod extract;
mod lsm;

use lsm::{Db, Segment};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{self, ErrorKind};
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use rede_core::text::{MAX_HITS, score};

/// Lo volcado al índice hasta un momento: sobre esto se busca sin parar a quien indexa.
#[derive(Clone, Default)]
pub struct Snapshot(Vec<Arc<Segment>>);

/// Un documento indexado.
#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    pub size: u64,
    pub mtime: i64,
    doc: u64,
    /// Palabras que tiene.
    len: u32,
}

impl Entry {
    fn encode(&self) -> Vec<u8> {
        [
            &self.doc.to_le_bytes()[..],
            &self.size.to_le_bytes(),
            &self.mtime.to_le_bytes(),
            &self.len.to_le_bytes(),
        ]
        .concat()
    }

    fn decode(v: &[u8]) -> Option<Entry> {
        let u64_at = |i| Some(u64::from_le_bytes(v.get(i..i + 8)?.try_into().ok()?));
        Some(Entry {
            doc: u64_at(0)?,
            size: u64_at(8)?,
            mtime: u64_at(16)? as i64,
            len: u32::from_le_bytes(v.get(24..28)?.try_into().ok()?),
        })
    }
}

/// `f\0carpeta\0ruta`: la carpeta es su ruta en disco, no el nombre con el que se comparte.
fn file_key(root: &str, rel: &str) -> Vec<u8> {
    format!("f\0{root}\0{rel}").into_bytes()
}

fn split_key(key: &[u8]) -> Option<(&str, &str)> {
    std::str::from_utf8(key.get(2..)?).ok()?.split_once('\0')
}

/// El índice, para quien lo escribe.
pub struct Index(Db);

impl Index {
    pub fn open(dir: &Path) -> io::Result<Index> {
        Db::open(dir).map(Index)
    }

    /// Lo que hay indexado: (carpeta, ruta).
    pub fn known(&self) -> io::Result<BTreeMap<(String, String), Entry>> {
        let mut known = BTreeMap::new();
        lsm::scan(&self.0.snapshot(), b"f\0", |key, value| {
            if let (Some((root, rel)), Some(entry)) = (split_key(key), Entry::decode(value)) {
                known.insert((root.to_owned(), rel.to_owned()), entry);
            }
            Ok(true)
        })?;
        Ok(known)
    }

    /// Apunta (o sustituye) un documento. `true`: se ha volcado a disco.
    pub fn add(
        &mut self,
        root: &str,
        rel: &str,
        size: u64,
        mtime: i64,
        words: &extract::Words,
    ) -> io::Result<bool> {
        // Un número nuevo cada vez: las palabras de la versión anterior quedan huérfanas y se van
        // al compactar.
        let doc = self.0.number();
        let entry = Entry {
            size,
            mtime,
            doc,
            len: words.total,
        };
        self.0.put(file_key(root, rel), Some(entry.encode()));
        for (word, count) in &words.counts {
            let mut key = format!("p\0{word}\0").into_bytes();
            key.extend(doc.to_be_bytes());
            self.0.put(key, Some(count.to_le_bytes().to_vec()));
        }
        let full = self.0.full();
        if full {
            self.0.flush()?;
            self.merge(false)?;
        }
        Ok(full)
    }

    pub fn remove(&mut self, root: &str, rel: &str) {
        self.0.put(file_key(root, rel), None);
    }

    pub fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }

    /// Vuelca y, si hay demasiados segmentos, junta los recientes. Con `purge` los junta todos,
    /// quitando del disco lo borrado.
    pub fn tidy(&mut self, purge: bool) -> io::Result<()> {
        self.0.flush()?;
        self.merge(purge)
    }

    fn merge(&mut self, all: bool) -> io::Result<()> {
        let mut live = HashSet::new();
        // Las claves vienen en orden: todas las `f` antes que las `p`.
        let keep = |key: &[u8], value: &[u8]| match key.first() {
            Some(b'f') => Entry::decode(value).is_some_and(|e| live.insert(e.doc)),
            _ => doc_of(key).is_some_and(|doc| live.contains(&doc)),
        };
        if all {
            self.0.compact(keep)
        } else {
            self.0.tier(keep)
        }
    }

    pub fn snapshot(&self) -> Snapshot {
        Snapshot(self.0.snapshot())
    }
}

fn doc_of(key: &[u8]) -> Option<u64> {
    let tail = key.get(key.len().checked_sub(8)?..)?;
    Some(u64::from_be_bytes(tail.try_into().ok()?))
}

#[derive(Debug, PartialEq)]
pub struct Hit {
    pub root: String,
    pub rel: String,
    pub size: u64,
    pub mtime: i64,
    pub len: u32,
    /// Veces que sale cada término.
    pub tf: Vec<u32>,
}

#[derive(Debug, Default)]
pub struct Found {
    /// Documentos en los que se ha mirado.
    pub docs: u64,
    /// En cuántos sale cada término.
    pub df: Vec<u64>,
    /// Los mejores, el primero el mejor.
    pub hits: Vec<Hit>,
}

/// Busca `terms` en las carpetas que `allowed` admita (las compartidas ahora mismo).
pub fn search(
    snapshot: &Snapshot,
    terms: &[String],
    allowed: impl Fn(&str) -> bool,
    deadline: Instant,
) -> io::Result<Found> {
    let mut seen = 0u32;
    let mut in_time = move || {
        seen = seen.wrapping_add(1);
        if seen.is_multiple_of(1024) && Instant::now() > deadline {
            return Err(io::Error::from(ErrorKind::TimedOut));
        }
        Ok(true)
    };
    let mut live: HashMap<u64, (Vec<u8>, Entry)> = HashMap::new();
    lsm::scan(&snapshot.0, b"f\0", |key, value| {
        if let (Some((root, _)), Some(entry)) = (split_key(key), Entry::decode(value))
            && entry.len > 0
            && allowed(root)
        {
            live.insert(entry.doc, (key.to_vec(), entry));
        }
        in_time()
    })?;
    let mut df = vec![0; terms.len()];
    let mut matches: HashMap<u64, Vec<u32>> = HashMap::new();
    for (i, term) in terms.iter().enumerate() {
        let prefix = format!("p\0{term}\0");
        lsm::scan(&snapshot.0, prefix.as_bytes(), |key, value| {
            if let (Some(doc), Ok(count)) = (doc_of(key), value.try_into())
                && live.contains_key(&doc)
            {
                df[i] += 1;
                matches.entry(doc).or_insert_with(|| vec![0; terms.len()])[i] =
                    u32::from_le_bytes(count);
            }
            in_time()
        })?;
    }
    let docs = live.len() as u64;
    let mut ranked: Vec<(f64, u64, Vec<u32>)> = matches
        .into_iter()
        .map(|(doc, tf)| (score(&tf, live[&doc].1.len, docs, &df), doc, tf))
        .collect();
    ranked.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
    let hits = ranked
        .into_iter()
        .take(MAX_HITS)
        .filter_map(|(_, doc, tf)| {
            let (key, entry) = live.get(&doc)?;
            let (root, rel) = split_key(key)?;
            Some(Hit {
                root: root.to_owned(),
                rel: rel.to_owned(),
                size: entry.size,
                mtime: entry.mtime,
                len: entry.len,
                tf,
            })
        })
        .collect();
    Ok(Found { docs, df, hits })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn words(text: &str) -> extract::Words {
        let mut words = extract::Words::default();
        words.feed(text.as_bytes());
        words.finish();
        words
    }

    fn find(index: &Index, query: &str) -> Vec<String> {
        let terms = rede_core::text::terms(query);
        let deadline = Instant::now() + Duration::from_secs(2);
        let found = search(&index.snapshot(), &terms, |root| root != "/no", deadline).unwrap();
        found.hits.into_iter().map(|h| h.rel).collect()
    }

    #[test]
    fn miles_de_documentos_en_segmentos_grandes() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join("i");
        let mut index = Index::open(&dir).unwrap();
        for i in 0..5000 {
            let text = format!("comun palabra{i}");
            index
                .add("/d", &format!("{i}.txt"), 1, 1, &words(&text))
                .unwrap();
        }
        index.flush().unwrap();
        let big = std::fs::read_dir(&dir)
            .unwrap()
            .any(|e| e.unwrap().metadata().unwrap().len() > 64 << 10);
        assert!(big);
        let index = Index::open(&dir).unwrap();
        assert_eq!(index.known().unwrap().len(), 5000);
        assert_eq!(find(&index, "palabra4321"), ["4321.txt"]);
        assert_eq!(find(&index, "comun").len(), MAX_HITS);
    }

    #[test]
    fn ordena_sustituye_borra_y_purga() {
        let t = tempfile::tempdir().unwrap();
        let mut index = Index::open(&t.path().join("i")).unwrap();
        let add = |index: &mut Index, root, rel, text| {
            index.add(root, rel, 1, 1, &words(text)).unwrap();
        };
        add(
            &mut index,
            "/d",
            "poco",
            "la canción y mucho más texto de relleno",
        );
        add(&mut index, "/d", "mucho", "Cancio\u{301}n canción");
        add(&mut index, "/d", "otro", "nada que ver");
        add(&mut index, "/no", "prohibido", "canción");
        index.flush().unwrap();
        assert_eq!(find(&index, "CANCION"), ["mucho", "poco"]);
        add(&mut index, "/d", "mucho", "ahora habla de gatos");
        index.remove("/d", "poco");
        index.tidy(true).unwrap();
        assert!(find(&index, "cancion").is_empty());
        assert_eq!(find(&index, "gatos"), ["mucho"]);
        assert_eq!(index.known().unwrap().len(), 3);
        // Purgado de verdad: la palabra ya no está en el disco salvo por el documento de fuera.
        let mut left = 0;
        lsm::scan(&index.snapshot().0, "p\0cancion\0".as_bytes(), |_, _| {
            left += 1;
            Ok(true)
        })
        .unwrap();
        assert_eq!(left, 1);
    }
}
