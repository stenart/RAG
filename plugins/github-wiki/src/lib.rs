//! A GitHub Wiki is a separate .wiki.git repository. The host grants an
//! immutable tree and read-only access to the regular files in that tree.
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use serde::Deserialize;
use source_sdk::{Batch, Item};

const SEGMENT: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

#[derive(Deserialize)]
struct Settings {
    repository: String,
}

#[derive(Deserialize)]
struct Entry {
    path: String,
    revision: String,
    size: u64,
}

fn page(repo: &str, entry: Entry) -> Result<Option<Item>, String> {
    if entry.path.chars().any(|c| c.is_control() || c == '\\')
        || entry.path.split('/').any(|p| matches!(p, "" | "." | ".."))
        || entry.revision.is_empty()
    {
        return Err("invalid wiki tree entry".into());
    }
    let Some((slug, extension)) = entry.path.rsplit_once('.') else {
        return Ok(None);
    };
    let allowed = matches!(
        extension.to_ascii_lowercase().as_str(),
        "md" | "markdown"
            | "mdown"
            | "mkd"
            | "mkdn"
            | "mdwn"
            | "mdtext"
            | "rst"
            | "asciidoc"
            | "adoc"
            | "asc"
            | "textile"
            | "org"
            | "creole"
            | "mediawiki"
            | "wiki"
            | "rdoc"
            | "pod"
            | "txt"
    );
    if !allowed || slug.split('/').any(|s| matches!(s, "" | "." | "..")) {
        return Ok(None);
    }
    let title = slug.rsplit('/').next().unwrap_or(slug).replace('-', " ");
    if title.trim().is_empty() {
        return Ok(None);
    }
    let encoded = slug
        .split('/')
        .map(|s| utf8_percent_encode(&s.replace(' ', "-"), SEGMENT).to_string())
        .collect::<Vec<_>>()
        .join("/");
    Ok(Some(Item {
        id: entry.path.clone(),
        revision: entry.revision,
        url: format!("https://github.com/{repo}/wiki/{encoded}"),
        title,
        location: format!("GitHub Wiki · {repo} · {}", entry.path),
        format: "text".into(),
        size: Some(entry.size),
        data: serde_json::json!({}),
    }))
}

pub fn enumerate(settings: &str, cursor: &str, tree: &str) -> Result<String, String> {
    if !cursor.is_empty() {
        return Err("unexpected wiki cursor".into());
    }
    let settings: Settings = serde_json::from_str(settings).map_err(|_| "invalid wiki settings")?;
    let entries: Vec<Entry> = serde_json::from_str(tree).map_err(|_| "invalid wiki tree")?;
    let items = entries
        .into_iter()
        .filter_map(|entry| page(&settings.repository, entry).transpose())
        .collect::<Result<Vec<_>, _>>()?;
    Batch {
        items,
        cursor: String::new(),
    }
    .to_json()
}

pub fn fetch(
    item: &str,
    read: impl FnOnce(&str, &str) -> Result<Vec<u8>, String>,
) -> Result<Vec<u8>, String> {
    let descriptor = Item::from_json(item)?;
    let bytes = read(&descriptor.id, &descriptor.revision)?;
    if descriptor.size != Some(bytes.len() as u64)
        || bytes.contains(&0)
        || std::str::from_utf8(&bytes).is_err()
    {
        return Err("invalid wiki page content".into());
    }
    Ok(bytes)
}

#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
mod component {
    wit_bindgen::generate!({path: "../wit", world: "plugin"});
    use exports::rust_rag::source::source::{Document, Guest};
    use rust_rag::source::host;

    struct Wiki;

    impl Guest for Wiki {
        fn enumerate(settings: String, cursor: String) -> Result<String, String> {
            super::enumerate(&settings, &cursor, &host::git_list()?)
        }

        fn fetch(_settings: String, item: String) -> Result<Document, String> {
            let body = super::fetch(&item, host::git_read)?;
            Ok(Document {
                item,
                body,
                stale: false,
            })
        }
    }

    export!(Wiki);
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn wiki_links_and_revision_checked_reads() {
        let tree = json!([
            {"path":"A Directory/Using-Ünicode#.MD","size":5,"revision":"a"},
            {"path":"Home.md","size":7,"revision":"b"},
            {"path":"icon.png","size":14,"revision":"c"}
        ])
        .to_string();
        let config = r#"{"repository":"owner/repo"}"#;
        let batch: Batch = serde_json::from_str(&enumerate(config, "", &tree).unwrap()).unwrap();
        assert_eq!(batch.items.len(), 2);
        let doc = &batch.items[0];
        assert_eq!(doc.title, "Using Ünicode#");
        assert_eq!(
            doc.url,
            "https://github.com/owner/repo/wiki/A-Directory/Using-%C3%9Cnicode%23"
        );
        let body = fetch(&doc.to_json().unwrap(), |p, rev| {
            assert_eq!(p, "A Directory/Using-Ünicode#.MD");
            assert_eq!(rev, "a");
            Ok(b"hello".to_vec())
        })
        .unwrap();
        assert_eq!(body, b"hello");
        assert!(fetch(&doc.to_json().unwrap(), |_, _| Ok(b"bad".to_vec())).is_err());
    }

    #[test]
    fn rejects_paths_outside_the_snapshot() {
        for p in [
            "../secret.md",
            "sub/../README.md",
            "sub\\private.md",
            "/home.md",
        ] {
            assert!(
                page(
                    "a/b",
                    Entry {
                        path: p.into(),
                        revision: "a".into(),
                        size: 3
                    }
                )
                .is_err()
            );
        }
    }
}
