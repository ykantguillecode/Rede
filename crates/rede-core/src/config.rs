//! Qué carpetas comparte este equipo. Vive en `~/.rede/config.toml`.

use crate::auth::{hex, random_bytes};
use crate::briefcase;
use crate::protocol::transfer_id_ok;
use crate::tr;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, ErrorKind, Write};
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

#[derive(Serialize, Deserialize, Default, Debug, PartialEq)]
pub struct Config {
    #[serde(default)]
    pub shares: BTreeMap<String, PathBuf>,
    /// Carpeta donde caen los archivos que envían otros equipos. `None` (por defecto): no se admiten.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inbox: Option<PathBuf>,
    /// Indexar el contenido de lo compartido para poder buscar en él. Apagado por defecto.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub index: bool,
    /// Carpetas que se mantienen iguales con las de otro equipo, por su código. Es lo único en lo
    /// que otro equipo puede escribir, aparte de la bandeja.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub briefcases: BTreeMap<String, Briefcase>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Briefcase {
    pub dir: PathBuf,
    /// El único equipo que puede tocarla.
    pub peer: String,
    /// `true` aquí: en un conflicto, la versión de este lado se queda con el nombre.
    pub original: bool,
}

/// Dos carpetas se solapan si una está dentro de la otra.
fn overlap(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

fn overlaps_briefcase() -> io::Error {
    invalid(tr!(
        "that folder overlaps a briefcase",
        "esa carpeta se solapa con un maletín"
    ))
}

/// Dónde guarda el índice este equipo, dentro de `~/.rede`.
pub const INDEX_DIR: &str = "index";

fn invalid(why: impl Into<String>) -> io::Error {
    io::Error::new(ErrorKind::InvalidInput, why.into())
}

pub fn user_home() -> io::Result<PathBuf> {
    std::env::home_dir()
        .ok_or_else(|| {
            invalid(tr!(
                "cannot find your home folder",
                "no encuentro tu carpeta personal"
            ))
        })?
        .canonicalize()
}

/// `$REDE_HOME` si está definida (útil para probar), si no `~/.rede`.
pub fn rede_home() -> io::Result<PathBuf> {
    match std::env::var_os("REDE_HOME") {
        Some(p) => Ok(p.into()),
        None => Ok(user_home()?.join(".rede")),
    }
}

/// El nombre acabará siendo un trozo de una URL y el nombre de un archivo (límite en bytes).
pub fn validate_name(name: &str) -> io::Result<()> {
    let ok = (1..=64).contains(&name.len())
        && !name.starts_with('-')
        && name
            .chars()
            .all(|c| c.is_alphanumeric() || c == '-' || c == '_');
    if ok {
        Ok(())
    } else {
        Err(invalid(tr!(
            "invalid name: {name:?}. Use letters, numbers, - or _ (you can choose it with --name)",
            "nombre no válido: {name:?}. Usa letras, números, - o _ (puedes elegirlo con --name)"
        )))
    }
}

/// El nombre de una carpeta compartida es solo un rótulo (va codificado en las URL y como clave de
/// JSON, nunca como ruta): vale casi todo, con espacios, tildes y paréntesis. Fuera, lo que
/// confunde o engaña: separadores de ruta, caracteres de control y las letras que dan la vuelta al texto.
pub fn validate_share_name(name: &str) -> io::Result<()> {
    let bidi = |c: char| matches!(c, '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}');
    let ok = (1..=128).contains(&name.len())
        && name.trim() == name
        && !name
            .chars()
            .any(|c| c.is_control() || c == '/' || c == '\\' || bidi(c));
    if ok {
        Ok(())
    } else {
        Err(invalid(tr!(
            "invalid folder name: {name:?}. It cannot contain / or \\, start or end with a space, or exceed 128 bytes",
            "nombre de carpeta no válido: {name:?}. No puede llevar / ni \\, empezar o acabar en espacio, ni pasar de 128 bytes"
        )))
    }
}

/// Bloqueo exclusivo, hasta que se suelte el `File`. Hay que tenerlo durante todo el
/// cargar-modificar-guardar, o un `share` simultáneo puede deshacer un `unshare`.
pub fn lock(home: &Path) -> io::Result<File> {
    create_home(home)?;
    let f = private_file()
        .write(true)
        .create(true)
        .truncate(false)
        .open(home.join("config.lock"))?;
    f.lock()?;
    Ok(f)
}

/// La config se relee en cada descarga: el mismo aviso solo se imprime una vez.
fn first_time(warning: String) -> bool {
    static SEEN: std::sync::Mutex<std::collections::BTreeSet<String>> =
        std::sync::Mutex::new(std::collections::BTreeSet::new());
    SEEN.lock().is_ok_and(|mut seen| seen.insert(warning))
}

/// Escribe en un temporal y lo renombra: un corte a medias no deja el archivo roto.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(format!(".tmp.{}", std::process::id()));
    let written = (|| {
        let mut f = private_file()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        fs::rename(&tmp, path)?;
        // Sin esto, un corte de luz justo después puede devolver la versión anterior.
        #[cfg(unix)]
        if let Some(dir) = path.parent() {
            let _ = fs::File::open(dir).and_then(|d| d.sync_all());
        }
        Ok(())
    })();
    if written.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    written
}

