//! Certificado propio del hub. No hay autoridad que lo firme: los agentes fijan la huella de su
//! clave pública al emparejarse (ver `rede_agent::tls`), y el navegador pide aceptarlo una vez.

use rcgen::{CertificateParams, DnType, ExtendedKeyUsagePurpose, KeyPair, SanType, SerialNumber};
use rede_core::auth::{cert_pin, random_bytes};
use rede_core::config::{self, write_atomic};
use rede_core::tr;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName};
use std::fs;
use std::io::{self, ErrorKind};
use std::net::IpAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use tokio_rustls::TlsAcceptor;

const KEY: &str = "hub-key.pem";
const CERT: &str = "hub-cert.pem";
/// Se renueva antes de que caduque (el certificado dura 800 días; Apple no admite más de 825).
const RENEW_AFTER: Duration = Duration::from_secs(700 * 24 * 3600);

fn other(e: impl std::fmt::Display) -> io::Error {
    io::Error::other(e.to_string())
}

// ring no trae intercambio de claves post-cuántico (por eso está marcado obsoleto); aquí no hace falta.
#[allow(deprecated)]
pub fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    let mut provider = rustls::crypto::ring::default_provider();
    if !has_aes() {
        chacha_first(&mut provider.cipher_suites);
    }
    Arc::new(provider)
}

/// Sin instrucciones AES (la Raspberry Pi 4) ChaCha20 es varias veces más rápido, y el hub cifra
/// dos veces cada byte.
fn has_aes() -> bool {
    #[cfg(target_arch = "aarch64")]
    return std::arch::is_aarch64_feature_detected!("aes");
    #[cfg(not(target_arch = "aarch64"))]
    true
}

fn chacha_first(suites: &mut [rustls::SupportedCipherSuite]) {
    suites.sort_by_key(|s| !format!("{:?}", s.suite()).contains("CHACHA20"));
}

/// Nombres e IPs por los que se puede llegar al hub: todos deben ir en el certificado.
fn wanted(names: &[String]) -> Vec<String> {
    let mut all: Vec<String> = names.to_vec();
    all.extend(config::local_ipv4s().iter().map(|ip| ip.to_string()));
    all.push("localhost".into());
    all.push("127.0.0.1".into());
    all.push("::1".into());
    all.sort();
    all.dedup();
    all
}

fn name_of(s: &str) -> Option<ServerName<'static>> {
    ServerName::try_from(s.to_owned()).ok()
}

fn cert_covers(cert: &CertificateDer<'_>, names: &[String]) -> bool {
    let Ok(end) = webpki::EndEntityCert::try_from(cert) else {
        return false;
    };
    names
        .iter()
        .filter_map(|n| name_of(n))
        .all(|n| end.verify_is_valid_for_subject_name(&n).is_ok())
}

fn make_cert(key: &KeyPair, names: &[String]) -> io::Result<String> {
    let mut params = CertificateParams::new(Vec::<String>::new()).map_err(other)?;
    params.subject_alt_names = names
        .iter()
        .map(|n| match n.parse::<IpAddr>() {
            Ok(ip) => Ok(SanType::IpAddress(ip)),
            Err(_) => n.clone().try_into().map(SanType::DnsName).map_err(other),
        })
        .collect::<io::Result<_>>()?;
    params
        .distinguished_name
        .push(DnType::CommonName, "Rede hub");
    params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    // Un serie nuevo cada vez: Firefox rechaza dos certificados con el mismo emisor y serie.
    let mut serial = random_bytes::<16>()?;
    serial[0] &= 0x7f; // positivo
    params.serial_number = Some(SerialNumber::from_slice(&serial));
    let now = time::OffsetDateTime::now_utc();
    params.not_before = now - time::Duration::days(1);
    params.not_after = now + time::Duration::days(800);
    Ok(params.self_signed(key).map_err(other)?.pem())
}

fn read_cert(home: &Path) -> Option<CertificateDer<'static>> {
    let pem = fs::read(home.join(CERT)).ok()?;
    CertificateDer::from_pem_slice(&pem).ok()
}

