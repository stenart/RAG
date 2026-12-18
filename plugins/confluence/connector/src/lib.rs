//! Confluence Data Center v10. The guest never performs I/O or follows URLs.
use std::collections::BTreeSet;

use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use serde_json::Value;

pub use types::{Article, Listing, PageInfo};

#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
mod types {
    wit_bindgen::generate!({
        path: "../wit",
        world: "connector-component",
    });
    pub use exports::rust_rag::confluence::connector::{Article, Listing, PageInfo};

    struct Connector;

    impl exports::rust_rag::confluence::connector::Guest for Connector {
        fn list_request(space: String, start: u32, limit: u32) -> String {
            super::list_request(&space, start, limit)
        }

        fn page_request(id: String) -> String {
            super::page_request(&id)
        }

        fn parse_list(json: String, start: u32) -> Result<Listing, String> {
            super::parse_list(&json, start)
        }

        fn parse_page(json: String) -> Result<Article, String> {
            super::parse_page(&json, rust_rag::confluence::renderer::render)
        }
    }

    export!(Connector with_types_in self);
}

// Native fixtures can exercise the same parser without a component runtime.
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
mod types {
    pub struct PageInfo {
        pub id: String,
        pub title: String,
        pub version: u32,
        pub space: String,
    }

    pub struct Listing {
        pub pages: Vec<PageInfo>,
        pub more: bool,
    }

    pub struct Article {
        pub info: PageInfo,
        pub text: String,
    }
}

const QUERY: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

pub fn list_request(space: &str, start: u32, limit: u32) -> String {
    let key = utf8_percent_encode(space, QUERY);
    format!(
        "rest/api/content?type=page&spaceKey={key}&status=current&expand=version,space&start={start}&limit={limit}"
    )
}

fn valid_id(id: &str) -> bool {
    !id.starts_with('0') && id.bytes().all(|b| b.is_ascii_digit()) && id.parse::<u64>().is_ok()
}

pub fn page_request(id: &str) -> String {
    if !valid_id(id) {
        return String::new();
    }
    format!("rest/api/content/{id}?expand=version,space,body.storage")
}

fn integer(value: &Value) -> Option<u32> {
    value.as_u64()?.try_into().ok()
}

fn label(value: &Value) -> Option<String> {
    let s = value.as_str()?;
    (!s.trim().is_empty() && !s.chars().any(char::is_control)).then(|| s.to_owned())
}

fn page_info(page: &Value) -> Result<PageInfo, String> {
    if page["type"] != "page" || page["status"] != "current" {
        return Err("expected a current Confluence page".into());
    }
    let id = match &page["id"] {
        Value::String(s) if valid_id(s) => s.clone(),
        value => value
            .as_u64()
            .filter(|n| *n > 0)
            .ok_or("invalid Confluence page ID")?
            .to_string(),
    };
    Ok(PageInfo {
        id,
        title: label(&page["title"]).ok_or("invalid Confluence page title")?,
        version: integer(&page["version"]["number"])
            .filter(|n| *n > 0)
            .ok_or("invalid Confluence page version")?,
        space: label(&page["space"]["key"]).ok_or("invalid Confluence space key")?,
    })
}

pub fn parse_list(json: &str, start: u32) -> Result<Listing, String> {
    let value: Value = serde_json::from_str(json).map_err(|_| "invalid Confluence listing JSON")?;
    let results = value["results"]
        .as_array()
        .ok_or("missing Confluence results")?;
    let size = integer(&value["size"]).ok_or("invalid Confluence result size")?;
    let limit = integer(&value["limit"]).ok_or("invalid Confluence page limit")?;
    if integer(&value["start"]) != Some(start)
        || size as usize != results.len()
        || limit == 0
        || size > limit
        || start.checked_add(size).is_none()
    {
        return Err("inconsistent Confluence pagination".into());
    }
    // Only the presence of a next link matters. Rebuild the next request
    // locally from the trusted space and offset, even for absolute links.
    let more = match value.get("_links") {
        None => size == limit,
        Some(Value::Object(links)) => match links.get("next") {
            None | Some(Value::Null) => false,
            Some(Value::String(href)) if !href.trim().is_empty() => true,
            _ => return Err("invalid Confluence continuation".into()),
        },
        _ => return Err("invalid Confluence links".into()),
    };
    if more && size == 0 {
        return Err("Confluence pagination did not advance".into());
    }
    let pages = results
        .iter()
        .map(page_info)
        .collect::<Result<Vec<_>, _>>()?;
    let mut ids = BTreeSet::new();
    if pages.iter().any(|page| !ids.insert(&page.id)) {
        return Err("duplicate Confluence page ID".into());
    }
    Ok(Listing { pages, more })
}

