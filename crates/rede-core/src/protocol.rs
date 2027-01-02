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
/// El monitor: el hub y el estado de cada equipo.
pub const STATUS_PATH: &str = "/api/status";
/// El navegador descarga en `{DOWNLOAD_PATH}/{equipo}/{carpeta}/{ruta}`.
pub const DOWNLOAD_PATH: &str = "/dl";
/// El agente entrega un archivo en `{UPLOAD_PATH}/{req_id}`.
pub const UPLOAD_PATH: &str = "/upload";

/// La app pide en `{DIRECT_PATH}/{equipo}/{carpeta}/{ruta}` hablar con el agente sin intermediario,
/// y entra en él por `{DIRECT_AGENT_PATH}/{pedido}`.
pub const DIRECT_PATH: &str = "/api/direct";
pub const DIRECT_AGENT_PATH: &str = "/direct";
/// `POST /api/direct-send/{equipo}/{nombre}`: como `DIRECT_PATH`, para mandarle un archivo.
pub const DIRECT_SEND_PATH: &str = "/api/direct-send";

/// Versión del protocolo: 0 es 0.3.0 o anterior.
pub const PROTO: u16 = 8;

/// Maletines: quien actualiza hace `POST {BRIEFCASE_PATH}/{equipo}` (sesión y pase a la vez); el
/// otro equipo recoge la petición con `GET` en `{AGENT_BRIEFCASE_PATH}/{req_id}` y contesta con
/// `POST` en la misma ruta. El hub no mira ni guarda lo que pasa.
pub const BRIEFCASE_PATH: &str = "/api/briefcase";
pub const AGENT_BRIEFCASE_PATH: &str = "/agent/briefcase";

/// La huella BLAKE3 de un archivo compartido: `GET {HASH_PATH}/{equipo}/{carpeta}/{ruta}`.
pub const HASH_PATH: &str = "/api/hash";
/// Antes de enviar se pregunta cuánto tiene ya quien recibe: `POST {OFFER_PATH}/{equipo}`.
pub const OFFER_PATH: &str = "/api/offer";
/// Un envío reanudable: su identificador (32 hex minúsculas), por dónde sigue y cuánto mide.
pub const TRANSFER_HEADER: &str = "x-rede-transfer";
pub const OFFSET_HEADER: &str = "x-rede-offset";
pub const TOTAL_HEADER: &str = "x-rede-total";
/// El cuerpo de un envío reanudable acaba con los 32 bytes del BLAKE3 del archivo entero.
pub const HASH_TAIL: u64 = 32;

/// Un envío reanudable va por aquí y no por `SEND_PATH`: un hub anterior contesta 404 en vez de
/// guardar la huella del final dentro del archivo.
pub const RESUME_PATH: &str = "/api/resume";
/// La cola de envío: `POST {QUEUE_PATH}/{equipo}` apunta identificadores (sesión y pase del agente
/// a la vez) y `DELETE {QUEUE_PATH}/{id}` quita uno (el pase de quien lo apuntó).
pub const QUEUE_PATH: &str = "/api/queue";
/// La oferta y el envío de un agente: sin sesión, solo para lo que está apuntado en la cola.
pub const AGENT_OFFER_PATH: &str = "/agent/offer";
pub const AGENT_SEND_PATH: &str = "/agent/send";
/// Acompaña a un 403 cuando ese identificador ya no está en la cola: no se va a poder nunca.
pub const QUEUE_HEADER: &str = "x-rede-queue";

/// Buscar en el contenido: `GET {SEARCH_PATH}?q=...`.
pub const SEARCH_PATH: &str = "/api/search";

/// Un archivo que un equipo ha encontrado, con lo que hace falta para puntuarlo.
#[derive(Serialize, Deserialize, Debug, PartialEq, Clone)]
pub struct SearchHit {
    pub share: String,
    pub path: String,
    pub size: u64,
    pub mtime: i64,
    /// Palabras del documento.
    pub len: u32,
    /// Veces que sale cada término.
    pub tf: Vec<u32>,
}

