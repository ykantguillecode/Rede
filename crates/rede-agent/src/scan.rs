//! Recorre las carpetas compartidas y hace la lista de archivos.

use rede_core::path::rel_ok;
use rede_core::protocol::{FileEntry, Shares};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use walkdir::WalkDir;

// shortcut: tope fijo de archivos por equipo, paginar el índice si alguien lo alcanza.
const MAX_FILES: usize = 100_000;
// Por debajo de los 32 MiB que acepta el hub por latido, o contestaría 413 para siempre.
const MAX_BYTES: usize = 30 << 20;

/// Lo que ocupa una ruta ya en el JSON: comillas y caracteres de control se escapan y crecen.
fn json_len(path: &str) -> usize {
    serde_json::to_string(path).map_or(usize::MAX / 2, |s| s.len())
}

/// Huella del índice. Estable: los mapas están ordenados y las listas también.
pub fn index_hash(shares: &Shares) -> String {
    let json = serde_json::to_vec(shares).expect("un índice siempre se puede serializar");
    format!("{:x}", Sha256::digest(json))
}

pub fn scan(shares: &BTreeMap<String, PathBuf>) -> Shares {
    let mut out = Shares::new();
    let mut total = 0;
    let mut bytes = 0;
    for (name, root) in shares {
        if root.canonicalize().ok().as_ref() != Some(root) {
            eprintln!(
                "aviso: {name}: {} no existe o ahora es otra cosa",
                root.display()
            );
            continue;
        }
        let mut files = Vec::new();
        let walk = WalkDir::new(root)
            .follow_links(false)
            .follow_root_links(false)
            .into_iter()
            .filter_entry(|e| {
                e.depth() == 0 || !e.file_name().as_encoded_bytes().starts_with(b".")
            });
        for entry in walk {
            let entry = match entry {
                Ok(e) => e,
                Err(e) => {
                    eprintln!("aviso: {e}");
                    continue;
                }
            };
            if !entry.file_type().is_file() {
                continue;
            }
            let Some(rel) = entry
                .path()
                .strip_prefix(root)
                .ok()
                .and_then(|p| p.to_str())
            else {
                continue;
            };
            let (true, Ok(meta)) = (rel_ok(rel), entry.metadata()) else {
                continue;
            };
            // 80: lo que ocupan en el JSON las claves, el tamaño y la fecha de una entrada.
            bytes += json_len(rel) + 80;
            if total == MAX_FILES || bytes > MAX_BYTES {
                eprintln!("aviso: hay demasiados archivos, el resto no se lista");
                break;
            }
            total += 1;
            files.push(FileEntry {
                path: rel.to_owned(),
                size: meta.len(),
                mtime: meta.mtime(),
            });
        }
        files.sort_by(|a, b| a.path.cmp(&b.path));
        out.insert(name.clone(), files);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::{CString, OsStr};
    use std::fs;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn lista_solo_lo_que_se_puede_servir() {
        let t = tempfile::tempdir().unwrap();
        let base = t.path().canonicalize().unwrap();
        let root = base.join("share");
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::create_dir_all(root.join("cerrada")).unwrap();
        fs::create_dir(base.join("fuera")).unwrap();
        fs::write(base.join("fuera/secreto"), "x").unwrap();
        for f in [
            "a.txt",
            "sub/canción.mp3",
            ".env",
            ".git/config",
            "con\\barra",
            "cerrada/x",
        ] {
            fs::write(root.join(f), "hola").unwrap();
        }
        fs::write(root.join(OsStr::from_bytes(b"mal\xff")), "x").ok();
        symlink(base.join("fuera/secreto"), root.join("link")).unwrap();
        symlink(base.join("fuera"), root.join("linkdir")).unwrap();
        let fifo = CString::new(root.join("tubo").to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        let closed = root.join("cerrada");
        fs::set_permissions(&closed, fs::Permissions::from_mode(0o000)).unwrap();

        let got = scan(&BTreeMap::from([("s".into(), root)]));
        fs::set_permissions(&closed, fs::Permissions::from_mode(0o700)).unwrap();
        let paths: Vec<_> = got["s"].iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, ["a.txt", "sub/canción.mp3"]);
        assert_eq!(got["s"][0].size, 4);
    }

    #[test]
    fn la_huella_cambia_con_el_indice() {
        let file = |mtime| FileEntry {
            path: "a.txt".into(),
            size: 4,
            mtime,
        };
        let index = |mtime| Shares::from([("s".into(), vec![file(mtime)])]);
        assert_eq!(index_hash(&index(1)), index_hash(&index(1)));
        assert_ne!(index_hash(&index(1)), index_hash(&index(2)));
        assert_eq!(index_hash(&index(1)).len(), 64);
    }

    #[test]
    fn el_tamano_cuenta_los_escapes() {
        assert_eq!(json_len("ab"), 4);
        assert_eq!(json_len("a\u{1}\""), 11);
    }

    #[test]
    fn raiz_inexistente_o_symlink() {
        let t = tempfile::tempdir().unwrap();
        let base = t.path().canonicalize().unwrap();
        symlink(&base, base.join("atajo")).unwrap();
        let shares = BTreeMap::from([
            ("no".into(), base.join("no-existe")),
            ("link".into(), base.join("atajo")),
        ]);
        assert!(scan(&shares).is_empty());
    }
}
