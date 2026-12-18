use super::*;
use serde_json::Value;

fn cfg() -> String {
    json!({
        "base_url":"https://wiki.example.org/team",
        "spaces":["OPS"], "page_size":4, "max_pages":3,
        "attachments":{"enabled":true, "extensions":["docx","pdf","xlsx"],"max_attachments":2}
    })
    .to_string()
}

fn page_record(title: &str, version: u32) -> Value {
    json!({
        "id":"42","type":"page","status":"current","title":title,
        "version":{"number":version},"space":{"key":"OPS"},
        "body":{"storage":{"value":"<p>Text</p>"}}
    })
}

fn attachment(filename: &str, version: u32) -> Value {
    json!({
        "id":91,"type":"attachment","status":"current","title":filename,
        "container":{"id":"42","type":"page"}, "extensions":{"fileSize":5},
        "version":{"number":version},
        "_links":{"download":"https://bad.invalid/secret?key=private"}
    })
}

fn batch(start: usize, records: Vec<Value>, more: bool) -> Vec<u8> {
    json!({
        "start":start,"limit":4,"size":records.len(),"results":records,
        "_links":if more {json!({"next":"https://bad.invalid/private"})} else { json!({}) }
    })
    .to_string()
    .into_bytes()
}

fn pages(inv: &mut Inventory, cfg: &str) -> Batch {
    let output = inv.enumerate(cfg, "", |path| {
        assert_eq!(path, "rest/api/content?type=page&spaceKey=OPS&status=current&expand=version,space&start=0&limit=4");
        Ok(batch(0, vec![page_record("Operations", 2)], false))
    }).unwrap();
    serde_json::from_str(&output).unwrap()
}

fn listing(name: &str) -> Item {
    let mut inv = Inventory::default();
    let pages = pages(&mut inv, &cfg());
    let json = inv
        .enumerate(&cfg(), &pages.cursor, |_| {
            Ok(batch(0, vec![attachment(name, 1)], false))
        })
        .unwrap();
    let batch: Batch = serde_json::from_str(&json).unwrap();
    assert!(batch.cursor.is_empty());
    assert_eq!(batch.items.len(), 1);
    batch.items[0].clone()
}

#[test]
fn filters_and_paginates_attachments_independently_of_pages() {
    let mut inv = Inventory::default();
    let pages = pages(&mut inv, &cfg());
    let mut archived = attachment("Archived.xlsx", 1);
    archived["container"]["id"] = json!("99");
    let mut blogpost = attachment("Blog.pdf", 1);
    blogpost["container"]["type"] = json!("blogpost");
    let json = inv.enumerate(&cfg(), &pages.cursor, |path| {
        assert_eq!(path,"rest/api/content/search?cql=type%3Dattachment%20AND%20space%3D%22OPS%22&expand=container,version&start=0&limit=4");
        Ok(batch(0, vec![archived.clone(),blogpost.clone(),attachment("notes.txt",1)],true))
    }).unwrap();
    let filtered: Batch = serde_json::from_str(&json).unwrap();
    assert!(filtered.items.is_empty());
    assert_ne!(filtered.cursor, pages.cursor);
    let json = inv
        .enumerate(&cfg(), &filtered.cursor, |path| {
            assert!(path.ends_with("&start=3&limit=4"));
            Ok(batch(3, vec![attachment("Notes.DOCX", 2)], false))
        })
        .unwrap();
    assert!(!json.contains("private"));
    let batch: Batch = serde_json::from_str(&json).unwrap();
    assert!(batch.cursor.is_empty());
    assert_eq!(batch.items[0].format, "docx");
    assert_eq!(batch.items[0].id, "attachment:91");
    assert!(batch.items[0].location.contains("Operations"));
    assert!(
        batch.items[0]
            .url
            .starts_with("https://wiki.example.org/team/")
    );
}

#[test]
fn disabling_attachments_leaves_the_original_page_protocol() {
    let mut settings: Value = serde_json::from_str(&cfg()).unwrap();
    settings["attachments"]["enabled"] = json!(false);
    let result = pages(&mut Inventory::default(), &settings.to_string());
    assert!(result.cursor.is_empty());
    assert_eq!(
        result.items[0].url,
        "https://wiki.example.org/team/pages/viewpage.action?pageId=42"
    );
}

#[test]
fn fetching_a_newer_page_requires_a_confirmed_retry_and_never_downgrades() {
    let descriptor = pages(&mut Inventory::default(), &cfg()).items.remove(0);
    let get =
        |version| move |_: &str| Ok(page_record("Operations", version).to_string().into_bytes());
    let render = |text: &str| Ok(text.to_owned());
    let changed = fetch(&cfg(), &descriptor.to_json().unwrap(), get(3), render).unwrap();
    assert!(changed.stale && changed.body.is_empty());
    assert_eq!(changed.item.revision, "3");
    let fresh = changed.item.to_json().unwrap();
    let behind = fetch(&cfg(), &fresh, get(2), render).unwrap();
    assert!(behind.stale && behind.body.is_empty());
    assert_eq!(behind.item.revision, "3");
    let agreed = fetch(&cfg(), &fresh, get(3), render).unwrap();
    assert!(!agreed.stale);
    assert_eq!(agreed.body, b"Operations\n<p>Text</p>");
}

#[test]
fn attachment_change_rechecks_metadata_then_pins_the_download_to_the_new_revision() {
    let old = listing("Current.PDF");
    let newer = || {
        attachment("Plan & budget #3.xlsx", 2)
            .to_string()
            .into_bytes()
    };
    let changed = fetch(
        &cfg(),
        &old.to_json().unwrap(),
        |path| {
            assert_eq!(path, "rest/api/content/91?expand=container,version");
            Ok(newer())
        },
        |_| unreachable!(),
    )
    .unwrap();
    assert!(changed.stale && changed.body.is_empty());
    assert_eq!(changed.item.revision, "2");
    assert_eq!(changed.item.format, "xlsx");
    assert_eq!(changed.item.url, old.url);
    assert!(changed.item.location.contains("Operations"));
    let fresh = changed.item.to_json().unwrap();
    let retrieve = |body: &'static [u8]| {
        move |path: &str| match path {
            "rest/api/content/91?expand=container,version" => Ok(newer()),
            "download/attachments/42/Plan%20%26%20budget%20%233.xlsx?version=2" => {
                Ok(body.to_vec())
            }
            _ => panic!("unexpected route"),
        }
    };
    let truncated = fetch(&cfg(), &fresh, retrieve(b"123"), |_| unreachable!()).unwrap();
    assert!(truncated.stale && truncated.body.is_empty());
    let ok = fetch(&cfg(), &fresh, retrieve(b"12345"), |_| unreachable!()).unwrap();
    assert!(!ok.stale);
    assert_eq!(ok.body, b"12345");
}

#[test]
fn refuses_mismatched_download_identity_and_parent_scope() {
    let item = listing("Report.docx").to_json().unwrap();
    for (field, invalid) in [
        ("type", json!("page")),
        ("id", json!(43)),
        ("status", json!("draft")),
        ("title", json!("../other.pdf")),
        ("space", json!({"key":"OTHER"})),
        ("container", json!({"id":"99"})),
        ("container", json!({"id":42,"type":"blogpost"})),
    ] {
        let mut bad = attachment("Report.docx", 2);
        bad[field] = invalid;
        let result = fetch(
            &cfg(),
            &item,
            |path| {
                assert!(path.starts_with("rest/api/content/"));
                Ok(bad.to_string().into_bytes())
            },
            |_| unreachable!(),
        );
        assert!(result.is_err());
    }
}
