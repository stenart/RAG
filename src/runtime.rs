//! Capability-scoped Wasm source runtime. One store per approved instance.
//! No WASI, filesystem, socket, environment, process or raw secret imports.
#![cfg(feature = "plugins")]

mod transport;

use std::collections::{HashMap, HashSet};
use zeroize::Zeroizing;

use anyhow::{Context, Result, ensure};
use reqwest::{Url, blocking::Client};
use source_sdk::{Batch as Listing, Item as Descriptor};
use wasmtime::{
    Engine, Store, StoreLimits, StoreLimitsBuilder,
    component::{Component, HasSelf, Linker},
};

use crate::{
    Config, http,
    plugins::{self, Approved, Instance},
    watch,
    wiki_git::GitRepo,
};

wasmtime::component::bindgen!({
    path: "plugins/wit",
    world: "plugin",
});

use self::rust_rag::source::host::{Host, Response};

const FUEL: u64 = 2_000_000_000;
const MAX_LIST_BYTES: usize = 128 * 1024 * 1024;
const MAX_TEXT: usize = 16 * 1024 * 1024;
const MAX_METADATA: usize = 64 * 1024;
const MAX_REQUESTS: u32 = 16;

struct State {
    approved: Approved,
    limits: StoreLimits,
    base: Url,
    http: Client,
    git: Option<GitRepo>,
    remaining: u32,
    current: Option<Descriptor>,
    keys: HashMap<String, Option<Zeroizing<String>>>,
    failure: Option<anyhow::Error>,
}

impl State {
    fn check(&self) -> Result<()> {
        watch::check_cancelled()?;
        self.approved.recheck()
    }

    // Treat any denied or failed host capability as a failed operation, even
    // if a guest tries to return an empty, apparently successful inventory.
    // Keep details on the host side, preserving typed rate-limit errors.
    fn request<T>(&mut self, f: impl FnOnce(&mut Self) -> Result<T>) -> Result<T, String> {
        if self.failure.is_some() {
            return Err("previous host request failed".into());
        }
        let call = || -> Result<T> {
            self.remaining = self
                .remaining
                .checked_sub(1)
                .context("plugin request budget exceeded")?;
            self.check()?;
            f(self)
        };
        call().map_err(|error| {
            self.failure = Some(error);
            "host request failed".to_owned()
        })
    }

    fn finish<T>(&mut self, result: wasmtime::Result<Result<T, String>>) -> Result<T> {
        self.remaining = 0;
        if let Some(error) = self.failure.take() {
            return Err(error);
        }
        self.check()?;
        // Never echo arbitrary guest strings, URLs or response bodies.
        result
            .map_err(|_| anyhow::anyhow!("source plugin trapped or exceeded execution limits"))?
            .map_err(|_| anyhow::anyhow!("source plugin rejected the document or inventory"))
    }

    fn repo(&mut self) -> Result<&mut GitRepo> {
        self.git
            .as_mut()
            .context("plugin has no approved Git repository")
    }
}

impl Host for State {
    fn http(
        &mut self,
        method: String,
        path: String,
        credential: String,
        body: Vec<u8>,
    ) -> Result<Response, String> {
        self.request(|s| transport::send(s, &method, &path, &credential, &body))
    }

    fn git_list(&mut self) -> Result<String, String> {
        self.request(|s| {
            let listing = s.repo()?.list()?;
            ensure!(listing.len() <= MAX_TEXT, "Git inventory too large");
            Ok(listing)
        })
    }

    fn git_read(&mut self, path: String, revision: String) -> Result<Vec<u8>, String> {
        self.request(|s| {
            let bytes = s.repo()?.read(&path, &revision)?;
            ensure!(bytes.len() <= MAX_TEXT, "Git blob too large");
            Ok(bytes)
        })
    }
}

#[derive(Clone)]
pub(crate) struct Item {
    pub id: String,
    pub path: String,
    pub digest: String,
    pub filename: Option<String>,
    pub location: String,
    pub oversized: bool,
    descriptor: Descriptor,
}

fn label(value: &str) -> bool {
    !value.trim().is_empty() && value.len() <= 4096 && !value.chars().any(char::is_control)
}

