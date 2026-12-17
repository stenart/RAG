//! Text tokenization for retrieval models. OpenCode prompt fitting stays local.
use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    rc::Rc,
    sync::Arc,
};

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};

use crate::{cache::Cache, config::Model, http::Endpoint};

pub(crate) struct RemoteTokenizer {
    endpoint: Arc<Endpoint>,
    path: String,
    field: String,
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

fn integer(value: &Value) -> Result<usize> {
    value
        .as_u64()
        .and_then(|n| n.try_into().ok())
        .context("tokenize expected a nonnegative integer")
}

fn parse_reply(reply: &Value, text: &str) -> Result<(usize, Option<usize>)> {
    ensure!(
        reply["error"].is_null() && reply["truncated"] != true,
        "tokenize returned an error or truncated the text"
    );
    let mut count = None;
    for name in ["count", "token_count", "num_tokens", "tokens"] {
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
            path: cfg
                .tokenize_endpoint
                .clone()
                .unwrap_or_else(|| default_path(endpoint.base_path())),
            field: cfg
                .tokenize_field
                .clone()
                .unwrap_or_else(|| "text".to_owned()),
            endpoint,
            cache,
            max_model_len: Cell::new(usize::MAX),
            counts: RefCell::new(HashMap::new()),
        }
    }

    pub fn limit(&self) -> usize {
        self.max_model_len.get()
    }

    pub fn count(&self, text: &str) -> Result<usize> {
        let key = blake3::hash(text.as_bytes());
        if let Some(&n) = self.counts.borrow().get(&key) {
            return Ok(n);
        }
        let (n, limit) = if let Some(cache) = &self.cache
            && let Some(cached) = cache.tokens(text)?
        {
            cached
        } else {
            let reply = self.fetch(text)?;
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
        let body = json!({"model": self.endpoint.model, (self.field.as_str()): text});
        let reply: Value = self
            .endpoint
            .send(&self.path, &body)
            .with_context(|| format!("tokenization failed for model {}", self.endpoint.model))?;
        parse_reply(&reply, text).with_context(|| {
            format!(
                "invalid tokenize response for model {}",
                self.endpoint.model
            )
        })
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
