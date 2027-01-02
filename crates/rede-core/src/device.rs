//! Los archivos con los que este equipo recuerda a qué hub pertenece. Los escribe el agente y
//! los leen la app, la CLI y el arranque automático.

use crate::config::{self, write_atomic};
use crate::{auth, tr};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

/// Lo que este equipo recibió al emparejarse. Vive en `agent.json` (permisos 0600).
#[derive(Serialize, Deserialize)]
pub struct Key {
    /// A este hub, y solo a este, se le manda el pase.
    pub hub: String,
    pub token: String,
    /// Huella (hex) de la clave pública del hub, fijada al emparejar.
    pub hub_pin: String,
}

fn key_file(home: &Path) -> PathBuf {
    home.join("agent.json")
}

pub fn paired(home: &Path) -> bool {
    key_file(home).exists()
}

impl Key {
    pub fn load(home: &Path) -> io::Result<Key> {
        let bytes = fs::read(key_file(home)).map_err(|e| match e.kind() {
            ErrorKind::NotFound => io::Error::new(
                ErrorKind::NotFound,
                tr!(
                    "this device is not paired: run `rede invite` on the hub and `rede join <hub-address>` here",
                    "este equipo no está emparejado: en el hub `rede invite` y aquí `rede join <dirección-del-hub>`"
                ),
            ),
            _ => e,
        })?;
        serde_json::from_slice(&bytes).map_err(|e| {
            io::Error::new(
                ErrorKind::InvalidData,
                tr!("agent.json is invalid or predates HTTPS ({e}): pair again with `rede join`", "agent.json no es válido o es de antes de HTTPS ({e}): vuelve a emparejar con `rede join`"),
            )
        })
    }

    pub fn save(&self, home: &Path) -> io::Result<()> {
        let _lock = config::lock(home)?;
        write_atomic(&key_file(home), &serde_json::to_vec(self)?)
    }

    pub fn pin(&self) -> io::Result<[u8; 32]> {
        auth::from_hex32(self.hub_pin.trim()).ok_or_else(|| {
            io::Error::new(
                ErrorKind::InvalidData,
                tr!(
                    "invalid fingerprint: it is 64 hexadecimal characters",
                    "huella no válida: son 64 caracteres hexadecimales"
                ),
            )
        })
    }
}

/// Lo último que ha contado el agente sobre su conexión; la app lo enseña.
pub fn status_file(home: &Path) -> PathBuf {
    home.join("agent-status.txt")
}

/// Lo que el agente deja escrito para `rede status` (0600): así no hace falta abrir ningún puerto.
#[derive(Serialize, Deserialize, PartialEq, Clone)]
pub struct Report {
    pub version: String,
    pub hub: String,
    pub connected: bool,
    /// Cuándo arrancó el agente (segundos Unix).
    pub started: u64,
    pub shares: usize,
    pub files: usize,
    pub inbox: bool,
    pub free_inbox: Option<u64>,
    pub queued: u32,
}

pub fn report_file(home: &Path) -> PathBuf {
    home.join("agent-status.json")
}