impl Item {
    fn validate(d: Descriptor, state: &State, fingerprint: &blake3::Hash) -> Result<Item> {
        ensure!(
            [&d.id, &d.revision, &d.url, &d.title, &d.location]
                .into_iter()
                .all(|s| label(s))
                && serde_json::to_vec(&d)?.len() <= MAX_METADATA,
            "invalid plugin item metadata"
        );
        let url = Url::parse(&d.url).context("invalid plugin citation URL")?;
        transport::check_scope(&state.base, &url)?;
        let attachments = &state.approved.instance.attachments;
        let binary = d.format != "text";
        if binary {
            ensure!(
                attachments.enabled
                    && matches!(d.format.as_str(), "pdf" | "docx" | "xlsx")
                    && attachments
                        .extensions
                        .iter()
                        .any(|e| e.trim_start_matches('.').eq_ignore_ascii_case(&d.format))
                    && !d.title.contains(['/', '\\'])
                    && d.title
                        .rsplit_once('.')
                        .is_some_and(|(_, ext)| ext.eq_ignore_ascii_case(&d.format)),
                "unsupported or unapproved document format"
            );
        }
        // Hash durable identity and display metadata. Guest retrieval hints
        // (e.g. transient download URLs), poll timers and tokens are excluded.
        let digest = blake3::hash(&serde_json::to_vec(&(
            fingerprint.as_bytes(),
            &d.id,
            &d.revision,
            &d.url,
            &d.location,
            &d.title,
            &d.format,
            d.size,
            // Some inventories omit sizes. A different cap then requires a
            // new bounded download to establish whether the item is eligible.
            (binary && d.size.is_none()).then_some(attachments.max_bytes),
        ))?)
        .to_hex()
        .to_string();
        Ok(Item {
            id: d.id.clone(),
            path: url.to_string(),
            digest,
            location: d.location.clone(),
            filename: binary.then(|| d.title.clone()),
            oversized: binary && d.size.is_some_and(|n| n > attachments.max_bytes),
            descriptor: d,
        })
    }
}

pub(crate) struct Source {
    store: Store<State>,
    plugin: Plugin,
    settings: String,
    fingerprint: blake3::Hash,
}

impl Source {
    pub fn recheck(&self) -> Result<()> {
        self.store.data().check()
    }

    pub fn open(cfg: &Config, name: &str, instance: &Instance) -> Result<Self> {
        watch::check_cancelled()?;
        let approved = plugins::authorize(cfg, name)?;
        let settings = approved.instance.guest_settings();
        ensure!(
            instance.guest_settings() == settings,
            "source settings changed"
        );
        let settings = serde_json::to_string(&settings)?;
        let base = Url::parse(&approved.instance.base_url)?;
        let fingerprint = blake3::hash(&serde_json::to_vec(&(
            blake3::hash(&approved.bytes).as_bytes(),
            approved.instance.settings.clone(),
        ))?);
        let mut options = wasmtime::Config::new();
        options
            .consume_fuel(true)
            .cranelift_opt_level(wasmtime::OptLevel::None);
        let engine = Engine::new(&options)?;
        let component = Component::new(&engine, &approved.bytes)
            .map_err(anyhow::Error::from)
            .context("invalid source WebAssembly component")?;
        let mut linker = Linker::new(&engine);
        Plugin::add_to_linker::<_, HasSelf<_>>(&mut linker, |s| s)?;
        let git = if approved.manifest.permissions.git {
            let repository = approved
                .instance
                .repository
                .as_deref()
                .context("missing Git repository")?;
            Some(GitRepo::open(cfg, repository, approved.key("pat")?)?)
        } else {
            None
        };
        let limits = StoreLimitsBuilder::new()
            // A 64 MiB attachment can occupy separate canonical-ABI buffers
            // while crossing the component boundary.
            .memory_size(256 * 1024 * 1024)
            .table_elements(50_000)
            .instances(16)
            .memories(4)
            .tables(16)
            .build();
        let http = http::client(cfg, base.scheme() == "http")?;
        let mut store = Store::new(
            &engine,
            State {
                approved,
                limits,
                base,
                http,
                git,
                remaining: 0,
                current: None,
                keys: HashMap::new(),
                failure: None,
            },
        );
        store.limiter(|s| &mut s.limits);
        store.set_fuel(FUEL)?;
        let plugin = Plugin::instantiate(&mut store, &component, &linker)
            .map_err(anyhow::Error::from)
            .context("Expected rust-rag:source/source@1.0.0. Rebuild legacy plugins against the current WIT interface")?;
        if let Some(error) = store.data_mut().failure.take() {
            return Err(error);
        }
        Ok(Self {
            store,
            plugin,
            settings,
            fingerprint,
        })
    }

    fn begin(&mut self, item: Option<&Item>) -> Result<()> {
        self.store.data().check()?;
        self.store.set_fuel(FUEL)?;
        self.store.data_mut().remaining = MAX_REQUESTS;
        self.store.data_mut().current = item.map(|i| i.descriptor.clone());
        Ok(())
    }

