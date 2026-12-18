use std::{collections::HashMap, rc::Rc, sync::Arc};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};

use crate::{
    Config, Hit,
    budget::Window,
    cache::Cache,
    config::{AskSettings, Model, TokenizerSource},
    http::Endpoint,
    tokenize::RemoteTokenizer,
};

pub(crate) struct Remote {
    endpoint: Arc<Endpoint>,
    window: Window,
    cache: Option<Rc<Cache>>,
}

#[derive(Deserialize)]
struct Embeddings {
    data: Vec<Embedding>,
}

#[derive(Deserialize)]
struct Embedding {
    index: usize,
    embedding: Vec<f32>,
}

impl Remote {
    pub fn new(settings: &Config, cfg: &Model, section: &str) -> Result<Self> {
        Self::open(settings, cfg, section, false)
    }

    pub fn for_index(settings: &Config, rebuild: bool) -> Result<Self> {
        Self::open(settings, &settings.embeddings, "embeddings", rebuild)
    }

    fn open(settings: &Config, cfg: &Model, section: &str, rebuild: bool) -> Result<Self> {
        let endpoint = Arc::new(Endpoint::new(settings, cfg, section)?);
        let remote_tokens = cfg.tokenizer_source == Some(TokenizerSource::Remote);
        let cache = (settings.cache.enabled && (section == "embeddings" || remote_tokens))
            .then(|| Cache::new(settings, cfg, &endpoint, section, rebuild).map(Rc::new))
            .transpose()?;
        let mut window = if remote_tokens {
            Window::remote(
                cfg.context_limit.unwrap_or(settings.context_limit),
                RemoteTokenizer::new(endpoint.clone(), cfg, cache.clone()),
            )
        } else {
            // Resolve after CLI and environment path overrides have been applied.
            ensure!(
                cfg.tokenizer_source != Some(TokenizerSource::Local)
                    || cfg.tokenizer.is_some()
                    || settings.paths.tokenizer.is_some(),
                "local tokenization requires {section}.tokenizer or paths.tokenizer"
            );
            Window::new(settings, cfg.context_limit, cfg.tokenizer.as_deref())?
        };
        window.anthropic = endpoint.anthropic;
        Ok(Self {
            endpoint,
            window,
            cache,
        })
    }

    pub(crate) fn fits(&self, route: &str, body: &Value) -> Result<bool> {
        Ok(self.window.cost(route, body)? <= self.window.input_limit())
    }

    /// A later tokenizer response or cache hit can advertise a smaller window
    /// than the one we used to select earlier documents. Repeat only planning,
    /// never generation. Previously measured prompts reuse their exact counts.
    pub(crate) fn plan<T>(&self, mut build: impl FnMut() -> Result<T>) -> Result<T> {
        for _ in 0..8 {
            let before = self.window.limit();
            let candidate = build()?;
            if self.window.limit() == before {
                return Ok(candidate);
            }
        }
        anyhow::bail!("tokenizer repeatedly reduced max_model_len while fitting context")
    }

    pub(crate) fn post<T: DeserializeOwned>(&self, route: &str, body: Value) -> Result<T> {
        // The last check before transport applies to every model request,
        // including both reranking protocols and individual query embeddings.
        let cost = self.window.cost(route, &body)?;
        ensure!(
            cost <= self.window.input_limit(),
            "{route} context limit exceeded ({cost} > {})",
            self.window.input_limit()
        );
        tracing::trace!(
            tokens = cost,
            context_limit = self.window.limit(),
            "checked model request"
        );
        if self.endpoint.anthropic {
            ensure!(
                route == "chat/completions",
                "Anthropic requires a chat request"
            );
            let mut input = self.endpoint.anthropic_input(&body["messages"])?;
            input["max_tokens"] = json!(self.window.limit() - cost);
            return self.endpoint.send("messages", &input);
        }
        self.endpoint.send(route, &body)
    }

    /// Return L2-normalized vectors in input order, including for servers that
    /// return batch items out of order.
    pub fn embed(&self, inputs: &[&str], dimension: &mut Option<usize>) -> Result<Vec<Vec<f32>>> {
        self.embed_observed(inputs, dimension, |_, _| Ok(()))
    }

    /// Persist a validated provider response before requesting the next part of
    /// a batch split to fit a token window. The optional model cache is separate.
    pub(crate) fn embed_observed(
        &self,
        inputs: &[&str],
        dimension: &mut Option<usize>,
        mut received: impl FnMut(&[usize], &[Vec<f32>]) -> Result<()>,
    ) -> Result<Vec<Vec<f32>>> {
        self.window.start_batch();
        let costs = inputs
            .iter()
            .map(|text| self.window.embedding(text))
            .collect::<Result<Vec<_>>>()?;
        let limit = self.window.limit();
        if let Some(size) = costs.iter().find(|&&n| n > limit) {
            anyhow::bail!(
                "embedding context limit exceeded ({size} > {limit}). Shorten the query or reduce chunking.size"
            );
        }
        // Check the entire batch against the current window before using any
        // cache hit. Preserve original positions when hits interleave with misses.
        let mut vectors = vec![vec![]; inputs.len()];
        let mut missing = vec![];
        let mut seen = HashMap::new();
        let mut duplicates = vec![];
        for (i, &text) in inputs.iter().enumerate() {
            if let Some(cache) = &self.cache {
                if let Some(previous) = seen.insert(text, i) {
                    duplicates.push((i, previous));
                    continue;
                }
                if let Some(vector) = cache.embedding(text, *dimension)? {
                    *dimension = Some(vector.len());
                    vectors[i] = vector;
                    continue;
                }
            }
            missing.push(i);
        }
        tracing::debug!(
            inputs = inputs.len(),
            cached = inputs.len() - missing.len() - duplicates.len(),
            duplicates = duplicates.len(),
            pending = missing.len(),
            "embedding batch prepared"
        );
        let mut first = 0;
        while first < missing.len() {
            let mut end = first;
            let mut remaining = limit;
            while end < missing.len() && costs[missing[end]] <= remaining {
                remaining -= costs[missing[end]];
                end += 1;
            }
            let batch = &missing[first..end];
            let texts: Vec<_> = batch.iter().map(|&i| inputs[i]).collect();
            let values = self.embed_batch(&texts, dimension)?;
            received(batch, &values)?;
            if let Some(cache) = &self.cache {
                cache.save_embeddings(&texts, &values)?;
            }
            for (&i, vector) in batch.iter().zip(values) {
                vectors[i] = vector;
            }
            first = end;
        }
        for (i, previous) in duplicates {
            vectors[i] = vectors[previous].clone();
        }
        Ok(vectors)
    }

