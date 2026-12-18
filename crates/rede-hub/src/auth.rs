//! Quién puede entrar: contraseña para la web y un pase por cada equipo emparejado.
//! Todo vive en `hub-auth.json`, que leen y escriben el hub y los comandos `rede password`,
//! `rede invite` y `rede forget`, siempre con el mismo bloqueo.

use argon2::password_hash::SaltString;
use argon2::{Argon2, PasswordHash, PasswordHasher, PasswordVerifier};
use axum::http::StatusCode;
use rede_core::auth::{from_hex32, hex, random_bytes, random_hex32, same, sha256_hex};
use rede_core::config::{self, validate_name, write_atomic};
use rede_core::pake;
use rede_core::tr;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

const FILE: &str = "hub-auth.json";
// Sin 0, O, 1, I ni L: no se confunden al teclearlos. 31 letras, 8 posiciones: unos 40 bits.
const CODE_CHARS: &[u8] = b"ABCDEFGHJKMNPQRSTUVWXYZ23456789";
const CODE_LIFE: u64 = 10 * 60;
/// Tope total por código. El freno fino es por dirección, en `/api/join`.
const MAX_TRIES: u8 = 50;

#[derive(Serialize, Deserialize, Default, PartialEq, Clone, Debug)]
pub(crate) struct AuthFile {
    /// Contraseña de la web, ya procesada con Argon2 (no se puede deshacer).
    #[serde(default)]
    pub password: Option<String>,
    #[serde(default)]
    pub devices: BTreeMap<String, Paired>,
    #[serde(default)]
    pub code: Option<Code>,
}

#[derive(Serialize, Deserialize, PartialEq, Clone, Debug)]
pub(crate) struct Paired {
    /// Solo la huella del pase: quien lea este archivo no puede hacerse pasar por el equipo.
    pub token_sha256: String,
    pub since: u64,
}

#[derive(Serialize, Deserialize, PartialEq, Clone, Debug)]
pub(crate) struct Code {
    sha256: String,
    expires: u64,
    tries: u8,
}

pub(crate) fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

pub(crate) fn read(home: &Path) -> io::Result<AuthFile> {
    match fs::read(home.join(FILE)) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map_err(|e| io::Error::new(ErrorKind::InvalidData, format!("{FILE}: {e}"))),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(AuthFile::default()),
        Err(e) => Err(e),
    }
}

/// Lee, modifica y guarda con el bloqueo puesto, para que dos procesos no se pisen.
fn update<T>(home: &Path, change: impl FnOnce(&mut AuthFile) -> io::Result<T>) -> io::Result<T> {
    let _lock = config::lock(home)?;
    let mut auth = read(home)?;
    let before = auth.clone();
    let out = change(&mut auth);
    // Sin cambios no se escribe: la SD de una Raspberry se gasta con cada escritura.
    if auth != before {
        write_atomic(&home.join(FILE), &serde_json::to_vec(&auth)?)?;
    }
    out
}

pub fn set_password(home: &Path, password: &str) -> io::Result<()> {
    if password.chars().count() < 8 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            tr!("use at least 8 characters", "usa al menos 8 caracteres"),
        ));
    }
    let salt = SaltString::encode_b64(&random_bytes::<16>()?)
        .map_err(|e| io::Error::other(e.to_string()))?;
    let phc = Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .map_err(|e| io::Error::other(e.to_string()))?
        .to_string();
    update(home, |a| {
        a.password = Some(phc);
        Ok(())
    })
}

pub(crate) fn verify(phc: &str, password: &str) -> bool {
    PasswordHash::new(phc).is_ok_and(|p| {
        Argon2::default()
            .verify_password(password.as_bytes(), &p)
            .is_ok()
    })
}