/// `~/Library` no empieza por punto, pero guarda llaveros, cookies y `LaunchAgents`: ni se
/// comparte ni puede ser la bandeja. El disco de macOS no distingue mayúsculas.
fn mac_library(user_home: &Path, dir: &Path) -> bool {
    dir.strip_prefix(user_home).is_ok_and(|rest| {
        rest.components()
            .next()
            .is_some_and(|c| c.as_os_str().eq_ignore_ascii_case("library"))
    })
}

/// `dir` debe ser canónica y `home` también.
fn check_dir(home: &Path, user_home: &Path, dir: &Path) -> io::Result<()> {
    // En Windows solo discos locales (`C:`): nada de rutas de red (UNC).
    #[cfg(windows)]
    if !matches!(
        dir.components().next(),
        Some(std::path::Component::Prefix(p)) if matches!(p.kind(), std::path::Prefix::VerbatimDisk(_))
    ) {
        return Err(invalid(tr!(
            "only folders on a local disk can be shared",
            "solo se pueden compartir carpetas de un disco local"
        )));
    }
    if !dir.is_absolute() || user_home.starts_with(dir) {
        return Err(invalid(tr!(
            "{} contains your whole home folder or is not absolute; share a more specific folder",
            "{} incluye toda tu carpeta personal o no es absoluta; comparte una carpeta más concreta",
            dir.display()
        )));
    }
    // safe_open solo mira dentro del share, así que ~/.ssh hay que pararlo aquí.
    let visible = dir.strip_prefix(user_home).unwrap_or(dir);
    let hidden_attribute = dir
        .ancestors()
        .take_while(|p| *p != user_home && p.parent().is_some())
        .any(|p| fs::metadata(p).is_ok_and(|m| crate::path::hidden_or_link(&m)));
    if hidden_attribute || visible.components().any(|c| is_hidden(c.as_os_str())) {
        return Err(invalid(tr!(
            "{} is a hidden folder",
            "{} es una carpeta oculta",
            dir.display()
        )));
    }
    if cfg!(target_os = "macos") && mac_library(user_home, dir) {
        return Err(invalid(tr!(
            "{} is inside Library, where macOS keeps passwords and startup programs",
            "{} está dentro de Library, donde macOS guarda contraseñas y programas de arranque",
            dir.display()
        )));
    }
    let contains_home = home
        .strip_prefix(dir)
        .is_ok_and(|rest| !rest.components().any(|c| is_hidden(c.as_os_str())));
    if dir.starts_with(home) || contains_home {
        return Err(invalid(tr!(
            "that folder would expose Rede's own settings",
            "esa carpeta expondría la configuración de Rede"
        )));
    }
    Ok(())
}

