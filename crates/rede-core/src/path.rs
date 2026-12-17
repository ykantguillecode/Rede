//! Convierte una ruta que llega de fuera en un archivo que está permitido leer.

use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, ErrorKind};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

fn denied(why: &str) -> io::Error {
    io::Error::new(ErrorKind::PermissionDenied, why)
}

/// Comprobaciones sobre el texto de una ruta relativa, sin tocar el disco.
/// El escáner usa la misma función, así el índice no lista nada que luego se negaría a servir.
pub fn rel_ok(rel: &str) -> bool {
    rel.len() <= 4096
        && !rel.contains(['\0', '\\'])
        // A mano: Path::components() se come `a//b` y `a/./b`, que queremos rechazar.
        && !rel.split('/').any(|p| p.is_empty() || p.starts_with('.'))
}

// Privada a propósito: fuera se usa safe_open, para que nadie valide una ruta y la abra después.
fn walk(root: &Path, rel: &str) -> io::Result<(PathBuf, Metadata)> {
    // Antes de tocar el disco, para no revelar qué existe.
    if !rel_ok(rel) {
        return Err(denied(
            "ruta vacía, absoluta, con `..`, oculta o demasiado larga",
        ));
    }
    if fs::canonicalize(root)? != root {
        return Err(denied("la carpeta compartida ahora es otra"));
    }
    let mut path = root.to_path_buf();
    let parts: Vec<&str> = rel.split('/').collect();
    let mut meta = None;
    for (i, part) in parts.iter().enumerate() {
        path.push(part);
        let m = fs::symlink_metadata(&path)?;
        let last = i + 1 == parts.len();
        // is_file antes de abrir: abrir un FIFO para leer se queda colgado para siempre.
        if (last && !m.is_file()) || (!last && !m.is_dir()) {
            return Err(denied("symlink o tipo de archivo no permitido"));
        }
        meta = Some(m);
    }
    Ok((path, meta.expect("split siempre da al menos un trozo")))
}

/// Valida y abre. Devuelve el archivo ya abierto para no volver a resolver la ruta después.
pub fn safe_open(root: &Path, rel: &str) -> io::Result<(File, Metadata)> {
    let (path, before) = walk(root, rel)?;
    // shortcut: no detecta una carpeta intermedia cambiada por un symlink entre el lstat y el open,
    // pasar a openat si otros usuarios pueden escribir en la carpeta compartida.
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let after = file.metadata()?;
    if !after.is_file() || (after.dev(), after.ino()) != (before.dev(), before.ino()) {
        return Err(denied("el archivo cambió mientras se abría"));
    }
    Ok((file, after))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::os::unix::fs::symlink;

    fn root() -> (tempfile::TempDir, PathBuf) {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().canonicalize().unwrap().join("share");
        fs::create_dir(&root).unwrap();
        (t, root)
    }

    fn kind(root: &Path, rel: &str) -> ErrorKind {
        safe_open(root, rel).unwrap_err().kind()
    }

    #[test]
    fn rechaza_rutas_peligrosas() {
        let (_t, root) = root();
        fs::create_dir_all(root.join("a")).unwrap();
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::create_dir_all(root.join("dir")).unwrap();
        for f in ["b", "a/b", ".hidden", ".git/config", "dir/.env"] {
            fs::write(root.join(f), "x").unwrap();
        }
        for rel in [
            "",
            "/etc/passwd",
            "a/../b",
            "..",
            "../share/b",
            "./b",
            "a/./b",
            "a//b",
            "a/",
            "a\0b",
            "a\\b",
            ".hidden",
            ".git/config",
            "dir/.env",
            "a",
        ] {
            assert_eq!(kind(&root, rel), ErrorKind::PermissionDenied, "{rel:?}");
        }
    }

    #[test]
    fn rechaza_symlinks_dentro_y_fuera() {
        let (t, root) = root();
        let outside = t.path().canonicalize().unwrap().join("fuera");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("secreto"), "x").unwrap();
        fs::create_dir(root.join("real")).unwrap();
        fs::write(root.join("real/f"), "x").unwrap();
        symlink(outside.join("secreto"), root.join("link-fuera")).unwrap();
        symlink(root.join("real/f"), root.join("link-dentro")).unwrap();
        symlink(&outside, root.join("dir-fuera")).unwrap();
        symlink(root.join("real"), root.join("dir-dentro")).unwrap();
        for rel in [
            "link-fuera",
            "link-dentro",
            "dir-fuera/secreto",
            "dir-dentro/f",
        ] {
            assert_eq!(kind(&root, rel), ErrorKind::PermissionDenied, "{rel}");
        }
    }

    #[test]
    fn rechaza_raiz_cambiada_por_symlink() {
        let (t, root) = root();
        let other = t.path().canonicalize().unwrap().join("otra");
        fs::create_dir(&other).unwrap();
        fs::write(other.join("f"), "x").unwrap();
        fs::remove_dir(&root).unwrap();
        symlink(&other, &root).unwrap();
        assert_eq!(kind(&root, "f"), ErrorKind::PermissionDenied);
    }

    #[test]
    fn rechaza_fifo_sin_colgarse() {
        let (_t, root) = root();
        let c = std::ffi::CString::new(root.join("tubo").to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        assert_eq!(kind(&root, "tubo"), ErrorKind::PermissionDenied);
    }

    #[test]
    fn rechaza_rutas_enormes() {
        let (_t, root) = root();
        assert_eq!(kind(&root, &"a".repeat(5000)), ErrorKind::PermissionDenied);
    }

    #[test]
    fn inexistente_es_not_found() {
        let (_t, root) = root();
        assert_eq!(kind(&root, "nada.txt"), ErrorKind::NotFound);
    }

    #[test]
    fn acepta_nombres_normales() {
        let (_t, root) = root();
        fs::create_dir_all(root.join("Fotos/año 2024")).unwrap();
        for rel in [
            "canción.mp3",
            "Fotos/año 2024/ñ~á.jpg",
            "~notas.txt",
            "a..b.txt",
            "cancio\u{301}n-nfd.mp3",
        ] {
            fs::write(root.join(rel), rel).unwrap();
            let mut got = String::new();
            safe_open(&root, rel)
                .unwrap()
                .0
                .read_to_string(&mut got)
                .unwrap();
            assert_eq!(got, rel);
        }
    }
}
