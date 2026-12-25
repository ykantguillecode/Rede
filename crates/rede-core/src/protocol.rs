//! Todo lo que viaja entre el hub y quien habla con él: mensajes, rutas, cabeceras y límites.
//! Lo que tiene que coincidir en los dos lados vive aquí y en ningún otro sitio.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::time::Duration;

/// El WebSocket del agente.
pub const AGENT_PATH: &str = "/api/agent";
/// El WebSocket del emparejamiento con código y contraseña.
pub const PAIR_PATH: &str = "/api/pair";
/// Emparejamiento solo con código: desde el propio equipo del hub.
pub const JOIN_PATH: &str = "/api/join";
/// La lista de equipos, y la de archivos de uno en `{FILES_PATH}/{equipo}`.
pub const DEVICES_PATH: &str = "/api/devices";
pub const FILES_PATH: &str = "/api/files";
/// El navegador descarga en `{DOWNLOAD_PATH}/{equipo}/{carpeta}/{ruta}`.
pub const DOWNLOAD_PATH: &str = "/dl";
/// El agente entrega un archivo en `{UPLOAD_PATH}/{req_id}`.
pub const UPLOAD_PATH: &str = "/upload";

/// La app pide en `{DIRECT_PATH}/{equipo}/{carpeta}/{ruta}` hablar con el agente sin intermediario,
/// y entra en él por `{DIRECT_AGENT_PATH}/{pedido}`.
pub const DIRECT_PATH: &str = "/api/direct";
pub const DIRECT_AGENT_PATH: &str = "/direct";

/// Quien envía hace `POST {SEND_PATH}/{equipo}/{nombre}` con `SEND_HEADER`.
pub const SEND_PATH: &str = "/api/send";
pub const SEND_HEADER: &str = "x-rede-send";
/// El equipo que recibe recoge el archivo con `GET {INBOX_PATH}/{req_id}`.
pub const INBOX_PATH: &str = "/inbox";
/// Con qué puede contestar quien recibe: lo quiero, no admito, ocupado, no cabe.
pub const INBOX_STATUSES: [u16; 4] = [200, 403, 429, 507];

/// En qué quedó el pedido; el hub solo acepta estos.
pub const STATUS_HEADER: &str = "x-rede-status";
pub const UPLOAD_STATUSES: [u16; 6] = [200, 206, 403, 404, 416, 503];

/// Sin noticias durante este tiempo, la conexión se da por muerta.
pub const DEAD_AFTER: Duration = Duration::from_secs(35);
/// El mensaje más grande del WebSocket del agente, y lo que deja para el índice.
pub const MAX_MESSAGE: usize = 32 << 20;
pub const MAX_INDEX: usize = MAX_MESSAGE - (2 << 20);
/// El mensaje más grande de un emparejamiento.
pub const MAX_PAIR: usize = 4096;

/// Un equipo tal como lo cuenta `DEVICES_PATH`.
#[derive(Serialize, Deserialize, Debug)]
pub struct DeviceView {
    pub name: String,
    pub online: bool,
    pub last_seen: u64,
    /// Cambia solo cuando cambia la lista de archivos.
    #[serde(default)]
    pub hash: String,
    /// Conectado y aceptando archivos ahora mismo.
    #[serde(default)]
    pub inbox: bool,
    /// Carpeta -> cuántos archivos tiene. La lista entera va aparte.
    pub shares: BTreeMap<String, usize>,
}

pub type Shares = BTreeMap<String, Vec<FileEntry>>;

#[derive(Serialize, Deserialize, Debug, PartialEq, Clone)]
pub struct FileEntry {
    pub path: String,
    pub size: u64,
    pub mtime: i64,
}

