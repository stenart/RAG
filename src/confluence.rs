//! A read-only Confluence Data Center connector. The component has no WASI,
//! network, environment or filesystem imports. Only this host holds the PAT.
#![cfg(feature = "confluence")]

use std::{borrow::Cow, collections::HashSet, io::Read};

use anyhow::{Context, Result, ensure};
use reqwest::{Url, blocking::Client};
use sha2::{Digest, Sha256};
use wasmtime::{
    Engine, Store, StoreLimits, StoreLimitsBuilder,
    component::{Component, Linker},
};
use zeroize::Zeroizing;

use crate::{Config, credentials, extract::Section, http, scan};

wasmtime::component::bindgen!({
    path: "plugins/confluence/wit",
    world: "plugin",
});

use exports::rust_rag::confluence::connector::PageInfo;

const MAX_BYTES: u64 = 8 * 1024 * 1024;
const FUEL: u64 = 2_000_000_000;

pub(crate) fn component_bytes(cfg: &Config) -> Result<Cow<'static, [u8]>> {
    let Some(path) = &cfg.confluence.component else {
        return Ok(Cow::Borrowed(include_bytes!(
            "../plugins/confluence/confluence.wasm"
        )));
    };
    // Trust grants cover the TOML. Check the actual bytes we compile against
    // that grant even if the configured file has since been replaced.
    let bytes = scan::read_limited(path, MAX_BYTES).context("cannot read Confluence component")?;
    let digest = format!("{:x}", Sha256::digest(&bytes));
    ensure!(
        cfg.confluence
            .component_sha256
            .as_ref()
            .is_some_and(|s| s.eq_ignore_ascii_case(&digest)),
        "Confluence component does not match confluence.component_sha256"
    );
    Ok(Cow::Owned(bytes))
}

fn request_url(base: &Url, request: &str, expected: &str, fields: &[(&str, &str)]) -> Result<Url> {
    let (route, query) = request
        .split_once('?')
        .context("missing Confluence query")?;
    ensure!(
        route == expected
            && query.len() <= 4096
            && !query.contains(['#', '\\'])
            && !query.chars().any(char::is_control),
        "invalid Confluence component request"
    );
    let mut url = base.clone();
    url.set_path(&format!(
        "{}/{}",
        base.path().trim_end_matches('/'),
        expected
    ));
    url.set_query(Some(query));
    // Reject extra, duplicate or out-of-scope parameters. Re-encode validated
    // values so that server-specific query separators cannot change the scope.
    ensure!(
        url.query_pairs().eq(fields
            .iter()
            .map(|&(k, v)| (Cow::Borrowed(k), Cow::Borrowed(v)))),
        "unexpected Confluence component query"
    );
    url.query_pairs_mut().clear().extend_pairs(fields);
    Ok(url)
}

pub(crate) struct Page {
    pub path: String,
    pub digest: String,
    info: PageInfo,
}

pub(crate) struct Wiki {
    base: Url,
    token: Zeroizing<String>,
    http: Client,
    plugin: Plugin,
    store: Store<StoreLimits>,
    fingerprint: blake3::Hash,
}

impl Wiki {
    pub fn open(cfg: &Config) -> Result<Self> {
        let bytes = component_bytes(cfg)?;
        let auth = cfg.confluence.credentials();
        let base = auth.endpoint_url("confluence")?;
        let token = credentials::resolve(&auth, "confluence", &base)?
            .context("missing Confluence personal access token")?;
        let http = http::client(cfg, base.scheme() == "http")?;
        let mut options = wasmtime::Config::new();
        // The CLI instantiates once per refresh. Minimize startup cost for this
        // small, I/O-bound workload instead of optimizing for long execution.
        options
            .consume_fuel(true)
            .cranelift_opt_level(wasmtime::OptLevel::None);
        let engine = Engine::new(&options)?;
        let component =
            Component::new(&engine, &bytes).context("invalid Confluence WebAssembly component")?;
        let limits = StoreLimitsBuilder::new()
            .memory_size(128 * 1024 * 1024)
            .table_elements(50_000)
            .instances(16)
            .memories(4)
            .tables(16)
            .build();
        let mut store = Store::new(&engine, limits);
        store.limiter(|s| s);
        store.set_fuel(FUEL)?;
        let plugin = Plugin::instantiate(&mut store, &component, &Linker::new(&engine))
            .context("Confluence component must implement rust-rag:confluence/connector@1.0.0 without imports")?;
        Ok(Self {
            base,
            token,
            http,
            plugin,
            store,
            fingerprint: blake3::hash(&bytes),
        })
    }

    // Only the two GET routes are allowed. Never join arbitrary links to an
    // authenticated URL or follow redirects, even when returned by the guest.
    fn get(&self, request: &str, expected: &str, fields: &[(&str, &str)]) -> Result<String> {
        let url = request_url(&self.base, request, expected, fields)?;
        let res = self
            .http
            .get(url)
            .bearer_auth(self.token.as_str())
            .header(reqwest::header::ACCEPT, "application/json")
            .send()
            .map_err(|e| e.without_url())
            .context("Confluence request failed")?;
        let status = res.status();
        tracing::debug!(status = status.as_u16(), "Confluence response");
        ensure!(
            status.is_success(),
            "Confluence returned HTTP {status}. Check the base URL, token and space permissions"
        );
        let mut bytes = vec![];
        res.take(MAX_BYTES + 1)
            .read_to_end(&mut bytes)
            .context("cannot read Confluence response")?;
        ensure!(
            bytes.len() as u64 <= MAX_BYTES,
            "Confluence response exceeds 8 MiB. Reduce confluence.page_size for listings"
        );
        String::from_utf8(bytes).map_err(|_| anyhow::anyhow!("invalid UTF-8 from Confluence"))
    }

