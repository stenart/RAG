//! Text and structured chat tokenization. OpenCode prompt fitting stays local.
use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    io::Read,
    rc::Rc,
    sync::Arc,
};

use anyhow::{Context, Result, ensure};
use reqwest::StatusCode;
use serde_json::{Value, json};

use crate::{cache::Cache, config::Model, http::Endpoint};

// The doctor report can safely display this error. Keep it limited to
// HTTP status codes, known config sections and allowlisted field names.
#[derive(Debug)]
pub(crate) struct SchemaError {
    status: u16,
    section: String,
    field: String,
    expected: Option<&'static str>,
}

impl std::fmt::Display for SchemaError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Tokenizer returned HTTP {} for field {}. Check [{}] tokenize_endpoint and ",
            self.status, self.field, self.section
        )?;
        if let Some(name) = self.expected {
            write!(f, "tokenize_field = \"{name}\".")
        } else {
            f.write_str("tokenize_field. Native vLLM usually expects tokenize_endpoint = \"/tokenize\" and tokenize_field = \"prompt\". Preserve any server path prefix.")
        }
    }
}

impl std::error::Error for SchemaError {}

pub(crate) struct RemoteTokenizer {
    endpoint: Arc<Endpoint>,
    path: String,
    // Explicit overrides are fixed. Otherwise pin the first validated schema
    // for the lifetime of this model client.
    field: RefCell<Option<String>>,
    max_model_len: Cell<usize>,
    cache: Option<Rc<Cache>>,
    // One instance per model and operation. Never retain the text itself.
    counts: RefCell<HashMap<blake3::Hash, usize>>,
}

fn default_path(base: &str) -> String {
    // Preserve a reverse proxy prefix, including with a versioned model API.
    let prefix = match base.rsplit_once('/') {
        Some((prefix, version))
            if version
                .strip_prefix('v')
                .is_some_and(|v| !v.is_empty() && v.bytes().all(|c| c.is_ascii_digit())) =>
        {
            prefix
        }
        _ => base,
    };
    format!("{prefix}/v1/tokenize")
}

fn default_field(path: &str) -> &'static str {
    if path == "/tokenize" {
        "prompt"
    } else {
        "text"
    }
}

// FastAPI validation responses may echo documents and credentials. Only
// recognize a single supported missing field and discard all other content.
fn missing_field(response: impl Read, sent: &str) -> Option<&'static str> {
    const LIMIT: u64 = 64 * 1024;
    let mut bytes = vec![];
    response.take(LIMIT + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 > LIMIT {
        return None;
    }
    let reply: Value = serde_json::from_slice(&bytes).ok()?;
    let mut missing = None;
    for error in reply["detail"].as_array()? {
        let loc = error["loc"].as_array()?;
        if loc.first()? != "body" {
            return None;
        }
        let field = match loc.as_slice() {
            [_, name] => name.as_str()?,
            // vLLM accepts either a completion prompt or a chat message list.
            // Only raw text is appropriate for embeddings and reranking.
            [_, schema, name] if schema == "TokenizeCompletionRequest" => name.as_str()?,
            [_, schema, ..] if schema == "TokenizeChatRequest" => continue,
            _ => return None,
        };
        match error["type"].as_str()? {
            "extra_forbidden" | "value_error.extra" if field == sent => continue,
            "missing" | "value_error.missing" if missing.is_none() && field != sent => {
                missing = Some(
                    ["prompt", "input", "content", "text"]
                        .into_iter()
                        .find(|&name| name == field)?,
                );
            }
            _ => return None,
        }
    }
    missing
}

fn integer(value: &Value) -> Result<usize> {
    value
        .as_u64()
        .and_then(|n| n.try_into().ok())
        .context("tokenize expected a nonnegative integer")
}

fn parse_reply(reply: &Value, text: &str) -> Result<(usize, Option<usize>)> {
    ensure!(
        reply["error"].is_null() && (reply["truncated"].is_null() || reply["truncated"] == false),
        "tokenize returned an error or truncated the text"
    );
    let mut count = None;
    for name in [
        "count",
        "token_count",
        "num_tokens",
        "tokens",
        "input_tokens",
    ] {
        let Some(value) = reply.get(name) else {
            continue;
        };
        let n = if name == "tokens" {
            let tokens = value
                .as_array()
                .context("tokenize expected a tokens array")?;
            ensure!(
                tokens.iter().all(|t| t.is_u64() || t.is_string()),
                "tokenize returned invalid tokens"
            );
            tokens.len()
        } else {
            integer(value)?
        };
        ensure!(
            count.is_none_or(|previous| previous == n),
            "tokenize returned conflicting counts"
        );
        count = Some(n);
    }
    let count = count.context("tokenize returned no token count or tokens array")?;
    ensure!(
        count > 0 || text.is_empty(),
        "tokenize returned zero tokens for nonempty input"
    );
    let limit = reply.get("max_model_len").map(integer).transpose()?;
    ensure!(
        limit != Some(0),
        "tokenize returned an invalid max_model_len"
    );
    Ok((count, limit))
}