/// Crea la clave y el certificado la primera vez, y renueva el certificado (con la MISMA clave, así
/// las huellas fijadas siguen valiendo) si faltan nombres o IPs o está por caducar.
/// Toma el bloqueo de la config: no llamarla con él ya tomado.
pub fn ensure(home: &Path, names: &[String]) -> io::Result<()> {
    let _lock = config::lock(home)?;
    let names = wanted(names);
    let key = match fs::read_to_string(home.join(KEY)) {
        Ok(pem) => KeyPair::from_pem(&pem).map_err(other)?,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            let key = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).map_err(other)?;
            write_atomic(&home.join(KEY), key.serialize_pem().as_bytes())?;
            key
        }
        Err(e) => return Err(e),
    };
    let fresh = fs::metadata(home.join(CERT))
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| SystemTime::now().duration_since(t).ok())
        .is_some_and(|age| age < RENEW_AFTER);
    // El certificado tiene que ser de ESTA clave: si se perdió la clave, el certificado viejo no sirve.
    let key_pin = rede_core::auth::spki_pin(&rcgen::PublicKeyData::subject_public_key_info(&key));
    let same_key = |c: &CertificateDer<'_>| cert_pin(c).is_ok_and(|p| p == key_pin);
    if fresh && read_cert(home).is_some_and(|c| same_key(&c) && cert_covers(&c, &names)) {
        return Ok(());
    }
    write_atomic(&home.join(CERT), make_cert(&key, &names)?.as_bytes())
}

/// Huella de la clave del hub (64 hex al mostrarla).
pub fn pin(home: &Path) -> io::Result<[u8; 32]> {
    let cert = read_cert(home).ok_or_else(|| {
        io::Error::new(
            ErrorKind::NotFound,
            tr!(
                "the hub has no certificate yet: run `rede hub` once",
                "el hub aún no tiene certificado: arráncalo una vez con `rede hub`"
            ),
        )
    })?;
    cert_pin(&cert)
}

pub fn acceptor(home: &Path) -> io::Result<TlsAcceptor> {
    let cert = read_cert(home).ok_or_else(|| {
        io::Error::new(
            ErrorKind::NotFound,
            tr!("hub-cert.pem is missing", "falta hub-cert.pem"),
        )
    })?;
    let key = KeyPair::from_pem(&fs::read_to_string(home.join(KEY))?).map_err(other)?;
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der()));
    let mut config = rustls::ServerConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .map_err(other)?
        .with_no_client_auth()
        .with_single_cert(vec![cert], key)
        .map_err(other)?;
    // Sin AES manda el orden del hub; si no, el del cliente, como siempre.
    config.ignore_client_order = !has_aes();
    Ok(TlsAcceptor::from(Arc::new(config)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn si_se_pierde_la_clave_se_renueva_el_certificado() {
        let t = tempfile::tempdir().unwrap();
        ensure(t.path(), &[]).unwrap();
        let old = pin(t.path()).unwrap();
        fs::remove_file(t.path().join(KEY)).unwrap();
        ensure(t.path(), &[]).unwrap();
        assert_ne!(old, pin(t.path()).unwrap());
        acceptor(t.path()).unwrap(); // clave y certificado vuelven a casar
    }

    #[test]
    #[allow(deprecated)]
    fn sin_aes_va_primero_chacha() {
        let mut suites = rustls::crypto::ring::default_provider().cipher_suites;
        let n = suites.len();
        chacha_first(&mut suites);
        assert!(format!("{:?}", suites[0].suite()).contains("CHACHA20"));
        assert_eq!(suites.len(), n);
    }

    #[test]
    fn la_clave_se_conserva_al_renovar() {
        let t = tempfile::tempdir().unwrap();
        ensure(t.path(), &["pi.local".into()]).unwrap();
        let first = pin(t.path()).unwrap();
        let cert1 = fs::read(t.path().join(CERT)).unwrap();
        // Mismos nombres: no se toca.
        ensure(t.path(), &["pi.local".into()]).unwrap();
        assert_eq!(cert1, fs::read(t.path().join(CERT)).unwrap());
        // Un nombre nuevo: certificado nuevo, misma clave, misma huella.
        ensure(t.path(), &["pi.local".into(), "casa.lan".into()]).unwrap();
        assert_ne!(cert1, fs::read(t.path().join(CERT)).unwrap());
        assert_eq!(first, pin(t.path()).unwrap());
        let cert = read_cert(t.path()).unwrap();
        assert!(cert_covers(
            &cert,
            &["casa.lan".into(), "127.0.0.1".into(), "localhost".into()]
        ));
        assert!(!cert_covers(&cert, &["otro.example".into()]));
        acceptor(t.path()).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(t.path().join(KEY))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }
    }
}
