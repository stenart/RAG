//! Confluence Data Center 10 source plugin. Each call to enumerate returns one
//! REST batch. The permission-checked host performs all I/O and controls retries.
mod attachments;
mod rest;

use std::collections::{BTreeMap, BTreeSet};

use serde::Deserialize;
use serde_json::json;
use source_sdk::{Batch, Item};

#[derive(Deserialize)]
struct Settings {
    base_url: String,
    spaces: Vec<String>,
    page_size: u32,
    max_pages: usize,
    attachments: Attachments,
}

#[derive(Deserialize)]
struct Attachments {
    enabled: bool,
    extensions: Vec<String>,
    max_attachments: usize,
}

fn config(raw: &str) -> Result<Settings, String> {
    serde_json::from_str(raw).map_err(|_| "invalid Confluence settings".into())
}

fn page(cfg: &Settings, expected_space: &str, info: rest::PageInfo) -> Result<Item, String> {
    if !info.space.eq_ignore_ascii_case(expected_space) {
        return Err("out-of-scope Confluence page".into());
    }
    Ok(Item {
        id: format!("page:{}", info.id),
        revision: info.version.to_string(),
        url: format!("{}/pages/viewpage.action?pageId={}", cfg.base_url, info.id),
        location: format!("{} · {} · v{}", info.space, info.title, info.version),
        title: info.title,
        format: "text".into(),
        size: None,
        data: json!({"space": info.space}),
    })
}

#[derive(Default)]
pub struct Inventory {
    // Confluence attachments may belong to blog posts or pages outside the
    // selected spaces. Only index attachments of pages we actually listed.
    parents: BTreeMap<String, (String, String)>,
    attachments: BTreeSet<String>,
    space: usize,
    files: bool,
    start: u32,
    expected_cursor: String,
}

fn get_json(
    get: &mut impl FnMut(&str) -> Result<Vec<u8>, String>,
    path: &str,
) -> Result<String, String> {
    String::from_utf8(get(path)?).map_err(|_| "invalid UTF-8 from Confluence".into())
}

impl Inventory {
    pub fn enumerate(
        &mut self,
        settings: &str,
        cursor: &str,
        mut get: impl FnMut(&str) -> Result<Vec<u8>, String>,
    ) -> Result<String, String> {
        let cfg = config(settings)?;
        if cursor.is_empty() {
            *self = Self::default();
        } else if cursor != self.expected_cursor {
            return Err("incorrect Confluence cursor".into());
        }
        let space = cfg
            .spaces
            .get(self.space)
            .ok_or("invalid Confluence space")?;
        let mut items = Vec::new();
        let (count, more) = if self.files {
            let path = attachments::search(space, self.start, cfg.page_size);
            let (rows, more) = rest::results(&get_json(&mut get, &path)?, self.start)?;
            let count = rows.len();
            for row in rows {
                if let Some(item) = attachments::listed(&cfg, space, &self.parents, &row)? {
                    if !self.attachments.insert(item.id.clone()) {
                        return Err("duplicate Confluence attachment".into());
                    }
                    if self.attachments.len() > cfg.attachments.max_attachments {
                        return Err("Confluence exceeds max_attachments".into());
                    }
                    items.push(item);
                }
            }
            (count, more)
        } else {
            let path = rest::list_request(space, self.start, cfg.page_size);
            let batch = rest::parse_list(&get_json(&mut get, &path)?, self.start)?;
            let count = batch.pages.len();
            let discovered = self.parents.len() + count;
            if discovered > cfg.max_pages || (discovered == cfg.max_pages && batch.more) {
                return Err("Confluence exceeds max_pages".into());
            }
            for info in batch.pages {
                if self
                    .parents
                    .insert(info.id.clone(), (info.space.clone(), info.title.clone()))
                    .is_some()
                {
                    return Err("duplicate Confluence page".into());
                }
                items.push(page(&cfg, space, info)?);
            }
            (count, batch.more)
        };
        if count > cfg.page_size as usize {
            return Err("unexpected Confluence batch size".into());
        }
        if more {
            self.start += count as u32; // overflow checked in rest::results
        } else {
            self.start = 0;
            if !self.files && cfg.attachments.enabled {
                self.files = true;
            } else {
                self.space += 1;
                self.files = false;
            }
        }
        self.expected_cursor = if self.space == cfg.spaces.len() {
            String::new()
        } else {
            format!("{}:{}:{}", self.space, self.files, self.start)
        };
        Batch {
            items,
            cursor: self.expected_cursor.clone(),
        }
        .to_json()
    }
}

pub struct Fetched {
    pub item: Item,
    pub body: Vec<u8>,
    pub stale: bool,
}

impl Fetched {
    fn stale(expected: Item, actual: Item) -> Result<Self, String> {
        // A lagging replica may return an older version. Never lower our
        // expectation. A new revision requires a matching second read.
        let number = |s: &str| s.parse::<u32>().map_err(|_| "invalid Confluence revision");
        let item = if number(&actual.revision)? < number(&expected.revision)? {
            expected
        } else {
            actual
        };
        Ok(Self {
            item,
            body: vec![],
            stale: true,
        })
    }
}

pub fn fetch(
    settings: &str,
    descriptor: &str,
    mut get: impl FnMut(&str) -> Result<Vec<u8>, String>,
    render: impl FnOnce(&str) -> Result<String, String>,
) -> Result<Fetched, String> {
    let cfg = config(settings)?;
    let item = Item::from_json(descriptor)?;
    let space = item.data["space"].as_str().ok_or("missing space")?;
    if !cfg.spaces.iter().any(|key| key.eq_ignore_ascii_case(space)) {
        return Err("unexpected Confluence space".into());
    }
    if item.id.starts_with("attachment:") {
        return attachments::fetch(&cfg, item, get);
    }
    let id = item
        .id
        .strip_prefix("page:")
        .filter(|s| rest::valid_id(s))
        .ok_or("invalid Confluence page ID")?;
    let path = rest::page_request(id);
    let article = rest::parse_page(&get_json(&mut get, &path)?, render)?;
    if article.info.id != id {
        return Err("unexpected Confluence page ID".into());
    }
    let actual = page(&cfg, space, article.info)?;
    if item.revision != actual.revision || item.title != actual.title {
        return Fetched::stale(item, actual);
    }
    let body = format!("{}\n{}", item.title, article.text).into_bytes();
    Ok(Fetched {
        item,
        body,
        stale: false,
    })
}

#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
mod component {
    use std::cell::RefCell;
    wit_bindgen::generate!({path: "../../wit", world: "connector-component"});
    use exports::rust_rag::source::source::{Document, Guest};
    use rust_rag::source::{host, renderer};

    thread_local! {
        static INVENTORY: RefCell<super::Inventory> = RefCell::default();
    }

    fn get(path: &str) -> Result<Vec<u8>, String> {
        let response = host::http("GET", path, "pat", &[])?;
        if response.status != 200 {
            return Err("unexpected Confluence HTTP status".into());
        }
        Ok(response.body)
    }

    struct Confluence;

    impl Guest for Confluence {
        fn enumerate(settings: String, cursor: String) -> Result<String, String> {
            INVENTORY.with_borrow_mut(|inventory| inventory.enumerate(&settings, &cursor, get))
        }

        fn fetch(settings: String, item: String) -> Result<Document, String> {
            let fetched = super::fetch(&settings, &item, get, renderer::render)?;
            Ok(Document {
                item: fetched.item.to_json()?,
                body: fetched.body,
                stale: fetched.stale,
            })
        }
    }

    export!(Confluence);
}

#[cfg(test)]
mod tests;
