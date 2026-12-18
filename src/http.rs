//! Transport shared by model calls and their same-origin tokenizer requests.
use std::{io::Read, time::Duration};

use anyhow::{Context, Result, ensure};
use reqwest::{
    NoProxy, Proxy, Url,
    blocking::{Client, Response},
    redirect::Policy,
};
use serde::de::DeserializeOwned;
use serde_json::Value;
use zeroize::Zeroizing;

use crate::{Config, config::Model, credentials};

pub(crate) struct Endpoint {
    client: Client,
    pub model: String,
    pub section: String,
    base: Url,
    key: Option<Zeroizing<String>>,
}

impl Endpoint {
    pub fn new(settings: &Config, cfg: &Model, section: &str) -> Result<Self> {
        ensure!(
            !cfg.model.trim().is_empty(),
            "configure {section}.model in your TOML file. Check the files shown by rust-rag --json config-path and set model under [{section}]"
        );
        let url = cfg.endpoint_url(section)?;
        let key = credentials::resolve(cfg, section, &url)?;
        // Native trust roots and normal certificate + hostname verification
        // apply to both the server and TLS connections to an HTTPS proxy.
        let builder = Client::builder()
            .tls_built_in_native_certs(true)
            .timeout(Duration::from_secs(settings.timeout_seconds))
            .redirect(Policy::none());
        let client = match settings.network.proxy.as_str() {
            // HTTP loopback is the only plaintext exception for a stored key.
            // Never disclose that key to an intermediary.
            _ if cfg.api_key_keyring.is_some() && url.scheme() == "http" => builder.no_proxy(),
            "system" => builder,
            "direct" => builder.no_proxy(),
            proxy => builder.proxy(Proxy::all(proxy)?.no_proxy(NoProxy::from_env())),
        }
        .build()?;
        Ok(Self {
            client,
            model: cfg.model.clone(),
            section: section.to_owned(),
            base: url,
            key,
        })
    }

    pub fn base_path(&self) -> &str {
        self.base.path().trim_end_matches('/')
    }

    /// Partition cache lookups across authenticated clients. Only a combined
    /// request digest reaches disk, never the credential or its standalone hash.
    pub(crate) fn scope_key(&self, hasher: &mut blake3::Hasher) {
        if let Some(key) = &self.key {
            hasher.update(blake3::hash(key.as_bytes()).as_bytes());
        }
    }

    pub fn send<T: DeserializeOwned>(&self, route: &str, body: &Value) -> Result<T> {
        self.decode(route, self.post(route, body)?)
    }

    // Tokenizers can inspect HTTP 422 before ordinary response decoding.
    // Both paths share the same authentication, proxy and redirect policy.
    pub fn post(&self, route: &str, body: &Value) -> Result<Response> {
        // Set only the path, so the model key cannot be redirected to another origin.
        let mut url = self.base.clone();
        if route.starts_with('/') {
            url.set_path(route);
        } else {
            url.set_path(&format!("{}/{route}", self.base_path()));
        }
        let mut req = self.client.post(url).json(body);
        if let Some(key) = &self.key {
            req = req.bearer_auth(key.as_str());
        }
        req.send()
            .with_context(|| format!("request to {route} failed"))
    }

    pub fn decode<T: DeserializeOwned>(&self, route: &str, response: Response) -> Result<T> {
        // Never echo arbitrary server error bodies, which may contain inputs or secrets.
        ensure!(
            response.status().is_success(),
            "{route} returned HTTP {} for model {}",
            response.status(),
            self.model
        );
        const LIMIT: u64 = 64 * 1024 * 1024;
        let mut bytes = vec![];
        response.take(LIMIT + 1).read_to_end(&mut bytes)?;
        ensure!(
            bytes.len() as u64 <= LIMIT,
            "{route} response exceeded 64 MiB"
        );
        serde_json::from_slice(&bytes).with_context(|| format!("invalid {route} response"))
    }
}