impl RemoteTokenizer {
    pub fn new(endpoint: Arc<Endpoint>, cfg: &Model, cache: Option<Rc<Cache>>) -> Self {
        Self {
            path: cfg.tokenize_endpoint.clone().unwrap_or_else(|| {
                if endpoint.anthropic {
                    "messages/count_tokens".into()
                } else {
                    default_path(endpoint.base_path())
                }
            }),
            field: RefCell::new(cfg.tokenize_field.clone()),
            endpoint,
            cache,
            max_model_len: Cell::new(usize::MAX),
            counts: RefCell::new(HashMap::new()),
        }
    }

    pub fn limit(&self) -> usize {
        self.max_model_len.get()
    }

    /// A structured count includes the provider's chat template, so the
    /// generic framing estimate for serialized text must not be added again.
    pub fn structured_chat(&self, messages: &Value) -> Result<Option<usize>> {
        let body = if self.endpoint.anthropic {
            self.endpoint.anthropic_input(messages)?
        } else if self.field.borrow().as_deref() == Some("messages") {
            json!({"model": self.endpoint.model, "messages": messages})
        } else {
            return Ok(None);
        };
        let input = body.to_string();
        let count = self.cached_count(&input, || {
            let reply: Value = self.endpoint.send(&self.path, &body)?;
            ensure!(
                !self.endpoint.anthropic || reply.get("input_tokens").is_some(),
                "count_tokens returned no input_tokens"
            );
            parse_reply(&reply, &input).context("invalid chat token count")
        })?;
        Ok(Some(count))
    }

    pub fn count(&self, text: &str) -> Result<usize> {
        self.cached_count(text, || self.fetch(text))
    }

    fn cached_count(
        &self,
        text: &str,
        fetch: impl FnOnce() -> Result<(usize, Option<usize>)>,
    ) -> Result<usize> {
        let key = blake3::hash(text.as_bytes());
        if let Some(&n) = self.counts.borrow().get(&key) {
            return Ok(n);
        }
        let (n, limit) = if let Some(cache) = &self.cache
            && let Some(cached) = cache.tokens(text)?
        {
            cached
        } else {
            let reply = fetch()?;
            if let Some(cache) = &self.cache {
                cache.save_tokens(text, reply.0, reply.1)?;
            }
            reply
        };
        if let Some(limit) = limit {
            self.max_model_len.set(self.limit().min(limit));
        }
        self.counts.borrow_mut().insert(key, n);
        Ok(n)
    }

    fn fetch(&self, text: &str) -> Result<(usize, Option<usize>)> {
        let mut selected = self.field.borrow_mut();
        let mut field = selected
            .as_deref()
            .unwrap_or_else(|| default_field(&self.path));
        let send = |name: &str| {
            let body = json!({"model": self.endpoint.model, (name): text});
            self.endpoint.post(&self.path, &body)
        };
        let mut response = send(field)?;
        let schema_error = |status: StatusCode, field: &str, expected| SchemaError {
            status: status.as_u16(),
            section: self.endpoint.section.clone(),
            field: field.to_owned(),
            expected,
        };
        if response.status() == StatusCode::UNPROCESSABLE_ENTITY {
            let status = response.status();
            let expected = missing_field(response, field);
            let Some(name) = expected.filter(|_| selected.is_none()) else {
                return Err(schema_error(status, field, expected).into());
            };
            // Retry the same text on the same origin and route exactly once.
            tracing::debug!(field = name, "retrying tokenizer after HTTP 422");
            field = name;
            response = send(field)?;
        }
        let status = response.status();
        if matches!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY | StatusCode::NOT_FOUND
        ) {
            return Err(schema_error(status, field, None).into());
        }
        let reply: Value = self.endpoint.decode(&self.path, response)?;
        let counts = parse_reply(&reply, text).context("invalid tokenize response")?;
        if selected.is_none() {
            *selected = Some(field.to_owned());
        }
        Ok(counts)
    }

    // Indexing may stream arbitrarily many chunks. Clear between batches only,
    // so the preflight and final checks of a batch always share counts.
    pub fn start_batch(&self) {
        if self.counts.borrow().len() >= 1024 {
            self.counts.borrow_mut().clear();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_preserves_mount_point_and_uses_v1_once() {
        for (base, expected) in [
            ("", "/v1/tokenize"),
            ("/v1", "/v1/tokenize"),
            ("/model/v1", "/model/v1/tokenize"),
            ("/model/v2", "/model/v1/tokenize"),
            ("/proxy", "/proxy/v1/tokenize"),
        ] {
            assert_eq!(default_path(base), expected);
        }
    }

    #[test]
    fn accepts_consistent_counts_and_an_advertised_window() {
        assert_eq!(
            parse_reply(&json!({"count":2,"tokens":[0,8],"max_model_len":16}), "abc").unwrap(),
            (2, Some(16))
        );
        assert_eq!(
            parse_reply(&json!({"num_tokens":1,"tokens":["文"]}), "文").unwrap(),
            (1, None)
        );
    }

    #[test]
    fn rejects_bad_counts_even_if_a_second_field_looks_valid() {
        for reply in [
            json!({}),
            json!({"count":0}),
            json!({"count":-1}),
            json!({"tokens":[]}),
            json!({"tokens":[null]}),
            json!({"count":1.5}),
            json!({"tokens":[0],"count":3}),
            json!({"token_count":"2","count":2}),
            json!({"count":1,"max_model_len":0}),
            json!({"count":1,"truncated":true}),
            json!({"count":1,"error":"failed"}),
        ] {
            assert!(parse_reply(&reply, "abc").is_err(), "{reply}");
        }
    }
}
