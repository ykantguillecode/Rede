//! Conexión TLS al hub. No se usa ninguna autoridad de certificados: el agente fija la huella de la
//! clave pública del hub al emparejarse (`rede join`) y desde entonces solo habla con quien la tenga.

use rede_core::auth::cert_pin;
use rede_core::tr;
use rustls::SignatureScheme;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{CertificateError, DigitallySignedStruct, Error as TlsError};
use std::collections::HashMap;
use std::io::{self, ErrorKind};
use std::sync::{Arc, LazyLock, Mutex, OnceLock, PoisonError};
use std::time::Duration;
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;

// ring no trae intercambio de claves post-cuántico (por eso está marcado obsoleto); aquí no hace falta.
#[allow(deprecated)]
pub(crate) fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    #[cfg_attr(not(target_arch = "aarch64"), allow(unused_mut))]
    let mut provider = rustls::crypto::ring::default_provider();
    // Sin instrucciones AES (Raspberry Pi 4), ChaCha20 es varias veces más rápido.
    #[cfg(target_arch = "aarch64")]
    if !std::arch::is_aarch64_feature_detected!("aes") {
        provider
            .cipher_suites
            .sort_by_key(|s| !format!("{:?}", s.suite()).contains("CHACHA20"));
    }
    Arc::new(provider)
}

/// Acepta un único certificado: el que tiene la clave pública fijada. Sigue comprobando que el hub
/// firma el apretón de manos (si no, valdría con repetir el certificado, que es público).
#[derive(Debug)]
struct Pin {
    want: Option<[u8; 32]>,
    seen: Arc<OnceLock<[u8; 32]>>,
    provider: Arc<rustls::crypto::CryptoProvider>,
}

impl ServerCertVerifier for Pin {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp: &[u8],
        _now: UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, TlsError> {
        let pin = cert_pin(end_entity).map_err(|e| TlsError::General(e.to_string()))?;
        let _ = self.seen.set(pin);
        match self.want {
            Some(want) if want != pin => Err(TlsError::InvalidCertificate(
                CertificateError::ApplicationVerificationFailure,
            )),
            _ => Ok(rustls::client::danger::ServerCertVerified::assertion()),
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

fn config(verifier: Pin) -> io::Result<Arc<rustls::ClientConfig>> {
    let config = rustls::ClientConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .map_err(io::Error::other)?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_no_client_auth();
    Ok(Arc::new(config))
}

/// Una configuración por huella, para reanudar sesiones TLS: la segunda conexión se ahorra el
/// certificado y su firma. Al reanudar no se llama a `verify_server_cert`, así que **nunca** se
/// comparte entre huellas: lo guardado aquí solo puede venir de quien ya demostró tener esa clave.
fn pinned(want: [u8; 32]) -> io::Result<Arc<rustls::ClientConfig>> {
    static CACHE: LazyLock<Mutex<HashMap<[u8; 32], Arc<rustls::ClientConfig>>>> =
        LazyLock::new(Default::default);
    let mut cache = CACHE.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(config) = cache.get(&want) {
        return Ok(config.clone());
    }
    // Las bajadas directas traen una huella nueva cada vez que el agente arranca: con tope.
    if cache.len() >= 64 {
        cache.clear();
    }
    let new = config(Pin {
        want: Some(want),
        seen: Arc::default(),
        provider: provider(),
    })?;
    cache.insert(want, new.clone());
    Ok(new)
}

/// Abre TCP + TLS con el hub (`host:puerto`). Con `want`, solo acepta esa clave; sin él, acepta
/// cualquiera y devuelve su huella (solo para emparejar, donde se comprueba antes de enviar nada).
pub async fn connect(
    host_port: &str,
    want: Option<[u8; 32]>,
) -> io::Result<(TlsStream<TcpStream>, [u8; 32])> {
    let (host, _) = host_port.rsplit_once(':').ok_or_else(|| {
        io::Error::new(
            ErrorKind::InvalidInput,
            tr!(
                "missing port: use address:port",
                "falta el puerto: usa dirección:puerto"
            ),
        )
    })?;
    let host = host.trim_start_matches('[').trim_end_matches(']');
    let name = ServerName::try_from(host.to_owned()).map_err(|_| {
        io::Error::new(
            ErrorKind::InvalidInput,
            tr!("invalid address: {host}", "dirección no válida: {host}"),
        )
    })?;
    let tcp = timeout(Duration::from_secs(10), TcpStream::connect(host_port))
        .await
        .map_err(|_| {
            io::Error::new(
                ErrorKind::TimedOut,
                tr!(
                    "the hub is not responding at {host_port}",
                    "el hub no responde en {host_port}"
                ),
            )
        })?
        .map_err(|e| {
            io::Error::new(
                e.kind(),
                tr!(
                    "cannot connect to {host_port}: {e}",
                    "no puedo conectar con {host_port}: {e}"
                ),
            )
        })?;
    // Sin esto, cada petición pequeña espera decenas de milisegundos (algoritmo de Nagle).
    tcp.set_nodelay(true)?;
    let seen = Arc::new(OnceLock::new());
    let connector = TlsConnector::from(match want {
        Some(want) => pinned(want)?,
        // Sin huella (emparejar) no se guarda ni se reanuda nada.
        None => config(Pin {
            want,
            seen: seen.clone(),
            provider: provider(),
        })?,
    });
    let stream = timeout(Duration::from_secs(10), connector.connect(name, tcp)).await;
    match stream {
        Ok(Ok(s)) => {
            // Con huella pedida, haber llegado aquí es haberla demostrado (ahora o al abrir la
            // sesión que se reanuda).
            let pin = want.or_else(|| seen.get().copied()).ok_or_else(|| {
                io::Error::other(tr!(
                    "the hub sent no certificate",
                    "el hub no mandó certificado"
                ))
            })?;
            Ok((s, pin))
        }
        Ok(Err(e)) => match e.get_ref().and_then(|e| e.downcast_ref::<TlsError>()) {
            Some(TlsError::InvalidCertificate(
                CertificateError::ApplicationVerificationFailure,
            )) => Err(io::Error::new(
                ErrorKind::PermissionDenied,
                tr!(
                    "the hub identity has changed (it does not match the saved fingerprint). Either you reinstalled the hub or deleted its ~/.rede, or someone is impersonating it. To pair again: on the hub run `rede forget` and `rede invite`, and here `rede join <hub> --fingerprint <the fingerprint `rede invite` prints ON THE HUB>`. Do not accept a fingerprint you have not read on the hub itself. The access token was not sent.",
                    "el hub ha cambiado de identidad (no es el de la huella guardada). \
                     Puede ser que reinstalaras el hub o borraras su ~/.rede, pero también alguien que se hace pasar por él. \
                     Para volver a emparejar: en el hub `rede forget` y `rede invite`, y aquí `rede join <hub> --fingerprint <la huella que \
                     imprime `rede invite` EN EL HUB>`. No aceptes ninguna huella que no hayas leído en el propio hub. No se ha enviado el pase."
                ),
            )),
            _ => Err(io::Error::new(
                e.kind(),
                tr!(
                    "TLS failure with {host_port}: {e}",
                    "fallo TLS con {host_port}: {e}"
                ),
            )),
        },
        Err(_) => Err(io::Error::new(
            ErrorKind::TimedOut,
            tr!(
                "the hub does not complete TLS at {host_port}",
                "el hub no completa el TLS en {host_port}"
            ),
        )),
    }
}
