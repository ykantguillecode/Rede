//! Lo que se dicen el agente y el hub.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub type Shares = BTreeMap<String, Vec<FileEntry>>;

#[derive(Serialize, Deserialize, Debug, PartialEq, Clone)]
pub struct FileEntry {
    pub path: String,
    pub size: u64,
    pub mtime: i64,
}

#[derive(Serialize, Deserialize, Debug, PartialEq, Clone)]
pub struct Beat {
    pub name: String,
    pub shares: Shares,
}
