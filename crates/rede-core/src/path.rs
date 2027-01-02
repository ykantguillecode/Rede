//! Convierte una ruta que llega de fuera en un archivo que está permitido leer.

use crate::tr;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, ErrorKind};
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
#[cfg(windows)]
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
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
        // En Windows ciertos nombres significan otra cosa; en Linux `10:30.txt` es un archivo normal.
        && (!cfg!(windows) || rel.split('/').all(win_part_ok))
}

/// ¿Es este trozo de ruta un nombre normal en Windows? Se compila siempre para poder probarlo en Linux.
pub(crate) fn win_part_ok(part: &str) -> bool {
    // `:` abre flujos alternativos (`f.txt:s`) y rutas de unidad (`C:x`), que sustituyen la ruta entera.
    if part.contains(['<', '>', ':', '"', '|', '?', '*', '\\'])
        || part.chars().any(char::is_control)
    {
        return false;
    }
    // Windows quita en silencio los puntos y espacios del final: `f.txt.` abre `f.txt`.
    if part.ends_with('.') || part.ends_with(' ') {
        return false;
    }
    // Nombres de dispositivo, con o sin extensión: `NUL.txt` sigue siendo NUL.
    let stem = part
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end()
        .to_uppercase();
    let numbered = |prefix: &str| {
        stem.strip_prefix(prefix).is_some_and(|n| {
            let mut c = n.chars();
            matches!(
                (c.next(), c.next()),
                (Some('0'..='9' | '¹' | '²' | '³'), None)
            )
        })
    };
    !(matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || numbered("COM")
        || numbered("LPT"))
}

/// En Windows, "oculto" es un atributo, y hay reparse points (OneDrive...) que no son symlinks.
/// Se tratan como los archivos que empiezan por punto: no se comparten.
pub fn hidden_or_link(meta: &Metadata) -> bool {
    #[cfg(windows)]
    {
        const HIDDEN: u32 = 0x2;
        const SYSTEM: u32 = 0x4;
        const REPARSE_POINT: u32 = 0x400;
        meta.file_attributes() & (HIDDEN | SYSTEM | REPARSE_POINT) != 0
    }
    #[cfg(not(windows))]
    {
        let _ = meta;
        false
    }
}

// Privada a propósito: fuera se usa safe_open, para que nadie valide una ruta y la abra después.
fn walk(root: &Path, rel: &str) -> io::Result<(PathBuf, Metadata)> {
    // Antes de tocar el disco, para no revelar qué existe.
    if !rel_ok(rel) {
        return Err(denied(&tr!(
            "path is empty, absolute, contains `..`, is hidden or too long",
            "ruta vacía, absoluta, con `..`, oculta o demasiado larga"
        )));
    }
    if fs::canonicalize(root)? != root {
        return Err(denied(&tr!(
            "the shared folder is now a different one",
            "la carpeta compartida ahora es otra"
        )));
    }
    let mut path = root.to_path_buf();
    let parts: Vec<&str> = rel.split('/').collect();
    let mut meta = None;
    for (i, part) in parts.iter().enumerate() {
        path.push(part);
        let m = fs::symlink_metadata(&path)?;
        let last = i + 1 == parts.len();
        // is_file antes de abrir: abrir un FIFO para leer se queda colgado para siempre.
        if (last && !m.is_file()) || (!last && !m.is_dir()) || hidden_or_link(&m) {
            return Err(denied(&tr!(
                "symlink or file type not allowed",
                "symlink o tipo de archivo no permitido"
            )));
        }
        meta = Some(m);
    }
    // Mayúsculas distintas o nombres cortos 8.3 (`SSH~1` por `.ssh`) llegarían a otro nombre.
    #[cfg(windows)]
    if fs::canonicalize(&path)? != path {
        return Err(denied(&tr!(
            "that is not the file's real name",
            "ese nombre no es el real del archivo"
        )));
    }
    Ok((path, meta.expect("split siempre da al menos un trozo")))
}

/// La versión para escribir de `safe_open`, con sus mismos rechazos: devuelve el destino real de
/// `rel` y crea las carpetas que falten. No crea el archivo: quien escribe lo hace en un temporal
/// y lo renombra, así un enlace puesto después se sustituye y no se sigue.
pub fn safe_create(root: &Path, rel: &str) -> io::Result<PathBuf> {
    let not_allowed = || {
        denied(&tr!(
            "symlink or file type not allowed",
            "symlink o tipo de archivo no permitido"
        ))
    };
    if !rel_ok(rel) || fs::canonicalize(root)? != root {
        return Err(not_allowed());
    }
    let mut path = root.to_path_buf();
    let mut parts = rel.split('/').peekable();
    while let Some(part) = parts.next() {
        path.push(part);
        let last = parts.peek().is_none();
        let meta = match fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(e) if e.kind() == ErrorKind::NotFound && last => break,
            Err(e) if e.kind() == ErrorKind::NotFound => {
                match fs::create_dir(&path) {
                    Err(e) if e.kind() != ErrorKind::AlreadyExists => return Err(e),
                    _ => {}
                }
                fs::symlink_metadata(&path)?
            }
            Err(e) => return Err(e),
        };
        if (last && !meta.is_file()) || (!last && !meta.is_dir()) || hidden_or_link(&meta) {
            return Err(not_allowed());
        }
        #[cfg(windows)]
        if fs::canonicalize(&path)? != path {
            return Err(not_allowed());
        }
    }
    Ok(path)
}

