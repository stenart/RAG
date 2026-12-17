//! Offline final-pass check. No database or remote endpoint is touched here.
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{Config, budget::Window, injection};

#[derive(Deserialize)]
pub struct FitRequest {
    pub prompt: Value,
    pub context_limit: Option<usize>,
    pub reference: Option<String>,
}

#[derive(Serialize, Debug)]
pub struct Fitted {
    pub messages: Value,
    pub tokens: usize,
    pub limit: usize,
    pub chunks: usize,
}

// A tag found in arbitrary user or tool text is not evidence that we added it.
// Only consider a complete, matching synthetic part of the latest user turn.
fn position(prompt: &Value, reference: &str) -> Option<(usize, usize)> {
    let messages = prompt["messages"].as_array()?;
    let user = messages.iter().rposition(|m| m["role"] == "user")?;
    let parts = messages[user]["content"].as_array()?;
    let part = parts
        .iter()
        .position(|p| p["type"] == "text" && p["text"] == reference)?;
    Some((user, part))
}

pub(crate) fn fit(cfg: &Config, request: FitRequest) -> Result<Fitted> {
    let mut prompt = request.prompt;
    ensure!(
        prompt["messages"].is_array(),
        "fit requires prompt.messages"
    );
    let settings = &cfg.injection;
    let window = Window::new(cfg, settings.context_limit, settings.tokenizer.as_deref())?;
    let limit = request
        .context_limit
        .filter(|&n| n > 0)
        .unwrap_or(window.limit())
        .min(window.limit());
    let mut tokens = window.chat(&prompt)?;
    let mut chunks = 0;
    if let Some(reference) = request.reference.filter(|s| !s.is_empty())
        && let Some((user, part)) = position(&prompt, &reference)
    {
        chunks = reference
            .lines()
            .filter(|line| line.starts_with('{'))
            .count();
        if !settings.enabled || tokens > limit {
            // Count the immutable prompt once. The separating comma and JSON
            // punctuation at a part boundary can affect tokenizer merges, so
            // recheck the complete prompt after fitting the variable portion.
            let parts = prompt["messages"][user]["content"]
                .as_array_mut()
                .context("missing text parts")?;
            let mut saved = parts.remove(part);
            tokens = window.chat(&prompt)?;
            chunks = 0;
            if settings.enabled && tokens < limit {
                let mut available = limit - tokens;
                // Refit once if boundary merges cost more than expected.
                // Keep the verified bare prompt if the second attempt still overflows.
                for _ in 0..2 {
                    let update = injection::resize(&reference, |candidate| {
                        saved["text"] = Value::String(candidate.to_owned());
                        Ok(window.count(&saved.to_string())? < available)
                    })?;
                    if update.chunks == 0 {
                        break;
                    }
                    saved["text"] = Value::String(update.context);
                    prompt["messages"][user]["content"]
                        .as_array_mut()
                        .context("missing text parts")?
                        .insert(part, saved);
                    let total = window.chat(&prompt)?;
                    if total <= limit {
                        tokens = total;
                        chunks = update.chunks;
                        break;
                    }
                    saved = prompt["messages"][user]["content"]
                        .as_array_mut()
                        .context("missing text parts")?
                        .remove(part);
                    available = available.saturating_sub(total - limit);
                }
            }
        }
    }
    ensure!(
        tokens <= limit,
        "context limit exceeded ({tokens} > {limit}) even without removable RAG context"
    );
    Ok(Fitted {
        messages: prompt["messages"].take(),
        tokens,
        limit,
        chunks,
    })
}
