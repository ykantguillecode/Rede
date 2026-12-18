//! La contraseña del hub, si se pide recordarla, va al llavero del sistema (Llavero de macOS,
//! Credenciales de Windows, Secret Service en Linux), nunca a un archivo de Rede.
//!
//! Se guarda por la huella del hub: solo se envía a quien demuestre tener esa misma clave TLS.
//! Son llamadas que esperan (pueden pedir desbloquear el llavero): fuera del hilo de la interfaz.

use keyring::{Entry, Error};

const SERVICE: &str = "rede";

fn entry(pin: &[u8; 32]) -> Result<Entry, Error> {
    let account: String = pin.iter().map(|b| format!("{b:02x}")).collect();
    Entry::new(SERVICE, &account)
}

pub fn save(pin: &[u8; 32], password: &str) -> Result<(), Error> {
    entry(pin)?.set_password(password)
}

/// `None`: no hay nada guardado, o aquí no hay llavero.
pub fn read(pin: &[u8; 32]) -> Option<String> {
    entry(pin).ok()?.get_password().ok()
}

pub fn forget(pin: &[u8; 32]) {
    if let Ok(entry) = entry(pin) {
        let _ = entry.delete_credential();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Toca el llavero de verdad (puede pedir que se desbloquee), así que se lanza a mano:
    /// `cargo test -p rede-app -- --ignored`.
    #[test]
    #[ignore]
    fn el_llavero_guarda_lee_y_olvida() {
        let pin = [0xEE; 32];
        save(&pin, "prueba-ñ-123").unwrap();
        assert_eq!(read(&pin).as_deref(), Some("prueba-ñ-123"));
        forget(&pin);
        assert_eq!(read(&pin), None);
    }
}
