//! Transport shared by model calls and their same-origin tokenizer requests.
use std::{
    io::Read,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use reqwest::{
    NoProxy, Proxy, Url,
    blocking::{Client, Response},
    redirect::Policy,
};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use zeroize::Zeroizing;

use crate::{Config, config::Model, credentials};

/// Keep the HTTP code available to redacted reports without parsing a message.
#[derive(Debug)]
pub(crate) struct StatusError {
    pub status: reqwest::StatusCode,
    pub retry_after: Option<u64>,
    route: String,
    model: String,
}

impl std::fmt::Display for StatusError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} returned HTTP {} for model {}",
            self.route, self.status, self.model
        )
    }
}

impl std::error::Error for StatusError {}

pub(crate) struct Endpoint {
    client: Client,
    pub model: String,
    pub section: String,
    pub anthropic: bool,
    base: Url,
    key: Option<Zeroizing<String>>,
}

/// Share one representation across local accounting, count_tokens and Messages.
pub(crate) fn anthropic_conversation(messages: &Value) -> Result<Value> {
    let Some((first, rest)) = messages.as_array().and_then(|list| list.split_first()) else {
        anyhow::bail!("missing chat messages");
    };
    ensure!(
        first["role"] == "system" && first["content"].is_string() && !rest.is_empty(),
        "expected system instructions and chat messages"
    );
    Ok(json!({"system": first["content"], "messages": rest}))
}

pub(crate) fn client(settings: &Config, direct: bool) -> Result<Client> {
    // Reqwest 0.13 uses the platform certificate verifier. Keep the existing
    // ring backend unless the embedding process already chose a provider.
    if rustls::crypto::CryptoProvider::get_default().is_none() {
        #[expect(
            deprecated,
            reason = "retain ring and its existing cross-platform TLS support"
        )]
        let _ = rustls::crypto::ring::default_provider().install_default();
    }
    let builder = Client::builder()
        .timeout(Duration::from_secs(settings.timeout_seconds))
        .redirect(Policy::none());
    let client = match settings.network.proxy.as_str() {
        // HTTP loopback is the only plaintext exception for a stored key.
        // Never disclose that key to an intermediary.
        _ if direct => builder.no_proxy(),
        "system" => builder,
        "direct" => builder.no_proxy(),
        proxy => builder.proxy(Proxy::all(proxy)?.no_proxy(NoProxy::from_env())),
    }
    .build()?;
    Ok(client)
}

impl Endpoint {
    pub fn new(settings: &Config, cfg: &Model, section: &str) -> Result<Self> {
        ensure!(
            !cfg.model.trim().is_empty(),
            "configure {section}.model in your TOML file. Check the files shown by rust-rag --json config-path and set model under [{section}]"
        );
        let url = cfg.endpoint_url(section)?;
        let key = credentials::resolve(cfg, section, &url)?;
        let client = client(
            settings,
            cfg.api_key_keyring.is_some() && url.scheme() == "http",
        )?;
        Ok(Self {
            client,
            model: cfg.model.clone(),
            section: section.to_owned(),
            anthropic: cfg.is_anthropic(),
            base: url,
            key,
        })
    }

    pub fn base_path(&self) -> &str {
        self.base.path().trim_end_matches('/')
    }

    pub fn anthropic_input(&self, messages: &Value) -> Result<Value> {
        let mut input = anthropic_conversation(messages)?;
        input["model"] = json!(self.model);
        Ok(input)
    }

    /// Partition cache lookups across authenticated clients. Only a combined
    /// request digest reaches disk, never the credential or its standalone hash.
    pub(crate) fn scope_key(&self, hasher: &mut blake3::Hasher) {
        if self.anthropic {
            hasher.update(b"anthropic-messages-v1");
        }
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
        if self.anthropic {
            req = req.header("anthropic-version", "2023-06-01");
            if let Some(key) = &self.key {
                let mut value = reqwest::header::HeaderValue::from_bytes(key.as_bytes())
                    .context("invalid Anthropic API key")?;
                value.set_sensitive(true);
                req = req.header("x-api-key", value);
            }
        } else if let Some(key) = &self.key {
            req = req.bearer_auth(key.as_str());
        }
        // Only record fixed operation names. The route for a remote tokenizer
        // is user-configurable and can include a private gateway prefix.
        let operation = if route.starts_with('/') {
            "tokenize"
        } else {
            route
        };
        let started = Instant::now();
        tracing::debug!(section = %self.section, operation, "sending model request");
        crate::watch::check_cancelled()?;
        let response = req.send();
        let elapsed_ms = started.elapsed().as_millis() as u64;
        match &response {
            Ok(reply) => tracing::debug!(section = %self.section, operation,
                status = reply.status().as_u16(), elapsed_ms, "received response headers"),
            Err(e) => tracing::error!(section = %self.section, operation, elapsed_ms,
                timeout = e.is_timeout(), "model request failed"),
        }
        response.with_context(|| format!("request to {route} failed"))
    }

    pub fn decode<T: DeserializeOwned>(&self, route: &str, response: Response) -> Result<T> {
        // Never echo arbitrary server error bodies, which may contain inputs or secrets.
        if !response.status().is_success() {
            return Err(StatusError {
                status: response.status(),
                retry_after: crate::watch::retry_after(response.headers()),
                route: route.to_owned(),
                model: self.model.clone(),
            }
            .into());
        }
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
