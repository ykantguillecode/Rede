//! Piezas de seguridad que comparten hub y agente.

use crate::tr;
use sha2::{Digest, Sha256};
use std::io;
use subtle::ConstantTimeEq;

pub fn random_bytes<const N: usize>() -> io::Result<[u8; N]> {
    let mut buf = [0u8; N];
    getrandom::fill(&mut buf).map_err(|e| io::Error::other(e.to_string()))?;
    Ok(buf)
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// 256 bits aleatorios en hexadecimal: sirve de token o de identificador de sesión.
pub fn random_hex32() -> io::Result<String> {
    Ok(hex(&random_bytes::<32>()?))
}

pub fn sha256(s: &str) -> [u8; 32] {
    Sha256::digest(s.as_bytes()).into()
}

/// Los pases se guardan como huella (hash): si alguien lee el archivo, no puede usarlos.
pub fn sha256_hex(s: &str) -> String {
    hex(&sha256(s))
}

pub fn from_hex32(s: &str) -> Option<[u8; 32]> {
    let mut out = [0u8; 32];
    if s.len() != 64 || !s.is_ascii() {
        return None;
    }
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&s[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(out)
}

/// Comparación que tarda lo mismo acierte o falle, para que nadie pueda adivinar un
/// pase midiendo cuánto tarda en decir que no.
pub fn same(a: &[u8], b: &[u8]) -> bool {
    a.ct_eq(b).into()
}

/// Huella (SHA-256) de la clave pública de un certificado. Se fija la clave y no el certificado:
/// así el hub puede renovar el certificado (nuevas IPs, caducidad) sin que los agentes lo rechacen.
pub fn cert_pin(cert_der: &[u8]) -> io::Result<[u8; 32]> {
    let der = rustls_pki_types::CertificateDer::from(cert_der);
    let cert = webpki::EndEntityCert::try_from(&der).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            tr!("invalid certificate: {e}", "certificado no válido: {e}"),
        )
    })?;
    Ok(spki_pin(cert.subject_public_key_info().as_ref()))
}

/// Huella de una clave pública ya en formato SPKI (DER).
pub fn spki_pin(spki: &[u8]) -> [u8; 32] {
    Sha256::digest(spki).into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pases() {
        let a = random_hex32().unwrap();
        assert_eq!(a.len(), 64);
        assert_ne!(a, random_hex32().unwrap());
        assert_eq!(hex(&from_hex32(&a).unwrap()), a);
        assert_eq!(from_hex32("zz"), None);
        assert_eq!(from_hex32(&"é".repeat(32)), None);
        assert!(same(&sha256("a"), &sha256("a")));
        assert!(!same(&sha256("a"), &sha256("b")));
        assert!(!same(b"a", b"ab"));
        assert_eq!(
            sha256_hex("abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
