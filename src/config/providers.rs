//! Provider identity, credential bindings and shared model defaults.
use std::{collections::BTreeMap, path::PathBuf};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use super::{Config, LayerTables, Model, RerankApi, TokenizerSource};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProviderKind {
    #[default]
    OpenaiCompatible,
    Anthropic,
}

impl ProviderKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::OpenaiCompatible => "openai-compatible",
            Self::Anthropic => "anthropic",
        }
    }
}

#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Provider {
    #[serde(rename = "type")]
    pub kind: ProviderKind,
    pub base_url: String,
    pub api_key_env: Option<String>,
    pub api_key_keyring: Option<String>,
    pub context_limit: Option<usize>,
    pub tokenizer: Option<PathBuf>,
    pub tokenizer_source: Option<TokenizerSource>,
    pub tokenize_endpoint: Option<String>,
    pub tokenize_field: Option<String>,
}

pub(super) fn defaults() -> BTreeMap<String, Provider> {
    BTreeMap::from([
        (
            "openai".into(),
            Provider {
                base_url: "https://api.openai.com/v1".into(),
                api_key_env: Some("OPENAI_API_KEY".into()),
                ..Provider::default()
            },
        ),
        (
            "claude".into(),
            Provider {
                kind: ProviderKind::Anthropic,
                base_url: "https://api.anthropic.com/v1".into(),
                api_key_env: Some("ANTHROPIC_API_KEY".into()),
                ..Provider::default()
            },
        ),
    ])
}

fn clear_credentials(lower: &mut toml::Table, upper: &toml::Value) {
    let kind_changed = upper
        .get("type")
        .and_then(toml::Value::as_str)
        .is_some_and(|kind| {
            kind != lower
                .get("type")
                .and_then(toml::Value::as_str)
                .unwrap_or(ProviderKind::default().as_str())
        });
    if kind_changed
        || upper
            .get("base_url")
            .is_some_and(|v| Some(v) != lower.get("base_url"))
        || upper.get("api_key_env").is_some()
        || upper.get("api_key_keyring").is_some()
    {
        // Never forward a lower layer's credentials when changing destination.
        // An explicit binding also replaces both forms of the previous one.
        lower.remove("api_key_env");
        lower.remove("api_key_keyring");
    }
}

fn clear_remote_defaults(lower: &mut toml::Table, upper: &toml::Value) {
    if upper.get("tokenizer_source").and_then(toml::Value::as_str) == Some("local") {
        lower.remove("tokenize_endpoint");
        lower.remove("tokenize_field");
    }
}

/// Check each input before the recursive TOML overlay, including shadowed keys.
pub(super) fn prepare_layer(base: &mut toml::Table, layer: &toml::Table) -> Result<()> {
    for role in ["chat", "embeddings", "reranker"] {
        if let Some(upper) = layer.get(role) {
            for key in ["base_url", "api_key_env", "api_key_keyring", "api_key"] {
                ensure!(
                    upper.get(key).is_none(),
                    "{role}.{key} is no longer supported. Configure base_url and a credential reference in [providers.NAME] and set {role}.provider = \"NAME\""
                );
            }
            if let Some(id) = upper.get("provider").and_then(toml::Value::as_str) {
                ensure!(!id.is_empty(), "{role}.provider cannot be empty");
            }
            if let Some(lower) = base.get_mut(role).and_then(toml::Value::as_table_mut) {
                clear_remote_defaults(lower, upper);
            }
        }
    }
    if let Some(upper) = layer.get("confluence")
        && let Some(lower) = base
            .get_mut("confluence")
            .and_then(toml::Value::as_table_mut)
    {
        clear_credentials(lower, upper);
    }
    if let Some(providers) = layer.get("providers").and_then(toml::Value::as_table) {
        for (id, upper) in providers {
            ensure!(
                !id.is_empty()
                    && id.len() <= 96
                    && id
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-')),
                "provider names must be 1..=96 ASCII letters, digits, hyphens or underscores"
            );
            if let Some(lower) = base
                .get_mut("providers")
                .and_then(|p| p.get_mut(id))
                .and_then(toml::Value::as_table_mut)
            {
                if matches!(id.as_str(), "openai" | "claude") {
                    for key in ["type", "base_url"] {
                        ensure!(
                            upper.get(key).is_none_or(|v| Some(v) == lower.get(key)),
                            "providers.{id}.{key} is fixed. Give a custom provider its own name"
                        );
                    }
                }
                clear_credentials(lower, upper);
                clear_remote_defaults(lower, upper);
            }
        }
    }
    Ok(())
}