    fn embed_batch(&self, inputs: &[&str], dimension: &mut Option<usize>) -> Result<Vec<Vec<f32>>> {
        let mut result: Embeddings = self.post(
            "embeddings",
            json!({"model": self.endpoint.model, "input": inputs}),
        )?;
        ensure!(
            result.data.len() == inputs.len(),
            "embedding count mismatch (expected {}, got {})",
            inputs.len(),
            result.data.len()
        );
        result.data.sort_unstable_by_key(|row| row.index);
        result.data.into_iter().enumerate().map(|(i, row)| {
            ensure!(row.index == i, "duplicate or invalid embedding index");
            let mut vec = row.embedding;
            ensure!(!vec.is_empty(), "empty embedding");
            let expected = *dimension.get_or_insert(vec.len());
            ensure!(vec.len() == expected, "embedding dimension mismatch (expected {expected}, got {}). Check the model and rebuild the index", vec.len());
            let norm = vec.iter().map(|&v| f64::from(v).powi(2)).sum::<f64>().sqrt();
            ensure!(norm.is_finite() && norm > 0., "invalid or zero-length embedding");
            for v in &mut vec {
                *v = (f64::from(*v) / norm) as f32;
            }
            Ok(vec)
        }).collect()
    }

    pub fn answer(
        &self,
        question: &str,
        hits: Vec<Hit>,
        settings: &AskSettings,
    ) -> Result<crate::Answer> {
        let mode = settings.citations;
        let (prompts, hits) = self.plan(|| {
            let mut evidence = hits.clone();
            let prompts = crate::answer::messages(
                &self.window,
                question,
                &mut evidence,
                mode,
                settings.verify,
            )?;
            Ok((prompts, evidence))
        })?;
        let draft = self.complete(prompts.draft, settings, false)?;
        let Some(review) = prompts.review else {
            return crate::answer::render(draft, hits, mode, None);
        };
        // Never expand local file handles or drop evidence between passes.
        let messages = review.messages(&draft);
        let reply = self
            .complete(messages, settings, true)
            .context("answer verification failed")?;
        let result = crate::verify::resolve(&reply, draft, hits, mode)
            .context("answer verification failed")?;
        tracing::debug!(verdict = ?result.verification, "reviewed answer");
        Ok(result)
    }

    fn complete(&self, messages: Value, settings: &AskSettings, review: bool) -> Result<String> {
        let mut body = json!({"model": self.endpoint.model, "messages": messages, "stream": false});
        if review && settings.verify_json_mode && !self.endpoint.anthropic {
            body["response_format"] = json!({"type": "json_object"});
        }
        let result = self.chat_completion(body, settings.verify);
        if settings.verify && !review {
            result.context("answer verification requires a complete draft")
        } else {
            result
        }
    }

    pub(crate) fn chat_completion(&self, body: Value, strict: bool) -> Result<String> {
        // Inspect fields explicitly. Type errors from a provider-controlled
        // response must never include message content in CLI diagnostics.
        let result: Value = self.post("chat/completions", body)?;
        if self.endpoint.anthropic {
            return anthropic_text(&result);
        }
        let choice = result
            .pointer("/choices/0")
            .context("chat/completions returned no answer")?;
        if strict {
            ensure!(
                (choice["finish_reason"].is_null() || choice["finish_reason"] == "stop")
                    && (choice["message"]["refusal"].is_null()
                        || choice["message"]["refusal"] == ""),
                "a complete response is required. The model stopped early or declined"
            );
        }
        choice
            .pointer("/message/content")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .map(str::to_owned)
            .context("chat/completions returned no answer")
    }
}

fn anthropic_text(reply: &Value) -> Result<String> {
    ensure!(
        reply["error"].is_null()
            && matches!(
                reply["stop_reason"].as_str(),
                Some("end_turn" | "stop_sequence")
            ),
        "Anthropic Messages did not complete. The model stopped early or declined"
    );
    let blocks = reply["content"]
        .as_array()
        .context("missing Anthropic content")?;
    let mut text = String::new();
    for block in blocks {
        match block["type"].as_str() {
            Some("text") => {
                text.push_str(block["text"].as_str().context("invalid Anthropic text")?)
            }
            // Only visible text belongs in answers, scores or review prompts.
            Some("thinking" | "redacted_thinking") => {}
            _ => anyhow::bail!("unexpected Anthropic content block"),
        }
    }
    ensure!(
        !text.trim().is_empty(),
        "Anthropic Messages returned no answer"
    );
    Ok(text)
}
