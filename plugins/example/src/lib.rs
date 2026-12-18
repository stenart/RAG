//! Minimal external plugin. One configured message, with no host capabilities.
use serde_json::Value;
use sha2::{Digest, Sha256};
use source_sdk::{Batch, Item};

fn note(settings: &str) -> Result<(Item, Vec<u8>), String> {
    let settings: Value = serde_json::from_str(settings).map_err(|_| "invalid settings")?;
    let message = settings["settings"]["message"]
        .as_str()
        .or_else(|| settings["message"].as_str())
        .filter(|s| !s.trim().is_empty())
        .ok_or("configure settings.message")?;
    let item = Item {
        id: "note".into(),
        title: "Example note".into(),
        location: "Example note".into(),
        url: "https://example.invalid/note".into(),
        revision: format!("{:x}", Sha256::digest(message.as_bytes())),
        format: "text".into(),
        size: Some(message.len() as u64),
        data: serde_json::json!({}),
    };
    Ok((item, message.as_bytes().to_vec()))
}

pub fn enumerate(settings: &str, cursor: &str) -> Result<String, String> {
    if !cursor.is_empty() {
        return Err("unexpected cursor".into());
    }
    Batch {
        items: vec![note(settings)?.0],
        cursor: String::new(),
    }
    .to_json()
}

pub fn fetch(settings: &str, item: &str) -> Result<Vec<u8>, String> {
    let (expected, bytes) = note(settings)?;
    if Item::from_json(item)? != expected {
        return Err("unexpected source item".into());
    }
    Ok(bytes)
}

#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
mod component {
    wit_bindgen::generate!({path: "../wit", world: "plugin"});
    use exports::rust_rag::source::source::{Document, Guest};

    struct Example;
    impl Guest for Example {
        fn enumerate(settings: String, cursor: String) -> Result<String, String> {
            super::enumerate(&settings, &cursor)
        }

        fn fetch(settings: String, item: String) -> Result<Document, String> {
            let body = super::fetch(&settings, &item)?;
            Ok(Document {
                item,
                body,
                stale: false,
            })
        }
    }

    export!(Example);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_message_determines_revision() {
        let config = r#"{"settings":{"message":"hello"}}"#;
        let batch: Batch = serde_json::from_str(&enumerate(config, "").unwrap()).unwrap();
        let item = batch.items[0].to_json().unwrap();
        assert_eq!(fetch(config, &item).unwrap(), b"hello");
        assert!(fetch(r#"{"settings":{"message":"changed"}}"#, &item).is_err());
    }
}