/// Crea un código de un solo uso, "K7QM-3XPA". Uno nuevo anula el anterior.
pub fn issue_code(home: &Path) -> io::Result<String> {
    let mut chars = String::new();
    while chars.len() < 8 {
        // 248 = 31 * 8: se descarta el resto para que todas las letras salgan igual de a menudo.
        chars.extend(
            random_bytes::<16>()?
                .iter()
                .filter(|b| **b < 248)
                .map(|b| CODE_CHARS[(*b % 31) as usize] as char),
        );
    }
    chars.truncate(8);
    update(home, |a| {
        a.code = Some(Code {
            sha256: hex(&pake::secret(&chars)),
            expires: now() + CODE_LIFE,
            tries: 0,
        });
        Ok(())
    })?;
    Ok(format!("{}-{}", &chars[..4], &chars[4..]))
}

pub fn has_password(home: &Path) -> bool {
    read(home).is_ok_and(|a| a.password.is_some())
}

/// (nombre, desde cuándo) de cada equipo emparejado.
pub fn paired(home: &Path) -> io::Result<Vec<(String, u64)>> {
    Ok(read(home)?
        .devices
        .into_iter()
        .map(|(n, d)| (n, d.since))
        .collect())
}

pub fn forget(home: &Path, name: &str) -> io::Result<()> {
    update(home, |a| {
        a.devices.remove(name).map(|_| ()).ok_or_else(|| {
            io::Error::new(
                ErrorKind::NotFound,
                tr!(
                    "there is no paired device named {name}",
                    "no hay ningún equipo emparejado llamado {name}"
                ),
            )
        })
    })?;
    forget_index(home, name);
    Ok(())
}

/// Cambia un código por un pase. El pase solo se devuelve aquí, esta única vez.
pub(crate) fn redeem(
    home: &Path,
    name: &str,
    code: &str,
) -> io::Result<Result<String, StatusCode>> {
    if validate_name(name).is_err() {
        return Ok(Err(StatusCode::BAD_REQUEST));
    }
    // Sin código vigente no hay nada que cambiar: ni se toma el bloqueo ni se escribe.
    if read(home)?.code.is_none() {
        return Ok(Err(StatusCode::FORBIDDEN));
    }
    let given = pake::secret(code);
    let result = update(home, |a| {
        let Some(c) = a.code.as_mut() else {
            return Ok(Err(StatusCode::FORBIDDEN));
        };
        if c.expires <= now() {
            a.code = None;
            return Ok(Err(StatusCode::FORBIDDEN));
        }
        if !same(&given, &from_hex32(&c.sha256).unwrap_or_default()) {
            c.tries += 1;
            if c.tries >= MAX_TRIES {
                a.code = None; // demasiados fallos y el código se quema
            }
            return Ok(Err(StatusCode::FORBIDDEN));
        }
        grant(a, name)
    })?;
    if result.is_ok() {
        forget_index(home, name);
    }
    Ok(result)
}

/// Con el código ya dado por bueno: lo gasta y crea el pase del equipo.
fn grant(a: &mut AuthFile, name: &str) -> io::Result<Result<String, StatusCode>> {
    if a.devices.contains_key(name) {
        return Ok(Err(StatusCode::CONFLICT));
    }
    let token = random_hex32()?;
    a.code = None;
    a.devices.insert(
        name.to_owned(),
        Paired {
            token_sha256: sha256_hex(&token),
            since: now(),
        },
    );
    Ok(Ok(token))
}

/// Dónde guarda el hub lo que sabe de cada equipo.
pub(crate) fn devices_dir(home: &Path) -> PathBuf {
    home.join("devices")
}

pub(crate) fn index_file(dir: &Path, name: &str) -> PathBuf {
    dir.join(format!("{name}.json"))
}

/// Un índice viejo de un equipo con el mismo nombre no debe aparecer como suyo.
fn forget_index(home: &Path, name: &str) {
    let _ = fs::remove_file(index_file(&devices_dir(home), name));
}

