//! Shared request accounting. A model has one context window, not per-direction quotas.
use std::{fs, path::Path};

use anyhow::{Context, Result, anyhow, bail};
use serde_json::Value;
use tokenizers::Tokenizer;

use crate::{Config, chunk::load_tokenizer, tokenize::RemoteTokenizer};

enum Counter {
    Bytes,
    Local(Box<Tokenizer>),
    Remote(RemoteTokenizer),
}

pub(crate) struct Window {
    limit: usize,
    counter: Counter,
}

impl Window {
    pub fn new(cfg: &Config, limit: Option<usize>, path: Option<&Path>) -> Result<Self> {
        let path = path.or(cfg.paths.tokenizer.as_deref());
        let tokenizer = path
            .map(|p| {
                let bytes = fs::read(p)
                    .with_context(|| format!("cannot read tokenizer {}", p.display()))?;
                load_tokenizer(&bytes)
            })
            .transpose()?;
        Ok(Self {
            limit: limit.unwrap_or(cfg.context_limit),
            counter: match tokenizer {
                Some(t) => Counter::Local(Box::new(t)),
                None => Counter::Bytes,
            },
        })
    }

    pub fn remote(limit: usize, tokenizer: RemoteTokenizer) -> Self {
        Self {
            limit,
            counter: Counter::Remote(tokenizer),
        }
    }

    pub fn limit(&self) -> usize {
        match &self.counter {
            Counter::Remote(t) => self.limit.min(t.limit()),
            _ => self.limit,
        }
    }

    pub fn start_batch(&self) {
        if let Counter::Remote(t) = &self.counter {
            t.start_batch();
        }
    }

    /// Byte accounting is intentionally conservative for byte-level BPE models.
    pub fn count(&self, text: &str) -> Result<usize> {
        match &self.counter {
            Counter::Remote(t) => t.count(text),
            Counter::Local(t) => Ok(t
                .encode(text, false)
                .map_err(|e| anyhow!("cannot measure context tokens: {e}"))?
                .len()),
            Counter::Bytes => Ok(text.len()),
        }
    }

    pub fn embedding(&self, text: &str) -> Result<usize> {
        match &self.counter {
            Counter::Remote(t) => t.count(text),
            Counter::Local(t) => Ok(t
                .encode(text, true)
                .map_err(|e| anyhow!("cannot measure embedding tokens: {e}"))?
                .len()
                .max(1)),
            Counter::Bytes => Ok(text.len() + 2),
        }
    }

    // Include role boundaries, escaping and structured fields. The provider's
    // exact private chat template isn't available from an OpenAI-style API.
    pub fn chat(&self, prompt: &Value) -> Result<usize> {
        self.count(&prompt.to_string())?
            .checked_add(8)
            .context("chat context token count overflow")
    }

    pub fn cost(&self, route: &str, body: &Value) -> Result<usize> {
        match route {
            "embeddings" => {
                let mut cost = 0usize;
                for input in body["input"]
                    .as_array()
                    .context("missing embedding inputs")?
                {
                    let n = self.embedding(input.as_str().context("invalid embedding input")?)?;
                    cost = cost
                        .checked_add(n)
                        .context("embedding token count overflow")?;
                }
                Ok(cost)
            }
            "rerank" => {
                // A cross-encoder pairs every document with the entire query.
                let query = self.count(body["query"].as_str().context("missing rerank query")?)?;
                let overhead = query
                    .checked_add(4)
                    .context("reranker token count overflow")?;
                anyhow::ensure!(
                    overhead <= self.limit(),
                    "reranker context limit exceeded by the query"
                );
                let mut cost = 0usize;
                for doc in body["documents"]
                    .as_array()
                    .context("missing rerank documents")?
                {
                    let n = self.count(doc.as_str().context("invalid rerank text")?)?;
                    cost = cost
                        .checked_add(overhead)
                        .and_then(|v| v.checked_add(n))
                        .context("reranker token count overflow")?;
                    if cost > self.limit() {
                        break;
                    }
                }
                Ok(cost)
            }
            "chat/completions" => self.chat(&body["messages"]),
            _ => bail!("no context accounting for {route}"),
        }
    }
}

/// Search UTF-8 boundaries. Never return an unchecked prefix, even when
/// tokenization is non-monotonic near a merge or a special token.
pub(crate) fn fitting_prefix(
    text: &str,
    mut fits: impl FnMut(&str) -> Result<bool>,
) -> Result<Option<&str>> {
    let boundaries: Vec<_> = text.char_indices().map(|(i, _)| i).collect();
    let (mut low, mut high) = (1, boundaries.len());
    let mut best = None;
    while low < high {
        let mid = low + (high - low) / 2;
        let excerpt = text[..boundaries[mid]].trim_end();
        if fits(excerpt)? {
            if !excerpt.is_empty() {
                best = Some(excerpt);
            }
            low = mid + 1;
        } else {
            high = mid;
        }
    }
    Ok(best)
}