#[derive(Serialize, Deserialize, Debug, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentMsg {
    /// Primer mensaje de cada conexión. El nombre del equipo no viaja: el hub lo saca del pase.
    Hello {
        hash: String,
        /// Admite archivos de otros equipos ahora mismo.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        inbox: bool,
        /// Sabe atender bajadas directas.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        direct: bool,
    },
    /// "Sigo aquí, y la huella de mi índice es esta".
    Beat {
        hash: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        inbox: bool,
    },
    Index {
        hash: String,
        shares: Shares,
    },
    /// Respuesta a `HubMsg::Direct`: en qué puerto espera (0: no puede) y la huella de su clave.
    /// Solo se manda como respuesta: un hub anterior no conoce este mensaje.
    Direct {
        req_id: String,
        port: u16,
        pin: String,
    },
    /// En qué quedó un `Push`: 201 guardado como `name`; cualquier otra cosa, no.
    Received {
        req_id: String,
        status: u16,
        #[serde(default)]
        name: String,
    },
}

#[derive(Serialize, Deserialize, Debug, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HubMsg {
    /// "No tengo el índice con esa huella, mándamelo".
    NeedIndex,
    /// "Súbeme este archivo a `/upload/{req_id}`".
    Fetch(Fetch),
    /// "Van a bajar esto de ti directamente": solo a quien anuncia `direct`.
    Direct(Fetch),
    /// "Te mandan un archivo: recógelo en `{INBOX_PATH}/{req_id}`". Solo a quien admite.
    Push(Push),
}

#[derive(Serialize, Deserialize, Debug, PartialEq)]
pub struct Push {
    pub req_id: String,
    /// El que puso quien envía: quien recibe lo limpia antes de usarlo.
    pub name: String,
    pub size: u64,
}

#[derive(Serialize, Deserialize, Debug, PartialEq, Clone)]
pub struct Fetch {
    pub req_id: String,
    pub share: String,
    pub path: String,
    /// La cabecera `Range` del navegador tal cual. La interpreta el agente, que sabe el tamaño.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub range: Option<String>,
    /// La etiqueta del archivo que ya se tiene a medias: si ha cambiado, se manda entero.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub if_range: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formato_en_el_cable() {
        for (msg, json) in [
            (
                AgentMsg::Hello {
                    hash: "a3".into(),
                    inbox: false,
                    direct: false,
                },
                r#"{"type":"hello","hash":"a3"}"#,
            ),
            (
                AgentMsg::Beat {
                    hash: "a3".into(),
                    inbox: false,
                },
                r#"{"type":"beat","hash":"a3"}"#,
            ),
            (
                AgentMsg::Index {
                    hash: "a3".into(),
                    shares: Shares::new(),
                },
                r#"{"type":"index","hash":"a3","shares":{}}"#,
            ),
        ] {
            assert_eq!(serde_json::to_string(&msg).unwrap(), json);
            assert_eq!(serde_json::from_str::<AgentMsg>(json).unwrap(), msg);
        }
        let beat = AgentMsg::Beat {
            hash: "a3".into(),
            inbox: true,
        };
        let json = r#"{"type":"beat","hash":"a3","inbox":true}"#;
        assert_eq!(serde_json::to_string(&beat).unwrap(), json);
        let push = HubMsg::Push(Push {
            req_id: "a1".into(),
            name: "x.pdf".into(),
            size: 7,
        });
        let json = r#"{"type":"push","req_id":"a1","name":"x.pdf","size":7}"#;
        assert_eq!(serde_json::to_string(&push).unwrap(), json);
        assert_eq!(serde_json::from_str::<HubMsg>(json).unwrap(), push);
        assert_eq!(
            serde_json::to_string(&HubMsg::NeedIndex).unwrap(),
            r#"{"type":"need_index"}"#
        );
        let fetch = HubMsg::Fetch(Fetch {
            req_id: "x7".into(),
            share: "docs".into(),
            path: "sub/canción.mp3".into(),
            range: None,
            if_range: None,
        });
        let json = r#"{"type":"fetch","req_id":"x7","share":"docs","path":"sub/canción.mp3"}"#;
        assert_eq!(serde_json::to_string(&fetch).unwrap(), json);
        assert_eq!(serde_json::from_str::<HubMsg>(json).unwrap(), fetch);
    }
}
