//! Lo que se dicen el agente y el hub por el WebSocket.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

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
    /// Primer mensaje de cada conexión.
    Hello {
        name: String,
        hash: String,
    },
    /// "Sigo aquí, y la huella de mi índice es esta".
    Beat {
        hash: String,
    },
    Index {
        hash: String,
        shares: Shares,
    },
}

#[derive(Serialize, Deserialize, Debug, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HubMsg {
    /// "No tengo el índice con esa huella, mándamelo".
    NeedIndex,
    /// "Súbeme este archivo a `/upload/{req_id}`".
    Fetch(Fetch),
}

#[derive(Serialize, Deserialize, Debug, PartialEq)]
pub struct Fetch {
    pub req_id: String,
    pub share: String,
    pub path: String,
    /// La cabecera `Range` del navegador tal cual. La interpreta el agente, que sabe el tamaño.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub range: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formato_en_el_cable() {
        for (msg, json) in [
            (
                AgentMsg::Hello {
                    name: "mac".into(),
                    hash: "a3".into(),
                },
                r#"{"type":"hello","name":"mac","hash":"a3"}"#,
            ),
            (
                AgentMsg::Beat { hash: "a3".into() },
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
        assert_eq!(
            serde_json::to_string(&HubMsg::NeedIndex).unwrap(),
            r#"{"type":"need_index"}"#
        );
        let fetch = HubMsg::Fetch(Fetch {
            req_id: "x7".into(),
            share: "docs".into(),
            path: "sub/canción.mp3".into(),
            range: None,
        });
        let json = r#"{"type":"fetch","req_id":"x7","share":"docs","path":"sub/canción.mp3"}"#;
        assert_eq!(serde_json::to_string(&fetch).unwrap(), json);
        assert_eq!(serde_json::from_str::<HubMsg>(json).unwrap(), fetch);
    }
}
