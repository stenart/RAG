//! Attachments have their own revisions, independent of the containing page.
use std::collections::BTreeMap;

use percent_encoding::utf8_percent_encode;
use serde_json::{Value, json};
use source_sdk::Item;

use super::{Fetched, Settings, get_json, rest};

pub fn search(space: &str, start: u32, limit: u32) -> String {
    let escaped = space.replace('\\', "\\\\").replace('"', "\\\"");
    let query = format!("type=attachment AND space=\"{escaped}\"");
    let cql = utf8_percent_encode(&query, rest::QUERY);
    format!(
        "rest/api/content/search?cql={cql}&expand=container,version&start={start}&limit={limit}"
    )
}

fn parent(row: &Value) -> Result<String, String> {
    if row["type"] != "attachment" || row["status"] != "current" {
        return Err("expected current attachment".into());
    }
    rest::content_id(&row["container"]["id"])
}

fn describe(
    cfg: &Settings,
    space: &str,
    parent_id: &str,
    parent_title: &str,
    row: &Value,
) -> Result<Option<Item>, String> {
    let id = rest::content_id(&row["id"])?;
    if [&row["space"]["key"], &row["container"]["space"]["key"]]
        .into_iter()
        .filter_map(Value::as_str)
        .any(|key| !space.eq_ignore_ascii_case(key))
    {
        return Err("out-of-scope attachment".into());
    }
    let title = rest::label(&row["title"])
        .filter(|s| !s.contains(['/', '\\']))
        .ok_or("invalid attachment filename")?;
    let Some((_, ext)) = title.rsplit_once('.') else {
        return Ok(None);
    };
    let format = ext.to_ascii_lowercase();
    if !matches!(format.as_str(), "pdf" | "docx" | "xlsx")
        || !cfg.attachments.extensions.contains(&format)
    {
        return Ok(None);
    }
    let version = rest::integer(&row["version"]["number"])
        .filter(|n| *n > 0)
        .ok_or("invalid attachment version")?;
    let size = match &row["extensions"]["fileSize"] {
        Value::Null => None,
        value => Some(
            value
                .as_u64()
                .or_else(|| value.as_str()?.parse().ok())
                .ok_or("invalid attachment size")?,
        ),
    };
    Ok(Some(Item {
        id: format!("attachment:{id}"),
        revision: version.to_string(),
        // Keep versioned download URLs and server-provided links out of the index.
        url: format!(
            "{}/pages/viewpageattachments.action?pageId={parent_id}#attachment-{id}",
            cfg.base_url
        ),
        location: format!("{space} · {parent_title} (page {parent_id}) · {title} · v{version}"),
        title,
        format,
        size,
        data: json!({"space":space, "parent_id":parent_id, "parent_title":parent_title}),
    }))
}

pub fn listed(
    cfg: &Settings,
    space: &str,
    parents: &BTreeMap<String, (String, String)>,
    row: &Value,
) -> Result<Option<Item>, String> {
    if row["container"]["type"]
        .as_str()
        .is_some_and(|kind| kind != "page")
    {
        return Ok(None);
    }
    let id = parent(row)?;
    let Some((_, parent_title)) = parents
        .get(&id)
        .filter(|(s, _)| s.eq_ignore_ascii_case(space))
    else {
        // The parent could be archived, restricted or a blog post.
        return Ok(None);
    };
    describe(cfg, space, &id, parent_title, row)
}

pub fn fetch(
    cfg: &Settings,
    item: Item,
    mut get: impl FnMut(&str) -> Result<Vec<u8>, String>,
) -> Result<Fetched, String> {
    if !cfg.attachments.enabled {
        return Err("attachments are disabled".into());
    }
    let id = item
        .id
        .strip_prefix("attachment:")
        .filter(|s| rest::valid_id(s))
        .ok_or("invalid attachment ID")?;
    let space = item.data["space"].as_str().ok_or("missing space")?;
    let path = format!("rest/api/content/{id}?expand=container,version");
    let row: Value = serde_json::from_str(&get_json(&mut get, &path)?)
        .map_err(|_| "invalid attachment metadata")?;
    let parent_id = parent(&row)?;
    if item.data["parent_id"] != parent_id
        || rest::content_id(&row["id"])? != id
        || row["container"]["type"]
            .as_str()
            .is_some_and(|kind| kind != "page")
    {
        return Err("unexpected attachment identity or parent".into());
    }
    let parent_title = item.data["parent_title"]
        .as_str()
        .ok_or("missing parent title")?;
    let actual = describe(cfg, space, &parent_id, parent_title, &row)?
        .ok_or("attachment format changed during indexing")?;
    if item.revision != actual.revision
        || item.title != actual.title
        || item.size.zip(actual.size).is_some_and(|(a, b)| a != b)
    {
        return Fetched::stale(item, actual);
    }

    // Pin the verified revision. No URL or signed parameter supplied in
    // Confluence JSON ever controls the authenticated request target.
    let filename = utf8_percent_encode(&actual.title, rest::QUERY);
    let path = format!(
        "download/attachments/{parent_id}/{filename}?version={}",
        actual.revision
    );
    let body = get(&path)?;
    if actual
        .size
        .or(item.size)
        .is_some_and(|n| n != body.len() as u64)
    {
        return Fetched::stale(item, actual);
    }
    Ok(Fetched {
        item,
        body,
        stale: false,
    })
}