impl Config {
    /// Vuelve a validar lo leído: el archivo se puede haber editado a mano.
    pub fn load(home: &Path, user_home: &Path) -> io::Result<Config> {
        let mut cfg: Config = match fs::read_to_string(home.join("config.toml")) {
            Ok(s) => toml::from_str(&s).map_err(|e| io::Error::new(ErrorKind::InvalidData, e))?,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Config::default()),
            Err(e) => return Err(e),
        };
        let home = home.canonicalize()?;
        cfg.shares.retain(|name, dir| {
            // Si la carpeta ya no existe se comprueba tal cual; safe_open no la abrirá.
            let real = dir.canonicalize().unwrap_or_else(|_| dir.clone());
            let checked =
                validate_share_name(name).and_then(|_| check_dir(&home, user_home, &real));
            if let Err(e) = &checked
                && first_time(format!("{name}: {e}"))
            {
                eprintln!(
                    "{}",
                    tr!(
                        "warning: ignoring shared folder {name:?}: {e}",
                        "aviso: ignoro la carpeta compartida {name:?}: {e}"
                    )
                );
            }
            checked.is_ok()
        });
        if let Some(dir) = cfg.inbox.take() {
            match check_dir(&home, user_home, &dir) {
                Ok(()) => cfg.inbox = Some(dir),
                Err(e) => {
                    if first_time(format!("inbox: {e}")) {
                        eprintln!(
                            "{}",
                            tr!(
                                "warning: not receiving files: {e}",
                                "aviso: no recibo archivos: {e}"
                            )
                        );
                    }
                }
            }
        }
        let mut taken: Vec<PathBuf> = cfg.shares.values().chain(&cfg.inbox).cloned().collect();
        cfg.briefcases.retain(|id, b| {
            let real = b.dir.canonicalize().unwrap_or_else(|_| b.dir.clone());
            let checked = if !transfer_id_ok(id) || validate_name(&b.peer).is_err() {
                Err(invalid(tr!("invalid briefcase", "maletín no válido")))
            } else if taken.iter().any(|other| overlap(other, &real)) {
                Err(overlaps_briefcase())
            } else {
                check_dir(&home, user_home, &real)
            };
            match &checked {
                Ok(()) => taken.push(real),
                Err(e) if first_time(format!("{id}: {e}")) => eprintln!(
                    "{}",
                    tr!(
                        "warning: ignoring the briefcase in {}: {e}",
                        "aviso: ignoro el maletín de {}: {e}",
                        b.dir.display()
                    )
                ),
                Err(_) => {}
            }
            checked.is_ok()
        });
        Ok(cfg)
    }

    pub fn save(&self, home: &Path) -> io::Result<()> {
        create_home(home)?;
        let text = toml::to_string_pretty(self).map_err(io::Error::other)?;
        write_atomic(&home.join("config.toml"), text.as_bytes())
    }

    pub fn add_share(
        &mut self,
        home: &Path,
        user_home: &Path,
        dir: &Path,
        name: Option<&str>,
    ) -> io::Result<(String, PathBuf)> {
        let dir = dir
            .canonicalize()
            .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", dir.display())))?;
        if !dir.is_dir() {
            return Err(invalid(tr!(
                "{} is not a folder",
                "{} no es una carpeta",
                dir.display()
            )));
        }
        if dir.to_str().is_none() {
            return Err(invalid(tr!("the path is not UTF-8", "la ruta no es UTF-8")));
        }
        create_home(home)?;
        check_dir(&home.canonicalize()?, user_home, &dir)?;
        if self.briefcases.values().any(|b| overlap(&b.dir, &dir)) {
            return Err(overlaps_briefcase());
        }
        if let Some((other, _)) = self.shares.iter().find(|(_, p)| **p == dir) {
            return Err(invalid(tr!(
                "that folder is already shared as {other}",
                "esa carpeta ya se comparte como {other}"
            )));
        }
        let name = match name {
            Some(n) => n.to_owned(),
            None => self.derive_name(&dir),
        };
        validate_share_name(&name)?;
        if self.shares.contains_key(&name) {
            return Err(invalid(tr!(
                "a shared folder named {name} already exists; pick another with --name",
                "ya hay una carpeta compartida llamada {name}; elige otro con --name"
            )));
        }
        self.shares.insert(name.clone(), dir.clone());
        Ok((name, dir))
    }

    /// El nombre con el que se enseña `dir`: el de la carpeta, limpiado, y con " (2)"… si ya existe.
    fn derive_name(&self, dir: &Path) -> String {
        let raw = dir.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let mut base: String = raw
            .chars()
            .map(|c| {
                if c.is_control() || matches!(c, '/' | '\\') {
                    '_'
                } else {
                    c
                }
            })
            .filter(|c| validate_share_name(&c.to_string()).is_ok() || *c == ' ')
            .collect();
        base = base.trim().to_owned();
        while base.len() > 120 {
            base.pop();
        }
        let base = if base.is_empty() {
            "folder".to_owned()
        } else {
            base.trim().to_owned()
        };
        let mut name = base.clone();
        for n in 2..1000 {
            if !self.shares.contains_key(&name) {
                break;
            }
            name = format!("{base} ({n})");
        }
        name
    }

    /// Comparte varias carpetas a la vez. Una que falle no impide las demás: cada una trae su resultado.
    pub fn add_shares(
        &mut self,
        home: &Path,
        user_home: &Path,
        dirs: &[PathBuf],
    ) -> Vec<(PathBuf, io::Result<String>)> {
        dirs.iter()
            .map(|dir| {
                let added = self
                    .add_share(home, user_home, dir, None)
                    .map(|(name, _)| name);
                (dir.clone(), added)
            })
            .collect()
    }

    /// Enciende la recepción de archivos en `dir`, o la apaga con `None`. Devuelve la carpeta que
    /// deja de serlo: tras `save`, hay que borrar sus restos con `forget_transfers`.
    pub fn set_inbox(
        &mut self,
        home: &Path,
        user_home: &Path,
        dir: Option<&Path>,
    ) -> io::Result<Option<PathBuf>> {
        let old = self.inbox.take();
        let new = match dir {
            None => None,
            Some(dir) => {
                let dir = match dir.canonicalize() {
                    Ok(dir) => dir,
                    Err(e) => {
                        self.inbox = old;
                        let msg = format!("{}: {e}", dir.display());
                        return Err(io::Error::new(e.kind(), msg));
                    }
                };
                if !dir.is_dir() || dir.to_str().is_none() {
                    self.inbox = old;
                    return Err(invalid(tr!(
                        "{} is not a folder",
                        "{} no es una carpeta",
                        dir.display()
                    )));
                }
                let checked = create_home(home)
                    .and_then(|()| check_dir(&home.canonicalize()?, user_home, &dir))
                    .and_then(|()| {
                        if self.briefcases.values().any(|b| overlap(&b.dir, &dir)) {
                            return Err(overlaps_briefcase());
                        }
                        Ok(())
                    });
                if let Err(e) = checked {
                    self.inbox = old;
                    return Err(e);
                }
                Some(dir)
            }
        };
        // Lo que hubiera a medias en la anterior ya no se va a terminar. Si la han cambiado por un
        // enlace, no se entra.
        let old = old
            .filter(|old| new.as_ref() != Some(old))
            .filter(|old| old.canonicalize().is_ok_and(|real| real == *old));
        self.inbox = new;
        Ok(old)
    }

    /// Activa un maletín en `dir` con el equipo `peer`. Sin `id` se crea uno nuevo y este lado es
    /// el original; con el de otro equipo, la copia. Deja el marcador en la carpeta.
    pub fn add_briefcase(
        &mut self,
        home: &Path,
        user_home: &Path,
        dir: &Path,
        peer: &str,
        id: Option<&str>,
    ) -> io::Result<(String, PathBuf)> {
        validate_name(peer)?;
        let dir = dir
            .canonicalize()
            .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", dir.display())))?;
        if !dir.is_dir() || dir.to_str().is_none() {
            return Err(invalid(tr!(
                "{} is not a folder",
                "{} no es una carpeta",
                dir.display()
            )));
        }
        create_home(home)?;
        check_dir(&home.canonicalize()?, user_home, &dir)?;
        let mut used = (self.shares.values())
            .chain(&self.inbox)
            .chain(self.briefcases.values().map(|b| &b.dir));
        if used.any(|other| overlap(other, &dir)) {
            return Err(invalid(tr!(
                "that folder overlaps a shared folder, the inbox or another briefcase",
                "esa carpeta se solapa con una compartida, la bandeja u otro maletín"
            )));
        }
        let original = id.is_none();
        let id = match id {
            Some(id) => id.to_owned(),
            None => hex(&random_bytes::<16>()?),
        };
        if !transfer_id_ok(&id) || self.briefcases.contains_key(&id) {
            return Err(invalid(tr!(
                "that briefcase code is not valid or is already in use here",
                "ese código de maletín no vale o ya se usa aquí"
            )));
        }
        let marker = dir.join(briefcase::MARKER);
        let mut options = private_file();
        match options.write(true).create_new(true).open(&marker) {
            Ok(mut f) => f.write_all(id.as_bytes())?,
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                // Quedó de otro maletín: no se pisa, se dice cuál borrar.
                briefcase::check_marker(&dir, &id).map_err(|_| {
                    invalid(tr!(
                        "that folder has the mark of another briefcase. If it is no longer used, delete {} and try again",
                        "esa carpeta tiene la marca de otro maletín. Si ya no se usa, borra {} y vuelve a intentarlo",
                        display_path(&marker)
                    ))
                })?;
            }
            Err(e) => return Err(e),
        }
        // Un manifiesto de antes haría pasar por borrado lo que aquí nunca ha estado.
        match fs::remove_file(briefcase::manifest_file(home, &id)) {
            Err(e) if e.kind() != ErrorKind::NotFound => return Err(e),
            _ => {}
        }
        let added = Briefcase {
            dir: dir.clone(),
            peer: peer.to_owned(),
            original,
        };
        self.briefcases.insert(id.clone(), added);
        Ok((id, dir))
    }

    /// Deja de sincronizar. No borra ningún archivo tuyo: solo el marcador y el manifiesto.
    pub fn remove_briefcase(&mut self, home: &Path, id: &str) -> io::Result<()> {
        let old = self.briefcases.remove(id).ok_or_else(|| {
            io::Error::new(
                ErrorKind::NotFound,
                tr!("there is no such briefcase", "no hay ningún maletín así"),
            )
        })?;
        if briefcase::check_marker(&old.dir, id).is_ok() {
            fs::remove_file(old.dir.join(briefcase::MARKER))?;
        }
        let _ = fs::remove_file(briefcase::manifest_file(home, id));
        Ok(())
    }

    /// Enciende o apaga la búsqueda en el contenido y guarda. Al apagarla se borra el índice.
    pub fn set_index(&mut self, home: &Path, on: bool) -> io::Result<()> {
        self.index = on;
        self.save(home)?;
        if !on {
            match fs::remove_dir_all(home.join(INDEX_DIR)) {
                Err(e) if e.kind() != ErrorKind::NotFound => return Err(e),
                _ => {}
            }
        }
        Ok(())
    }

    pub fn remove_share(&mut self, name: &str) -> io::Result<()> {
        match self.shares.remove(name) {
            Some(_) => Ok(()),
            None => Err(io::Error::new(
                ErrorKind::NotFound,
                tr!(
                    "there is no shared folder named {name}",
                    "no hay ninguna carpeta compartida llamada {name}"
                ),
            )),
        }
    }
}