/// Para `/api/pair`: cuenta un intento contra el código vigente y devuelve su huella.
pub(crate) fn spend_try(home: &Path, name: &str) -> Result<[u8; 32], StatusCode> {
    if validate_name(name).is_err() {
        return Err(StatusCode::BAD_REQUEST);
    }
    let broken = |_| StatusCode::INTERNAL_SERVER_ERROR;
    let auth = read(home).map_err(broken)?;
    if auth.password.is_none() {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }
    if auth.code.is_none() {
        return Err(StatusCode::FORBIDDEN);
    }
    update(home, |a| {
        let Some(c) = a.code.as_mut() else {
            return Ok(None);
        };
        if c.expires <= now() || c.tries >= MAX_TRIES {
            a.code = None;
            return Ok(None);
        }
        c.tries += 1;
        Ok(from_hex32(&c.sha256))
    })
    .map_err(broken)?
    .ok_or(StatusCode::FORBIDDEN)
}

/// Para `/api/pair`, cuando el equipo ya ha demostrado código y contraseña.
pub(crate) fn consume(home: &Path, name: &str, secret: &[u8; 32]) -> Result<String, StatusCode> {
    let result = update(home, |a| {
        let valid = a.code.as_ref().is_some_and(|c| {
            c.expires > now() && same(secret, &from_hex32(&c.sha256).unwrap_or_default())
        });
        if !valid {
            return Ok(Err(StatusCode::FORBIDDEN));
        }
        grant(a, name)
    })
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    if result.is_ok() {
        forget_index(home, name);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn home() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    #[test]
    fn el_codigo_vale_una_vez() {
        let t = home();
        let code = issue_code(t.path()).unwrap();
        assert_eq!(code.len(), 9);
        let lower = code.to_lowercase().replace('-', " ");
        assert_eq!(
            redeem(t.path(), "../x", &code).unwrap(),
            Err(StatusCode::BAD_REQUEST)
        );
        let token = redeem(t.path(), "mac", &lower).unwrap().unwrap();
        assert_eq!(token.len(), 64);
        assert_eq!(
            redeem(t.path(), "otro", &code).unwrap(),
            Err(StatusCode::FORBIDDEN)
        );
        let stored = fs::read_to_string(t.path().join(FILE)).unwrap();
        assert!(
            !stored.contains(&token),
            "el pase no debe guardarse tal cual"
        );
    }

    #[test]
    fn cincuenta_fallos_queman_el_codigo() {
        let t = home();
        let code = issue_code(t.path()).unwrap();
        for _ in 0..MAX_TRIES {
            assert_eq!(
                redeem(t.path(), "mac", "AAAA-AAAA").unwrap(),
                Err(StatusCode::FORBIDDEN)
            );
        }
        assert_eq!(
            redeem(t.path(), "mac", &code).unwrap(),
            Err(StatusCode::FORBIDDEN)
        );
        let code = issue_code(t.path()).unwrap();
        assert!(redeem(t.path(), "mac", &code).unwrap().is_ok());
    }

    #[test]
    fn nombre_repetido_no_gasta_el_codigo() {
        let t = home();
        let code = issue_code(t.path()).unwrap();
        redeem(t.path(), "mac", &code).unwrap().unwrap();
        let code = issue_code(t.path()).unwrap();
        assert_eq!(
            redeem(t.path(), "mac", &code).unwrap(),
            Err(StatusCode::CONFLICT)
        );
        assert!(redeem(t.path(), "otro", &code).unwrap().is_ok());
    }

    #[test]
    fn olvidar_y_contrasena() {
        let t = home();
        let code = issue_code(t.path()).unwrap();
        redeem(t.path(), "mac", &code).unwrap().unwrap();
        assert_eq!(paired(t.path()).unwrap().len(), 1);
        forget(t.path(), "mac").unwrap();
        assert_eq!(
            forget(t.path(), "mac").unwrap_err().kind(),
            ErrorKind::NotFound
        );
        assert!(!has_password(t.path()));
        assert!(set_password(t.path(), "corta").is_err());
        set_password(t.path(), "correcta-123").unwrap();
        assert!(has_password(t.path()));
        let phc = read(t.path()).unwrap().password.unwrap();
        assert!(verify(&phc, "correcta-123") && !verify(&phc, "otra") && !verify("basura", "x"));
    }
}