/// Lo que contesta el hub a una búsqueda, lo mejor primero.
#[derive(Serialize, Deserialize, Debug, Default)]
pub struct SearchResults {
    pub hits: Vec<Located>,
    /// Equipos que han mirado en su índice, y los que no (apagados, antiguos o sin índice).
    pub searched: Vec<String>,
    pub skipped: Vec<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct Located {
    pub device: String,
    pub share: String,
    pub path: String,
    pub size: u64,
    pub mtime: i64,
}

/// ¿Es un identificador de envío? Acaba en un nombre de archivo: nada más que esto vale.
pub fn transfer_id_ok(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn is_zero(n: &u16) -> bool {
    *n == 0
}

/// El tablón de textos del hub: `GET`, `POST` (cuerpo = el texto) y `DELETE {NOTES_PATH}/{id}`.
pub const NOTES_PATH: &str = "/api/notes";

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Note {
    pub id: u64,
    pub text: String,
    /// Segundos desde 1970.
    pub at: u64,
}

/// `POST {COPY_PATH}/{equipo}/{carpeta}/{ruta}?to=…&name=…`: el hub copia a la bandeja de `to`.
pub const COPY_PATH: &str = "/api/copy";

/// Quien envía hace `POST {SEND_PATH}/{equipo}/{nombre}` con `SEND_HEADER`.
pub const SEND_PATH: &str = "/api/send";
pub const SEND_HEADER: &str = "x-rede-send";
/// El equipo que recibe recoge el archivo con `GET {INBOX_PATH}/{req_id}`.
pub const INBOX_PATH: &str = "/inbox";
/// Con qué puede contestar quien recibe: lo quiero, no admito, ocupado, no cabe.
pub const INBOX_STATUSES: [u16; 4] = [200, 403, 429, 507];

/// El BLAKE3 de un archivo pequeño que va entero, para no tener que preguntarlo aparte.
pub const HASH_HEADER: &str = "x-rede-blake3";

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
    /// Versión del protocolo de su agente (0 si está apagado o es antiguo).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub proto: u16,
    /// Carpeta -> cuántos archivos tiene. La lista entera va aparte.
    pub shares: BTreeMap<String, usize>,
    /// Su agente corre en el mismo equipo que el hub. Lo decide la IP, nunca el nombre.
    #[serde(default)]
    pub on_hub: bool,
}

/// Lo que un agente cuenta de sí mismo al conectar.
#[derive(Serialize, Deserialize, Debug, PartialEq, Clone, Default)]
#[serde(default)]
pub struct AgentInfo {
    pub version: String,
    pub os: String,
    pub arch: String,
}

/// Lo que va con cada latido.
#[derive(Serialize, Deserialize, Debug, PartialEq, Clone, Default)]
#[serde(default)]
pub struct AgentStats {
    /// Libre en el disco de la bandeja de entrada, si está encendida.
    pub free_inbox: Option<u64>,
    /// Segundos que lleva el agente en marcha.
    pub uptime: u64,
    /// Envíos en la cola.
    pub queued: u32,
}

#[derive(Serialize, Deserialize, Debug, PartialEq, Clone, Copy)]
#[serde(rename_all = "snake_case")]
pub enum Presence {
    Online,
    /// Conectado, pero ha fallado algún latido.
    Silent,
    /// Conectado con un agente que no cuenta su estado (anterior a la 0.6.0).
    Old,
    Off,
}

#[derive(Serialize, Deserialize, Debug)]
pub struct DeviceStatus {
    #[serde(flatten)]
    pub device: DeviceView,
    pub state: Presence,
    #[serde(default)]
    pub info: Option<AgentInfo>,
    #[serde(default)]
    pub stats: Option<AgentStats>,
    #[serde(default)]
    pub latency_ms: Option<u32>,
    /// Apagado, y el hub sabe cómo intentar despertarlo (Wake-on-LAN).
    #[serde(default)]
    pub wake: bool,
    /// Cambios de las últimas 24 h: (cuándo, si quedó conectado).
    #[serde(default)]
    pub history: Vec<(u64, bool)>,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct HubStatus {
    pub version: String,
    pub uptime: u64,
    pub free: Option<u64>,
    /// Descargas y envíos que pasan ahora por el hub.
    pub transfers: usize,
}

#[derive(Serialize, Deserialize, Debug)]
pub struct Status {
    pub hub: HubStatus,
    pub devices: Vec<DeviceStatus>,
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
        #[serde(default, skip_serializing_if = "is_zero")]
        proto: u16,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        info: Option<AgentInfo>,
    },
    /// "Sigo aquí, y la huella de mi índice es esta".
    Beat {
        hash: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        inbox: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stats: Option<AgentStats>,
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
    /// Respuesta a `HubMsg::Hash` y `HubMsg::Offer`. Solo se manda como respuesta.
    Answer {
        req_id: String,
        answer: Answer,
    },
}

#[derive(Serialize, Deserialize, Debug, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Answer {
    /// 200 con la huella; 202 la está calculando; 403, 404 o 503 no.
    Hash {
        status: u16,
        #[serde(default)]
        etag: String,
        #[serde(default)]
        blake3: String,
    },
    /// 200 mándalo desde `offset`; 208 ya llegó y se llama `name`; 403, 429 o 507 no.
    Have {
        status: u16,
        #[serde(default)]
        offset: u64,
        #[serde(default)]
        name: String,
    },
    /// 200 con lo encontrado; 404 no indexa; 503 ahora no puede.
    Search {
        status: u16,
        #[serde(default)]
        docs: u64,
        #[serde(default)]
        df: Vec<u64>,
        #[serde(default)]
        hits: Vec<SearchHit>,
    },
}

/// "Te quiero mandar esto": `stamp` es la etiqueta de la versión del archivo de origen.
#[derive(Serialize, Deserialize, Debug, PartialEq, Clone)]
pub struct Offer {
    pub id: String,
    pub name: String,
    pub size: u64,
    pub stamp: String,
}

/// Un envío que se puede cortar y seguir.
#[derive(Serialize, Deserialize, Debug, PartialEq, Clone)]
pub struct Resume {
    pub id: String,
    pub offset: u64,
    pub total: u64,
}

#[derive(Serialize, Deserialize, Debug, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HubMsg {
    /// "No tengo el índice con esa huella, mándamelo".
    NeedIndex,
    /// "Súbeme este archivo a `/upload/{req_id}`".
    Fetch(Fetch),
    /// Como `Fetch`, pero sube una miniatura JPEG de la foto. Solo a `proto >= 8`.
    Thumb(Fetch),
    /// "Van a bajar esto de ti directamente": solo a quien anuncia `direct`.
    Direct(Fetch),
    /// "Te van a mandar esto directamente": solo a quien admite, anuncia `direct` y `proto >= 8`.
    Accept(Push),
    /// "Te mandan un archivo: recógelo en `{INBOX_PATH}/{req_id}`". Solo a quien admite.
    Push(Push),
    /// "¿Qué huella tiene este archivo?". Solo a quien anuncia `proto` 4 o más.
    Hash(Fetch),
    /// "¿Cuánto tienes ya de esto?". Solo a quien anuncia `proto` 4 o más.
    Offer { req_id: String, offer: Offer },
    /// "`device` ya puede recibir lo que tienes en la cola". Solo a quien anuncia `proto` 5 o más.
    Ready { device: String },
    /// "¿Qué tienes sobre esto?". Solo a quien anuncia `proto` 6 o más.
    Search { req_id: String, query: String },
    /// "`from` pide algo de un maletín: recógelo en `{AGENT_BRIEFCASE_PATH}/{req_id}`". Solo a
    /// quien anuncia `proto` 7 o más.
    Briefcase { req_id: String, from: String },
}