fn is_hidden(name: &std::ffi::OsStr) -> bool {
    name.as_encoded_bytes().starts_with(b".")
}

/// Solo legible por ti. En Windows se hereda la ACL de tu perfil (tú, SYSTEM y administradores),
/// que es el equivalente; si pones `REDE_HOME` fuera del perfil, revisa sus permisos.
fn private_file() -> OpenOptions {
    let options = OpenOptions::new();
    #[cfg(unix)]
    let mut options = options;
    #[cfg(unix)]
    options.mode(0o600);
    options
}

pub fn create_home(home: &Path) -> io::Result<()> {
    let mut builder = DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    builder.mode(0o700);
    builder.create(home)
}

/// Ruta para enseñar: sin el prefijo `\\?\` que Windows añade al canonicalizar.
pub fn display_path(path: &Path) -> String {
    let text = path.display().to_string();
    text.strip_prefix(r"\\?\")
        .map(str::to_owned)
        .unwrap_or(text)
}

/// `equipo.local` (macOS) -> `equipo`.
pub fn short_hostname(full: &str) -> &str {
    full.split('.').next().unwrap_or(full)
}

#[cfg(unix)]
pub fn hostname() -> io::Result<String> {
    let mut buf = [0u8; 256];
    if unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len() - 1) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let len = buf.iter().position(|&b| b == 0).unwrap_or(0);
    Ok(short_hostname(&String::from_utf8_lossy(&buf[..len])).to_owned())
}

