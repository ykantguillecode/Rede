//! Lo que hace falta para escribir un archivo que llega de otro equipo: un nombre inofensivo,
//! saber si cabe y colocarlo sin pisar nada.

use crate::path::win_part_ok;
use crate::protocol::transfer_id_ok;
use std::fs::{self, OpenOptions};
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

/// El nombre más largo que admiten ext4, APFS y NTFS, con margen para el sufijo « (999)».
const MAX_NAME: usize = 240;

/// Un nombre ajeno convertido en uno que se puede crear en cualquier sistema: sin rutas, sin
/// punto inicial (nada oculto), sin caracteres de control ni marcas que lo lean al revés.
pub fn clean_name(name: &str) -> String {
    let kept: String = name
        .chars()
        .filter(|c| {
            !c.is_control()
                && !"/\\:<>\"|?*".contains(*c)
                && !matches!(c, '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
        .collect();
    let trimmed = kept
        .trim_start_matches(['.', ' '])
        .trim_end_matches(['.', ' ']);
    let mut out = if win_part_ok(trimmed) {
        trimmed.to_owned()
    } else {
        format!("_{trimmed}") // nombre de dispositivo de Windows (CON, NUL.txt...)
    };
    if out.len() > MAX_NAME {
        let (stem, ext) = split_ext(&out);
        let ext = if ext.len() <= 32 { ext } else { "" };
        let mut end = MAX_NAME - ext.len();
        while !stem.is_char_boundary(end.min(stem.len())) {
            end -= 1;
        }
        out = format!("{}{ext}", &stem[..end.min(stem.len())]);
        out.truncate(out.trim_end_matches(['.', ' ']).len());
    }
    if out.is_empty() { "file".into() } else { out }
}

/// El nombre número `n` que prueba `place`: «name», «name (2)», «name (3)»...
pub fn numbered(name: &str, n: u32) -> String {
    let (stem, ext) = split_ext(name);
    match n {
        1 => name.to_owned(),
        _ => format!("{stem} ({n}){ext}"),
    }
}

/// Un temporal de un envío reanudable: (identificador, lo que va detrás del punto). `part`,
/// `json` o `json.tmp.*`; cualquier otro nombre no es nuestro.
pub fn transfer_temp(name: &str) -> Option<(&str, &str)> {
    let (id, ext) = name.strip_prefix(".rede-")?.split_once('.')?;
    let ours = ext == "part" || ext == "json" || ext.starts_with("json.tmp.");
    (ours && transfer_id_ok(id)).then_some((id, ext))
}

/// Borra los envíos a medias de una carpeta que deja de ser la de entrada.
pub fn forget_transfers(dir: &Path) {
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        if entry.file_name().to_str().and_then(transfer_temp).is_some() {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// `foto.jpg` -> (`foto`, `.jpg`).
fn split_ext(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(i) if i > 0 => name.split_at(i),
        _ => (name, ""),
    }
}

/// Marca el archivo como "venido de fuera", como hace un navegador: Windows y macOS avisan antes
/// de abrir un programa que la lleve. Si el disco no admite marcas, se queda sin ella.
pub fn mark_downloaded(path: &Path) {
    if cfg!(windows) {
        let mut stream = path.as_os_str().to_owned();
        stream.push(":Zone.Identifier");
        let _ = std::fs::write(stream, "[ZoneTransfer]\r\nZoneId=3\r\n");
    } else if cfg!(target_os = "macos") {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let _ = std::process::Command::new("/usr/bin/xattr")
            .args(["-w", "com.apple.quarantine", &format!("0083;{now:x};Rede;")])
            .arg(path)
            .status();
    }
}

/// Mueve `part` a `dir/name` sin pisar nada: si ya existe prueba «name (2)», «name (3)»...
/// El nombre se reserva creándolo (`create_new` falla si hay algo, aunque sea un symlink o el
/// mismo nombre escrito con otra forma Unicode) y el `rename` solo sustituye esa reserva.
pub fn place(part: &Path, dir: &Path, name: &str) -> io::Result<PathBuf> {
    for n in 1..1000 {
        let target = dir.join(numbered(name, n));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&target)
        {
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
        return match fs::rename(part, &target) {
            Ok(()) => Ok(target),
            Err(e) => {
                let _ = fs::remove_file(&target);
                Err(e)
            }
        };
    }
    Err(io::Error::new(
        ErrorKind::AlreadyExists,
        "too many files with that name",
    ))
}

/// Bytes libres para este usuario en el disco de `dir`.
#[cfg(unix)]
pub fn free_space(dir: &Path) -> io::Result<u64> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(dir.as_os_str().as_bytes())?;
    // SAFETY: `path` termina en NUL y `stat` es una estructura de enteros que statvfs rellena.
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(path.as_ptr(), &mut stat) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // Los tipos cambian según el sistema.
    #[allow(clippy::unnecessary_cast)]
    Ok((stat.f_bavail as u64).saturating_mul(stat.f_frsize as u64))
}

#[cfg(windows)]
pub fn free_space(dir: &Path) -> io::Result<u64> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let wide: Vec<u16> = dir.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut free = 0u64;
    // SAFETY: `wide` termina en NUL; los punteros que no interesan pueden ser nulos.
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut free,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(free)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn los_nombres_ajenos_quedan_inofensivos() {
        for (given, want) in [
            ("../../x", "x"),
            (".bashrc", "bashrc"),
            ("CON.txt", "_CON.txt"),
            ("nul", "_nul"),
            ("f.txt. ", "f.txt"),
            ("a:b|c?.txt", "abc.txt"),
            ("foto\u{202e}gpj.exe", "fotogpj.exe"),
            ("a\n\0b", "ab"),
            ("..", "file"),
            ("cancio\u{301}n.mp3", "cancio\u{301}n.mp3"),
        ] {
            assert_eq!(clean_name(given), want, "{given:?}");
        }
        let long = clean_name(&format!("{}.mp4", "ñ".repeat(300)));
        assert!(long.len() <= MAX_NAME && long.ends_with("ñ.mp4"), "{long}");
    }

    #[test]
    fn colocar_nunca_pisa() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path();
        let put = |body: &str, name: &str| {
            let part = dir.join(".x.part");
            fs::write(&part, body).unwrap();
            let placed = place(&part, dir, name).unwrap();
            assert!(!part.exists());
            placed.file_name().unwrap().to_str().unwrap().to_owned()
        };
        assert_eq!(put("uno", "a.txt"), "a.txt");
        assert_eq!(put("dos", "a.txt"), "a (2).txt");
        assert_eq!(fs::read_to_string(dir.join("a.txt")).unwrap(), "uno");
        assert_eq!(put("x", "sinext"), "sinext");
        assert_eq!(put("x", "sinext"), "sinext (2)");
        #[cfg(unix)]
        {
            let outside = dir.join("fuera");
            std::os::unix::fs::symlink(&outside, dir.join("trampa")).unwrap();
            assert_eq!(put("x", "trampa"), "trampa (2)");
            assert!(!outside.exists(), "no se sigue el enlace");
        }
        assert!(free_space(dir).unwrap() > 0);
    }
}