impl Provider {
    fn apply(&self, model: &mut Model) {
        model.provider_kind = self.kind;
        model.base_url.clone_from(&self.base_url);
        model.api_key_env.clone_from(&self.api_key_env);
        model.api_key_keyring.clone_from(&self.api_key_keyring);
        model.context_limit = model.context_limit.or(self.context_limit);
        // Explicit model JSON selects local counting over a remote default.
        if model.tokenizer_source.is_none() && model.tokenizer.is_none() {
            model.tokenizer_source = self.tokenizer_source;
        }
        if model.tokenizer_source == Some(TokenizerSource::Remote) {
            if model.tokenize_field.is_none() {
                model.tokenize_field.clone_from(&self.tokenize_field);
            }
            if model.tokenize_endpoint.is_none() {
                model.tokenize_endpoint.clone_from(&self.tokenize_endpoint);
            }
        } else if model.tokenizer.is_none() {
            model.tokenizer.clone_from(&self.tokenizer);
        }
    }

    fn checked_model(&self, id: &str) -> Result<Model> {
        let section = format!("providers.{id}");
        let mut model = Model {
            provider: id.to_owned(),
            // Validate even unused provider defaults, including fields
            // ignored at runtime when local counting is selected.
            tokenize_endpoint: self.tokenize_endpoint.clone(),
            tokenize_field: self.tokenize_field.clone(),
            ..Model::default()
        };
        self.apply(&mut model);
        model.endpoint_url(&section)?;
        model.validate(&section)?;
        ensure!(
            self.context_limit != Some(0),
            "{section}.context_limit must be positive"
        );
        ensure!(
            id != "openai" || self.tokenizer_source != Some(TokenizerSource::Remote),
            "OpenAI has no remote tokenizer endpoint. Use a local tokenizer or a custom provider"
        );
        Ok(model)
    }
}

impl Config {
    /// Resolve a provider even when no model uses it yet. Only credential
    /// references are copied. The credential store is never opened here.
    pub fn provider_model(&self, id: &str) -> Result<Model> {
        let provider = self
            .providers
            .get(id)
            .with_context(|| format!("unknown provider '{id}'"))?;
        provider.checked_model(id)
    }

    pub(super) fn resolve_providers(&mut self, layers: &LayerTables<'_>) -> Result<()> {
        for (id, provider) in &mut self.providers {
            if let Some(path) = &mut provider.tokenizer {
                let source = layers
                    .iter()
                    .rev()
                    .find(|(_, table)| {
                        table
                            .get("providers")
                            .and_then(|p| p.get(id))
                            .and_then(|p| p.get("tokenizer"))
                            .is_some()
                    })
                    .context("missing provider tokenizer layer")?
                    .0;
                ensure!(
                    !path.as_os_str().is_empty(),
                    "providers.{id}.tokenizer cannot be empty"
                );
                *path = source
                    .file
                    .parent()
                    .context("missing config directory")?
                    .join(&*path);
            }
        }
        for (role, model) in [
            ("chat", &mut self.chat),
            ("embeddings", &mut self.embeddings),
            ("reranker", &mut self.reranker.endpoint),
        ] {
            if model.provider.is_empty() {
                ensure!(
                    model.model.is_empty()
                        && model.tokenizer_source != Some(TokenizerSource::Remote),
                    "configure {role}.provider with the name of a built-in or custom provider"
                );
                continue;
            }
            let provider = self.providers.get(&model.provider).with_context(|| {
                format!(
                    "{role}.provider references unknown provider '{}'",
                    model.provider
                )
            })?;
            provider.apply(model);
        }
        Ok(())
    }

    pub(super) fn validate_models(&self) -> Result<()> {
        for (id, provider) in &self.providers {
            provider.checked_model(id)?;
        }
        for (role, model, chat_api) in [
            ("chat", &self.chat, true),
            ("embeddings", &self.embeddings, false),
            (
                "reranker",
                &self.reranker.endpoint,
                matches!(self.reranker.api, RerankApi::Chat),
            ),
        ] {
            model.validate(role)?;
            // Rust callers may edit a loaded config before Rag::new. Do not
            // allow an updated endpoint to reuse a provider's old credential.
            if !model.provider.is_empty() {
                ensure!(
                    self.providers.get(&model.provider).is_some_and(|p| p.kind
                        == model.provider_kind
                        && p.base_url == model.base_url
                        && p.api_key_keyring == model.api_key_keyring
                        && p.api_key_env == model.api_key_env),
                    "{role}.provider no longer matches the configured endpoint or credential. Reload the configuration"
                );
            }
            ensure!(
                !model.is_anthropic() || chat_api,
                "Anthropic supports chat and reranking with reranker.api = \"chat\" only. Choose a compatible {role}.provider"
            );
            ensure!(
                model.provider != "openai" || role != "reranker" || chat_api,
                "OpenAI requires reranker.api = \"chat\""
            );
            ensure!(
                model.provider != "openai"
                    || model.tokenizer_source != Some(TokenizerSource::Remote),
                "OpenAI has no remote tokenizer endpoint. Use a local tokenizer or a custom {role}.provider"
            );
            ensure!(
                chat_api || model.tokenize_field.as_deref() != Some("messages"),
                "{role}.tokenize_field = \"messages\" requires a chat API"
            );
        }
        Ok(())
    }
}