#[cfg(windows)]
pub fn hostname() -> io::Result<String> {
    // En Windows, hasta 15 caracteres: valen como nombre de equipo.
    std::env::var("COMPUTERNAME").map_err(|_| {
        invalid(&tr!(
            "cannot tell this device's name; use --name",
            "no sé el nombre de este equipo; usa --name"
        ))
    })
}

/// Dirección y máscara IPv4 de cada interfaz de este equipo (sin loopback).
#[cfg(unix)]
fn ipv4_nets() -> Vec<(std::net::Ipv4Addr, std::net::Ipv4Addr)> {
    let read = |a: *const libc::sockaddr| {
        // SAFETY: solo se llama con direcciones de familia AF_INET o su máscara.
        let sin = unsafe { &*(a as *const libc::sockaddr_in) };
        std::net::Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr))
    };
    let mut out = Vec::new();
    // SAFETY: getifaddrs rellena una lista enlazada que se recorre sin modificarla y se libera al final.
    unsafe {
        let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
        if libc::getifaddrs(&mut list) != 0 {
            return out;
        }
        let mut cur = list;
        while !cur.is_null() {
            let a = &*cur;
            if !a.ifa_addr.is_null() && i32::from((*a.ifa_addr).sa_family) == libc::AF_INET {
                let ip = read(a.ifa_addr);
                if !ip.is_loopback() {
                    let mask = if a.ifa_netmask.is_null() {
                        std::net::Ipv4Addr::BROADCAST
                    } else {
                        read(a.ifa_netmask)
                    };
                    out.push((ip, mask));
                }
            }
            cur = a.ifa_next;
        }
        libc::freeifaddrs(list);
    }
    out
}