    pub fn list(&mut self) -> Result<Vec<Item>> {
        let cfg = &self.store.data().approved.instance;
        let max_pages = cfg.max_pages;
        let max_attachments = if cfg.attachments.enabled {
            cfg.attachments.max_attachments
        } else {
            0
        };
        let mut items = Vec::new();
        let mut ids = HashSet::new();
        let mut paths = HashSet::new();
        let mut cursors = HashSet::new();
        let mut cursor = String::new();
        let mut bytes = 0usize;
        let (mut pages, mut attachments) = (0, 0);
        loop {
            self.begin(None)?;
            let result = self.plugin.rust_rag_source_source().call_enumerate(
                &mut self.store,
                &self.settings,
                &cursor,
            );
            let json = self.store.data_mut().finish(result)?;
            bytes += json.len();
            ensure!(bytes <= MAX_LIST_BYTES, "plugin inventory exceeds 128 MiB");
            let listing: Listing = serde_json::from_str(&json)
                .map_err(|_| anyhow::anyhow!("invalid plugin inventory"))?;
            for descriptor in listing.items {
                let item = Item::validate(descriptor, self.store.data(), &self.fingerprint)?;
                ensure!(
                    ids.insert(item.id.clone()) && paths.insert(item.path.clone()),
                    "duplicate plugin item"
                );
                if item.filename.is_some() {
                    attachments += 1;
                } else {
                    pages += 1;
                }
                ensure!(
                    pages <= max_pages && attachments <= max_attachments,
                    "plugin exceeds max_pages or max_attachments. Narrow the scope or increase the limit"
                );
                items.push(item);
            }
            cursor = listing.cursor;
            if cursor.is_empty() {
                break;
            }
            ensure!(
                cursor.len() <= 4096
                    && cursors.insert(blake3::hash(cursor.as_bytes()))
                    && cursors.len() <= max_pages + max_attachments + 1024,
                "invalid or repeated plugin continuation"
            );
            ensure!(
                pages < max_pages || attachments < max_attachments,
                "plugin exceeds max_pages or max_attachments"
            );
        }
        Ok(items)
    }

    pub fn fetch(&mut self, item: &Item) -> Result<(Item, Vec<u8>)> {
        let mut expected = item.clone();
        let mut retries = 0;
        loop {
            if expected.oversized {
                return Ok((expected, vec![]));
            }
            self.begin(Some(&expected))?;
            let result = self.plugin.rust_rag_source_source().call_fetch(
                &mut self.store,
                &self.settings,
                &serde_json::to_string(&expected.descriptor)?,
            );
            let retry = |instance: &Instance, after| {
                transport::backoff(
                    instance,
                    retries,
                    after,
                    "document changed repeatedly during indexing. Retry with index --resume",
                )
            };
            let document = match self.store.data_mut().finish(result) {
                Err(e) if e.is::<transport::TooLarge>() && expected.filename.is_some() => {
                    expected.oversized = true;
                    return Ok((expected, vec![]));
                }
                Err(e) if e.is::<transport::Conflict>() => {
                    let conflict = e.downcast::<transport::Conflict>()?;
                    retry(&self.store.data().approved.instance, conflict.0)?;
                    retries += 1;
                    continue;
                }
                other => other?,
            };
            let descriptor: Descriptor = serde_json::from_str(&document.item)
                .map_err(|_| anyhow::anyhow!("invalid fetched item metadata"))?;
            let updated = Item::validate(descriptor, self.store.data(), &self.fingerprint)?;
            ensure!(
                updated.id == expected.id
                    && updated.filename.is_some() == expected.filename.is_some(),
                "plugin changed document identity"
            );
            if document.stale {
                ensure!(document.body.is_empty(), "unexpected stale document body");
                // Only this item is retried. Carry the newer expectation and
                // require an agreeing fetch before publishing its new digest.
                retry(&self.store.data().approved.instance, None)?;
                retries += 1;
                expected = updated;
                continue;
            }
            ensure!(
                updated.digest == expected.digest,
                "plugin returned an unconfirmed revision"
            );
            if updated.filename.is_some() {
                if document.body.len() as u64
                    > self.store.data().approved.instance.attachments.max_bytes
                {
                    expected.oversized = true;
                    return Ok((expected, vec![]));
                }
            } else {
                ensure!(
                    document.body.len() <= MAX_TEXT,
                    "plugin text exceeds 16 MiB"
                );
                std::str::from_utf8(&document.body).context("invalid UTF-8 plugin text")?;
            }
            return Ok((updated, document.body));
        }
    }
}