/// Valida y abre. Devuelve el archivo ya abierto para no volver a resolver la ruta después.
#[cfg(unix)]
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
        return Err(denied(&tr!(
            "the file changed while being opened",
            "el archivo cambió mientras se abría"
        )));
    }
    Ok((file, after))
}

/// Valida y abre. Devuelve el archivo ya abierto para no volver a resolver la ruta después.
#[cfg(windows)]
pub fn safe_open(root: &Path, rel: &str) -> io::Result<(File, Metadata)> {
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    let (path, _) = walk(root, rel)?;
    // shortcut: std no da el identificador de archivo en Windows estable, así que un cambio entre la
    // comprobación y la apertura no se detecta; usar GetFinalPathNameByHandleW si hace falta.
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    let after = file.metadata()?;
    if !after.is_file() || hidden_or_link(&after) {
        return Err(denied(&tr!(
            "the file changed while being opened",
            "el archivo cambió mientras se abría"
        )));
    }
    Ok((file, after))
}

#[cfg(all(test, unix))]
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
    fn safe_create_rechaza_lo_mismo_que_safe_open() {
        let (t, root) = root();
        let outside = t.path().canonicalize().unwrap().join("fuera");
        fs::create_dir(&outside).unwrap();
        symlink(&outside, root.join("dir-fuera")).unwrap();
        symlink(outside.join("x"), root.join("link")).unwrap();
        fs::create_dir(root.join("dir")).unwrap();
        for rel in [
            "",
            "/etc/x",
            "../x",
            "a/../../x",
            ".x",
            "a/.x",
            "a\\b",
            "dir-fuera/x",
            "link",
            "dir",
        ] {
            assert!(safe_create(&root, rel).is_err(), "{rel:?}");
        }
        assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
        let new = safe_create(&root, "a/b/c.txt").unwrap();
        assert!(new == root.join("a/b/c.txt") && root.join("a/b").is_dir() && !new.exists());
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

/// Reglas que solo dependen del texto: se prueban también en Linux.
#[cfg(test)]
mod windows_names {
    use super::win_part_ok;

    #[test]
    fn nombres_que_windows_interpreta_se_rechazan() {
        for bad in [
            "CON", "con", "nul.txt", "Aux.c", "COM1", "lpt9.log", "COM¹", "a:b", "f.txt:s", "C:x",
            "f.", "f ", "x<y", "x|y", "x?y", "x*y", "x\"y", "a\u{1}b", "CONIN$",
        ] {
            assert!(!win_part_ok(bad), "{bad:?}");
        }
        for ok in [
            "canción.mp3",
            "console.txt",
            "com",
            "COM10",
            "a.b.c",
            "~notas",
            "Año 2024",
        ] {
            assert!(win_part_ok(ok), "{ok:?}");
        }
    }
}

/// Solo se pueden ejecutar en un Windows de verdad.
#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;
    use std::os::windows::fs::OpenOptionsExt;

    fn root() -> (tempfile::TempDir, PathBuf) {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().canonicalize().unwrap().join("share");
        fs::create_dir(&root).unwrap();
        (t, root)
    }

    #[test]
    fn rechaza_ocultos_mayusculas_flujos_y_junctions() {
        let (t, root) = root();
        fs::write(root.join("foto.txt"), "x").unwrap();
        OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .attributes(0x2)
            .open(root.join("oculto.txt"))
            .unwrap();
        for rel in ["FOTO.TXT", "oculto.txt", "foto.txt:s", "foto.txt."] {
            assert!(safe_open(&root, rel).is_err(), "{rel}");
        }
        let outside = t.path().canonicalize().unwrap().join("fuera");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("secreto"), "x").unwrap();
        // `mklink /J` no necesita permisos de administrador.
        let ok = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(
                root.join("enlace")
                    .to_str()
                    .unwrap()
                    .trim_start_matches(r"\\?\"),
            )
            .arg(outside.to_str().unwrap().trim_start_matches(r"\\?\"))
            .status()
            .unwrap();
        assert!(ok.success());
        assert!(safe_open(&root, "enlace/secreto").is_err());
        assert!(safe_open(&root, "foto.txt").is_ok());
    }
}