/// En Windows el hub no se ejecuta, así que no hace falta listar las direcciones.
#[cfg(not(unix))]
fn ipv4_nets() -> Vec<(std::net::Ipv4Addr, std::net::Ipv4Addr)> {
    Vec::new()
}

/// Direcciones IPv4 de este equipo (sin loopback): las que se pueden dar a otros equipos.
pub fn local_ipv4s() -> Vec<std::net::Ipv4Addr> {
    ipv4_nets().into_iter().map(|(ip, _)| ip).collect()
}

/// La dirección de difusión de cada red local. Las de un solo equipo (Tailscale) no tienen.
pub fn ipv4_broadcasts() -> Vec<std::net::Ipv4Addr> {
    ipv4_nets()
        .into_iter()
        .filter(|(_, mask)| u32::from(*mask) != u32::MAX)
        .map(|(ip, mask)| std::net::Ipv4Addr::from(u32::from(ip) | !u32::from(mask)))
        .collect()
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    struct Env {
        _t: tempfile::TempDir,
        user: PathBuf,
        home: PathBuf,
    }

    fn env() -> Env {
        let t = tempfile::tempdir().unwrap();
        let user = t.path().canonicalize().unwrap().join("user");
        fs::create_dir_all(user.join("docs")).unwrap();
        Env {
            home: user.join(".rede"),
            user,
            _t: t,
        }
    }

    fn add(c: &mut Config, e: &Env, dir: &Path, name: Option<&str>) -> io::Result<()> {
        c.add_share(&e.home, &e.user, dir, name).map(|_| ())
    }

    #[test]
    fn la_bandeja_va_apagada_y_solo_admite_carpetas_sensatas() {
        let t = tempfile::tempdir().unwrap();
        let user = t.path().canonicalize().unwrap();
        let home = user.join(".rede");
        let inbox = user.join("recibido");
        fs::create_dir_all(&inbox).unwrap();
        fs::create_dir_all(user.join(".ssh")).unwrap();
        fs::create_dir_all(&home).unwrap();
        fs::write(home.join("config.toml"), "[shares]\n").unwrap();
        let mut cfg = Config::load(&home, &user).unwrap();
        assert_eq!(cfg.inbox, None);
        for bad in [user.join(".ssh"), user.clone(), home.clone()] {
            assert!(cfg.set_inbox(&home, &user, Some(&bad)).is_err(), "{bad:?}");
        }
        cfg.set_inbox(&home, &user, Some(&inbox)).unwrap();
        cfg.save(&home).unwrap();
        assert_eq!(Config::load(&home, &user).unwrap().inbox, Some(inbox));
        // Editada a mano hacia un sitio que no vale: se ignora.
        let bad = format!("inbox = {:?}\n", user.join(".ssh"));
        fs::write(home.join("config.toml"), bad).unwrap();
        assert_eq!(Config::load(&home, &user).unwrap().inbox, None);
    }

    #[test]
    fn guardar_y_cargar() {
        let e = env();
        assert_eq!(Config::load(&e.home, &e.user).unwrap(), Config::default());
        let mut c = Config::default();
        add(&mut c, &e, &e.user.join("docs"), None).unwrap();
        c.save(&e.home).unwrap();
        assert_eq!(Config::load(&e.home, &e.user).unwrap(), c);
        let mode = fs::metadata(e.home.join("config.toml")).unwrap();
        assert_eq!(mode.permissions().mode() & 0o777, 0o600);
        assert_eq!(fs::read_dir(&e.home).unwrap().count(), 1, "quedó un .tmp");
    }

    #[test]
    fn duplicados() {
        let e = env();
        fs::create_dir(e.user.join("otra")).unwrap();
        let mut c = Config::default();
        add(&mut c, &e, &e.user.join("docs"), None).unwrap();
        assert!(add(&mut c, &e, &e.user.join("docs"), Some("dos")).is_err());
        assert!(add(&mut c, &e, &e.user.join("otra"), Some("docs")).is_err());
        assert_eq!(c.shares.len(), 1);
    }

    #[test]
    fn carpetas_prohibidas() {
        let e = env();
        for d in [".ssh", ".config/app", ".rede/dentro"] {
            fs::create_dir_all(e.user.join(d)).unwrap();
        }
        fs::write(e.user.join("archivo"), "x").unwrap();
        symlink(e.user.join(".ssh"), e.user.join("disfraz")).unwrap();
        let mut c = Config::default();
        let parent = e.user.parent().unwrap().to_path_buf();
        for d in [
            PathBuf::from("/"),
            parent,
            e.user.clone(),
            e.user.join("no-existe"),
            e.user.join("archivo"),
            e.user.join(".ssh"),
            e.user.join("disfraz"),
            e.user.join(".config/app"),
            e.home.clone(),
            e.home.join("dentro"),
        ] {
            assert!(add(&mut c, &e, &d, Some("x")).is_err(), "{d:?}");
        }
    }

    #[test]
    fn rede_home_visible_dentro_del_share() {
        let mut e = env();
        e.home = e.user.join("docs/rede-home");
        let docs = e.user.join("docs");
        assert!(add(&mut Config::default(), &e, &docs, None).is_err());
        e.home = e.user.join("docs/.rede");
        add(&mut Config::default(), &e, &docs, None).unwrap();
    }

    #[test]
    fn symlink_se_guarda_resuelto() {
        let e = env();
        symlink(e.user.join("docs"), e.user.join("atajo")).unwrap();
        let mut c = Config::default();
        add(&mut c, &e, &e.user.join("atajo"), Some("a")).unwrap();
        assert_eq!(c.shares["a"], e.user.join("docs"));
    }

    #[test]
    fn load_descarta_entradas_peligrosas() {
        let e = env();
        fs::create_dir_all(e.user.join(".ssh")).unwrap();
        let mut c = Config::default();
        add(&mut c, &e, &e.user.join("docs"), None).unwrap();
        let mut editada = Config {
            shares: c.shares.clone(),
            ..Config::default()
        };
        editada.shares.insert("casa".into(), e.user.clone());
        editada.shares.insert("claves".into(), e.user.join(".ssh"));
        editada.shares.insert("a/b".into(), e.user.join("docs"));
        editada.save(&e.home).unwrap();
        assert_eq!(Config::load(&e.home, &e.user).unwrap(), c);
    }

    #[test]
    fn nombres() {
        for bad in [
            "",
            "a/b",
            "-x",
            "a b",
            "..",
            &"a".repeat(65),
            &"ñ".repeat(33),
        ] {
            assert!(validate_name(bad).is_err(), "{bad:?}");
        }
        for good in ["Música", "apuntes_2026", "a-b"] {
            validate_name(good).unwrap();
        }
    }

    #[test]
    fn un_maletin_no_se_solapa_con_nada() {
        let e = env();
        for d in ["docs/dentro", "bandeja", "maleta/sub", ".ssh"] {
            fs::create_dir_all(e.user.join(d)).unwrap();
        }
        let mut c = Config::default();
        add(&mut c, &e, &e.user.join("docs"), None).unwrap();
        c.set_inbox(&e.home, &e.user, Some(&e.user.join("bandeja")))
            .unwrap();
        let brief = |c: &mut Config, d: &str| {
            c.add_briefcase(&e.home, &e.user, &e.user.join(d), "otro", None)
        };
        for bad in ["docs", "docs/dentro", "bandeja", "", ".ssh", ".rede"] {
            assert!(brief(&mut c, bad).is_err(), "{bad}");
        }
        // Marca de un maletín que ya no está en la config: no se pisa y se dice cuál borrar.
        let orphan = e.user.join("maleta/.rede-briefcase");
        fs::write(&orphan, "cd".repeat(16)).unwrap();
        let why = brief(&mut c, "maleta").unwrap_err().to_string();
        assert!(why.contains(".rede-briefcase"), "{why}");
        assert_eq!(fs::read_to_string(&orphan).unwrap(), "cd".repeat(16));
        fs::remove_file(&orphan).unwrap();
        let (id, dir) = brief(&mut c, "maleta").unwrap();
        assert_eq!(fs::read_to_string(dir.join(".rede-briefcase")).unwrap(), id);
        for bad in ["maleta", "maleta/sub"] {
            assert!(brief(&mut c, bad).is_err(), "{bad}");
            assert!(add(&mut c, &e, &e.user.join(bad), Some("x")).is_err());
            assert!(
                c.set_inbox(&e.home, &e.user, Some(&e.user.join(bad)))
                    .is_err()
            );
        }
        c.save(&e.home).unwrap();
        assert_eq!(Config::load(&e.home, &e.user).unwrap(), c);
        // Editada a mano para solaparse con un share: se ignora.
        c.briefcases.get_mut(&id).unwrap().dir = e.user.join("docs");
        c.save(&e.home).unwrap();
        assert!(
            Config::load(&e.home, &e.user)
                .unwrap()
                .briefcases
                .is_empty()
        );
        c.briefcases.get_mut(&id).unwrap().dir = dir.clone();
        c.remove_briefcase(&e.home, &id).unwrap();
        assert!(dir.join("sub").is_dir() && !dir.join(".rede-briefcase").exists());
    }

    #[test]
    fn unshare() {
        let e = env();
        let mut c = Config::default();
        add(&mut c, &e, &e.user.join("docs"), None).unwrap();
        c.remove_share("docs").unwrap();
        assert_eq!(
            c.remove_share("docs").unwrap_err().kind(),
            ErrorKind::NotFound
        );
    }

    #[test]
    fn nombre_corto_del_equipo() {
        assert_eq!(short_hostname("hackintosh.local"), "hackintosh");
        assert_eq!(short_hostname("portatil"), "portatil");
    }

    #[test]
    fn library_de_macos_no_se_toca() {
        let home = Path::new("/Users/ana");
        for dir in ["Library", "library/LaunchAgents", "Library/Keychains"] {
            assert!(mac_library(home, &home.join(dir)), "{dir}");
        }
        for dir in ["Documents/Library", "Libros"] {
            assert!(!mac_library(home, &home.join(dir)), "{dir}");
        }
    }

    #[test]
    fn los_nombres_de_carpeta_admiten_espacios_y_no_engañan() {
        for good in ["4º Biotec (2026)", "Música & más", "a b", "Fotos.2026", "x"] {
            validate_share_name(good).unwrap();
        }
        for bad in [
            "",
            " a",
            "a ",
            "a/b",
            "a\\b",
            "a\tb",
            "a\u{202E}b",
            &"a".repeat(129),
        ] {
            assert!(validate_share_name(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn varias_carpetas_a_la_vez_aunque_alguna_falle_o_se_llamen_igual() {
        let e = env();
        for d in ["a/Mis documentos", "b/Mis documentos", "c/Música (2026)"] {
            fs::create_dir_all(e.user.join(d)).unwrap();
        }
        let mut c = Config::default();
        let dirs: Vec<PathBuf> = [
            "a/Mis documentos",
            "b/Mis documentos",
            "no-existe",
            "c/Música (2026)",
        ]
        .iter()
        .map(|d| e.user.join(d))
        .collect();
        let got = c.add_shares(&e.home, &e.user, &dirs);
        let names: Vec<_> = got
            .iter()
            .map(|(_, r)| r.as_deref().ok().map(String::from))
            .collect();
        assert_eq!(
            names,
            [
                Some("Mis documentos".into()),
                Some("Mis documentos (2)".into()),
                None,
                Some("Música (2026)".into())
            ]
        );
        assert_eq!(c.shares.len(), 3);
    }
}