    pub fn list(&mut self, cfg: &Config, mut scanned: impl FnMut(usize)) -> Result<Vec<Page>> {
        let settings = &cfg.confluence;
        let mut pages = Vec::new();
        let mut ids = HashSet::new();
        for space in &settings.spaces {
            let mut start = 0u32;
            loop {
                self.store.set_fuel(FUEL)?;
                let guest = self.plugin.rust_rag_confluence_connector();
                let req =
                    guest.call_list_request(&mut self.store, space, start, settings.page_size)?;
                let json = self.get(
                    &req,
                    "rest/api/content",
                    &[
                        ("type", "page"),
                        ("spaceKey", space),
                        ("status", "current"),
                        ("expand", "version,space"),
                        ("start", &start.to_string()),
                        ("limit", &settings.page_size.to_string()),
                    ],
                )?;
                let batch = guest.call_parse_list(&mut self.store, &json, start)?
                    .map_err(|_| anyhow::anyhow!("invalid Confluence listing or pagination. Check the REST API and space access"))?;
                let count = batch.pages.len();
                ensure!(
                    count <= settings.page_size as usize && (!batch.more || count != 0),
                    "invalid Confluence batch size or continuation"
                );
                let discovered = pages.len() + count;
                ensure!(
                    discovered < settings.max_pages
                        || (discovered == settings.max_pages && !batch.more),
                    "Confluence exceeds confluence.max_pages. Increase the limit or narrow the space list"
                );
                for info in batch.pages {
                    ensure!(
                        info.space.eq_ignore_ascii_case(space)
                            && info.version > 0
                            && info
                                .id
                                .parse::<u64>()
                                .is_ok_and(|n| n > 0 && n.to_string() == info.id)
                            && ids.insert(info.id.clone())
                            && !info.title.trim().is_empty()
                            && info.title.len() <= 4096
                            && !info.title.chars().any(char::is_control),
                        "invalid, duplicate or out-of-scope Confluence page"
                    );
                    let mut url = self.base.clone();
                    url.set_path(&format!(
                        "{}/pages/viewpage.action",
                        self.base.path().trim_end_matches('/')
                    ));
                    url.query_pairs_mut().append_pair("pageId", &info.id);
                    let identity = serde_json::to_vec(&(
                        self.fingerprint.as_bytes(),
                        &info.space,
                        &info.title,
                        info.version,
                    ))?;
                    let digest = blake3::hash(&identity).to_hex().to_string();
                    pages.push(Page {
                        path: url.into(),
                        digest,
                        info,
                    });
                }
                scanned(pages.len());
                if !batch.more {
                    break;
                }
                start += count as u32;
            }
        }
        Ok(pages)
    }

    pub fn fetch(&mut self, page: &Page) -> Result<Vec<Section>> {
        self.store.set_fuel(FUEL)?;
        let guest = self.plugin.rust_rag_confluence_connector();
        let id = &page.info.id;
        let req = guest.call_page_request(&mut self.store, id)?;
        let json = self.get(
            &req,
            &format!("rest/api/content/{id}"),
            &[("expand", "version,space,body.storage")],
        )?;
        let article = guest
            .call_parse_page(&mut self.store, &json)?
            .map_err(|_| anyhow::anyhow!("invalid Confluence page or storage format"))?;
        let info = article.info;
        ensure!(
            info.id == *id
                && info.space == page.info.space
                && info.version == page.info.version
                && info.title == page.info.title,
            "Confluence page changed during indexing. Retry the refresh"
        );
        ensure!(
            article.text.len() as u64 <= MAX_BYTES,
            "Confluence page text exceeds 8 MiB"
        );
        Ok(vec![Section {
            location: format!("{} · {} · v{}", info.space, info.title, info.version),
            text: format!("{}\n{}", info.title, article.text),
        }])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guest_cannot_retarget_an_authenticated_request() -> Result<()> {
        let base = Url::parse("https://wiki.example.org/team%20wiki/")?;
        let path = "rest/api/content";
        let fields = [("spaceKey", "A&B")];
        let url = request_url(&base, "rest/api/content?spaceKey=A%26B", path, &fields)?;
        assert_eq!(
            url.as_str(),
            "https://wiki.example.org/team%20wiki/rest/api/content?spaceKey=A%26B"
        );
        for request in [
            "https://other.invalid/rest/api/content?spaceKey=A%26B",
            "rest/api/content/1?spaceKey=A%26B",
            "rest/api/content?spaceKey=OTHER",
            "rest/api/content?spaceKey=A%26B&spaceKey=OTHER",
            "rest/api/content?spaceKey=A%26B&expand=body.storage",
        ] {
            assert!(request_url(&base, request, path, &fields).is_err());
        }
        Ok(())
    }
}
