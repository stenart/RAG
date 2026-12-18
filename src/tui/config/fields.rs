//! Expand the same field definitions as the commented template into a form
//! for the providers, sources and credential slots in this configuration.
use std::{collections::BTreeSet, path::PathBuf};

use rust_rag::{Config, config::TokenizerSource, settings};
use toml::{Table, Value};

pub(super) struct Row {
    pub path: String,
    pub group: String,
    pub help: &'static str,
    pub default: String,
    pub local: Option<String>,
    pub effective: String,
    pub origin: String,
}

fn get<'a>(table: &'a Table, path: &str) -> Option<&'a Value> {
    let mut keys = path.split('.');
    let first = table.get(keys.next()?)?;
    keys.try_fold(first, |v, key| v.get(key))
}

pub(super) fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 96
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

fn names(tables: &[Table], path: &str) -> BTreeSet<String> {
    tables
        .iter()
        .filter_map(|t| get(t, path)?.as_table())
        .flat_map(|t| t.keys().filter(|name| valid_name(name)).cloned())
        .collect()
}

// The parsed config has already applied the provider's defaults. Locate the
// input responsible for each inherited value without reopening any file.
fn inherited(path: &str, merged: &Table, cfg: &Config) -> Option<String> {
    let (role, key) = path.split_once('.')?;
    let model = match role {
        "chat" => Some(&cfg.chat),
        "embeddings" => Some(&cfg.embeddings),
        "reranker" => Some(&cfg.reranker.endpoint),
        "injection" => None,
        _ => return None,
    };
    if let Some(model) = model {
        let remote = model.tokenizer_source == Some(TokenizerSource::Remote);
        match key {
            "context_limit" => (),
            "tokenizer_source" if model.tokenizer_source.is_some() => (),
            "tokenizer" if !remote => (),
            "tokenize_field" | "tokenize_endpoint" if remote => (),
            _ => return None,
        }
        let candidate = format!("providers.{}.{key}", model.provider);
        if get(merged, &candidate).is_some() {
            return Some(candidate);
        }
    }
    match key {
        "context_limit" => Some("context_limit".into()),
        "tokenizer" => Some("paths.tokenizer".into()),
        _ => None,
    }
}

pub(super) fn rows(
    inputs: &[(PathBuf, String)],
    active: usize,
    added: Option<&str>,
) -> (Vec<Row>, Option<String>) {
    let merged = Config::merged_layers(inputs).ok();
    let result = Config::validate_layers(inputs);
    let mut groups = inputs
        .iter()
        .map(|(_, text)| toml::from_str::<Table>(text).unwrap_or_default())
        .collect::<Vec<_>>();
    // Include built-ins and any newly named, unsaved section for navigation
    // only. Virtual sections must never become part of the actual draft.
    if let Some(path) = added {
        groups.push(toml::from_str(&format!("[{path}]")).unwrap_or_default());
    }
    let tables = &groups[..inputs.len()];
    let mut providers = names(&groups, "providers");
    providers.extend(["openai".to_owned(), "claude".to_owned()]);
    let plugins = names(&groups, "plugins");
    let mut rows = vec![];
    for field in settings::fields() {
        let mut push = |path: String| {
            let group = match path.split_once('.') {
                None => "General".to_owned(),
                Some((prefix @ ("providers" | "plugins"), suffix)) => {
                    format!("{prefix}.{}", suffix.split('.').next().unwrap_or_default())
                }
                Some((prefix, _)) => prefix.to_owned(),
            };
            let local = get(&tables[active], &path).map(Value::to_string);
            let default = field.default.clone();
            let mut effective = default.clone();
            let mut origin = "Default".to_owned();
            if let Some(merged) = &merged {
                let fallback = result
                    .as_ref()
                    .ok()
                    .and_then(|cfg| inherited(&path, merged, cfg));
                let source = if get(merged, &path).is_some() {
                    &path
                } else {
                    fallback.as_ref().unwrap_or(&path)
                };
                if let Some(value) = get(merged, source) {
                    effective = value.to_string();
                    origin = tables
                        .iter()
                        .rposition(|table| get(table, source) == Some(value))
                        .map_or_else(
                            || "Built-in".to_owned(),
                            |i| format!("Layer {} · {}", i + 1, inputs[i].0.display()),
                        );
                } else if source == "context_limit" {
                    effective = Config::default().context_limit.to_string();
                }
                if source != &path {
                    origin = format!("{source} · {origin}");
                }
            } else {
                origin = "Fix configuration to preview".into();
                effective = "?".into();
            }
            rows.push(Row {
                path,
                group,
                help: field.help,
                default,
                local,
                effective,
                origin,
            });
        };
        if field.path.starts_with("providers.<id>.") {
            for id in &providers {
                push(field.path.replace("<id>", id));
            }
        } else if field.path.starts_with("plugins.<name>.") {
            for id in &plugins {
                let path = field.path.replace("<name>", id);
                if path.contains("<slot>") {
                    for slot in names(&groups, &format!("plugins.{id}.credentials")) {
                        push(path.replace("<slot>", &slot));
                    }
                } else {
                    push(path);
                }
            }
        } else {
            push(field.path.to_owned());
        }
    }
    rows.sort_by(|a, b| a.group.cmp(&b.group));
    (rows, result.err().map(|e| format!("{e:#}")))
}
