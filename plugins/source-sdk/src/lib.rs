//! Shared JSON types for authors of Rust source plugins. No imports or I/O.
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Item {
    /// Stable, unique within one configured source instance.
    pub id: String,
    /// Opaque version, e.g. a content hash.
    pub revision: String,
    pub url: String,
    pub title: String,
    pub location: String,
    /// UTF-8 "text" or the file extension for a host document reader.
    pub format: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    /// Additional public metadata to pass to fetch. Never put secrets here.
    #[serde(default)]
    pub data: Value,
}

impl Item {
    pub fn from_json(json: &str) -> Result<Self, String> {
        serde_json::from_str(json).map_err(|_| "invalid source item".into())
    }

    pub fn to_json(&self) -> Result<String, String> {
        serde_json::to_string(self).map_err(|_| "cannot encode source item".into())
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Batch {
    pub items: Vec<Item>,
    /// Empty when the entire listing is complete.
    pub cursor: String,
}

impl Batch {
    pub fn to_json(&self) -> Result<String, String> {
        serde_json::to_string(self).map_err(|_| "cannot encode source batch".into())
    }
}