pub fn parse_page(
    json: &str,
    render: impl FnOnce(&str) -> Result<String, String>,
) -> Result<Article, String> {
    let value: Value = serde_json::from_str(json).map_err(|_| "invalid Confluence page JSON")?;
    let info = page_info(&value)?;
    let storage = &value["body"]["storage"];
    if storage
        .get("representation")
        .is_some_and(|kind| kind != "storage")
    {
        return Err("unexpected Confluence body representation".into());
    }
    let source = storage["value"]
        .as_str()
        .ok_or("missing Confluence storage body")?;
    let text = render(source).map_err(|_| "cannot render Confluence storage body")?;
    Ok(Article { info, text })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn page() -> Value {
        json!({
            "id": "123", "type": "page", "status": "current",
            "title": "Deployment notes", "space": {"key": "OPS"}, "version": {"number": 7},
            "body": {"storage": {"representation": "storage", "value": "<p>Example</p>"}}
        })
    }

    #[test]
    fn requests_are_relative_and_keep_the_space_in_one_query_parameter() {
        assert_eq!(
            list_request("~A&B /ø", 0, 50),
            "rest/api/content?type=page&spaceKey=~A%26B%20%2F%C3%B8&status=current&expand=version,space&start=0&limit=50"
        );
        assert_eq!(
            page_request("123"),
            "rest/api/content/123?expand=version,space,body.storage"
        );
        assert!(page_request("../admin").is_empty());
    }

    #[test]
    fn continuation_is_only_a_signal_and_missing_links_have_a_safe_fallback() {
        let mut data = json!({"start": 10, "size": 1, "limit": 1, "results": [page()]});
        assert!(parse_list(&data.to_string(), 10).unwrap().more);
        data["limit"] = json!(2);
        assert!(!parse_list(&data.to_string(), 10).unwrap().more);
        data["limit"] = json!(1);
        data["_links"] = json!({"next":"https://other.invalid/private"});
        let listing = parse_list(&data.to_string(), 10).unwrap();
        assert_eq!(listing.pages[0].id, "123");
        assert!(listing.more);
        data["_links"] = json!({});
        assert!(!parse_list(&data.to_string(), 10).unwrap().more);
    }

    #[test]
    fn refuses_ambiguous_or_non_advancing_listings() {
        let data = json!({"start": 0, "size": 1, "limit": 1, "results": [page()]});
        for (field, invalid) in [
            ("start", json!(1)),
            ("start", json!(-1)),
            ("size", json!(0)),
            ("limit", json!(0)),
            ("limit", json!(null)),
            ("results", json!(null)),
            ("_links", json!({"next": 123})),
            ("_links", json!({"next": "  "})),
        ] {
            let mut bad = data.clone();
            bad[field] = invalid;
            assert!(parse_list(&bad.to_string(), 0).is_err());
        }
        let empty =
            json!({"start": 0, "size": 0, "limit": 1, "results": [], "_links": {"next":"more"}});
        assert!(parse_list(&empty.to_string(), 0).is_err());
        let mut duplicate = json!({"start": 0, "size": 2, "limit": 2, "results": [page(), page()]});
        duplicate["results"][1]["id"] = json!(123);
        assert!(parse_list(&duplicate.to_string(), 0).is_err());
    }

    #[test]
    fn renders_only_storage_and_maps_numeric_ids() {
        let mut data = page();
        data["id"] = json!(123);
        let article = parse_page(&data.to_string(), |storage| {
            assert_eq!(storage, "<p>Example</p>");
            Ok("Example".into())
        })
        .unwrap();
        assert_eq!(article.info.id, "123");
        assert_eq!(article.info.title, "Deployment notes");
        assert_eq!(article.info.space, "OPS");
        assert_eq!(article.info.version, 7);
        assert_eq!(article.text, "Example");
    }

    #[test]
    fn rejects_missing_or_inconsistent_metadata_before_rendering_and_redacts_errors() {
        for (field, invalid) in [
            ("id", json!("sensitive-id")),
            ("id", json!(0)),
            ("type", json!("blogpost")),
            ("status", json!("draft")),
            ("space", json!({})),
            ("title", json!(" ")),
            ("version", json!({"number": 0})),
            ("version", json!({"number": 4294967296u64})),
            ("body", json!({"view":{"value":"sensitive"}})),
            (
                "body",
                json!({"storage":{"representation":"view","value":"sensitive"}}),
            ),
        ] {
            let mut bad = page();
            bad[field] = invalid;
            let error = parse_page(&bad.to_string(), |_| panic!("unexpected render"))
                .err()
                .unwrap();
            assert!(!error.contains("sensitive"));
        }
        let error = parse_page(&page().to_string(), |_| Err("sensitive".into()))
            .err()
            .unwrap();
        assert!(!error.contains("sensitive"));
    }
}