#[derive(Serialize, Deserialize, Debug, PartialEq)]
pub struct Push {
    pub req_id: String,
    /// El que puso quien envía: quien recibe lo limpia antes de usarlo.
    pub name: String,
    pub size: u64,
    /// Con esto, `size` es lo que queda más la huella del final.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume: Option<Resume>,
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
                    proto: 0,
                    info: None,
                },
                r#"{"type":"hello","hash":"a3"}"#,
            ),
            (
                AgentMsg::Beat {
                    hash: "a3".into(),
                    inbox: false,
                    stats: None,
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
            stats: None,
        };
        let json = r#"{"type":"beat","hash":"a3","inbox":true}"#;
        assert_eq!(serde_json::to_string(&beat).unwrap(), json);
        // Lo de la 0.6.0: campos nuevos, y lo que les falte se queda a cero.
        let json = r#"{"type":"hello","hash":"a3","info":{"version":"0.6.0"}}"#;
        let AgentMsg::Hello { info, .. } = serde_json::from_str(json).unwrap() else {
            panic!("no es un hello");
        };
        assert_eq!(info.unwrap().os, "");
        let json = r#"{"type":"beat","hash":"a3","stats":{"uptime":5,"nuevo":1}}"#;
        let AgentMsg::Beat { stats, .. } = serde_json::from_str(json).unwrap() else {
            panic!("no es un beat");
        };
        assert_eq!(stats.unwrap().uptime, 5);
        let old = r#"{"name":"a","online":false,"last_seen":1,"shares":{}}"#;
        assert!(!serde_json::from_str::<DeviceView>(old).unwrap().on_hub);

        let push = HubMsg::Push(Push {
            req_id: "a1".into(),
            name: "x.pdf".into(),
            size: 7,
            resume: None,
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

        // Lo de la 0.4.0.
        let answer = AgentMsg::Answer {
            req_id: "a1".into(),
            answer: Answer::Have {
                status: 200,
                offset: 5,
                name: String::new(),
            },
        };
        let json = r#"{"type":"answer","req_id":"a1","answer":{"kind":"have","status":200,"offset":5,"name":""}}"#;
        assert_eq!(serde_json::to_string(&answer).unwrap(), json);
        assert_eq!(serde_json::from_str::<AgentMsg>(json).unwrap(), answer);
        let json = r#"{"type":"push","req_id":"a1","name":"x","size":39,"resume":{"id":"ab","offset":0,"total":7}}"#;
        let HubMsg::Push(push) = serde_json::from_str(json).unwrap() else {
            panic!("no es un push");
        };
        assert_eq!(push.resume.unwrap().total, 7);
        let id = "0123456789abcdef".repeat(2);
        assert!(transfer_id_ok(&id));
        for bad in ["../x", "ab", &id.to_uppercase(), &format!("{id}0")] {
            assert!(!transfer_id_ok(bad), "{bad}");
        }
    }
}
