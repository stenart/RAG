//! CLI diagnostics go to stderr only. The Rust library installs no subscriber.
use std::{
    io::{self, Write},
    time::{Duration, Instant},
};

use clap::ValueEnum;
use rust_rag::{IndexProgress, IndexStage};
use serde::Serialize;
use tracing_subscriber::{filter::Targets, fmt, prelude::*};

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ProgressMode {
    /// Human-readable updates unless --json is set.
    Auto,
    /// Human-readable updates even with --json.
    Always,
    /// Suppress progress. Errors are still reported.
    Never,
    /// Stream one JSON object per line on stderr.
    Json,
}

pub fn enable_trace(json: bool) -> anyhow::Result<()> {
    // Whitelist our own instrumentation. In particular, never enable HTTP
    // dependency logs, which may contain URLs, headers or other user data.
    let subscriber = tracing_subscriber::registry()
        .with(Targets::new().with_target("rust_rag", tracing::Level::TRACE));
    let layer = fmt::layer()
        .with_writer(io::stderr)
        .with_timer(fmt::time::uptime());
    if json {
        subscriber.with(layer.json()).try_init()?;
    } else {
        subscriber.with(layer).try_init()?;
    }
    Ok(())
}

#[derive(Serialize)]
struct Record<'a> {
    event: &'static str,
    #[serde(flatten)]
    progress: IndexProgress<'a>,
}

fn duration(seconds: u64) -> String {
    if seconds >= 3600 {
        format!(
            "{}h {:02}m {:02}s",
            seconds / 3600,
            seconds / 60 % 60,
            seconds % 60
        )
    } else if seconds >= 60 {
        format!("{}m {:02}s", seconds / 60, seconds % 60)
    } else {
        format!("{seconds}s")
    }
}

fn human(p: IndexProgress<'_>) -> String {
    let elapsed = duration(p.elapsed_seconds);
    match p.stage {
        IndexStage::Scanning => {
            return format!("Scanning · {} eligible files so far · {elapsed}", p.total);
        }
        IndexStage::Preparing => {
            return format!(
                "Preparing index · {} eligible files · {} oversized",
                p.total, p.oversized
            );
        }
        IndexStage::Committing => {
            return format!(
                "Committing index · {}/{} files processed · {elapsed}",
                p.completed, p.total
            );
        }
        _ => {}
    }
    let stage = match p.stage {
        IndexStage::Done => "Index committed",
        IndexStage::Failed => "Index failed",
        IndexStage::Embedding => "Embedding",
        IndexStage::Writing => "Writing",
        _ => "Indexing",
    };
    let files = if p.total == 1 { "file" } else { "files" };
    let chunks = if p.chunks == 1 { "chunk" } else { "chunks" };
    let errors = if p.errors == 1 { "error" } else { "errors" };
    let mut line = format!(
        "{stage} · {}% · {}/{} {files} · {} {chunks} written · {} {errors} · elapsed {elapsed}",
        p.percent, p.completed, p.total, p.chunks, p.errors
    );
    if p.recovered > 0 || p.recovered_vectors > 0 {
        line.push_str(&format!(
            " · recovered {} documents, {} embeddings",
            p.recovered, p.recovered_vectors
        ));
    }
    if !matches!(p.stage, IndexStage::Done | IndexStage::Failed) {
        line.push_str(" · ETA ");
        line.push_str(
            &p.eta_seconds
                .map(duration)
                .unwrap_or_else(|| "estimating".into()),
        );
        if let Some(name) = p.path.and_then(|path| path.file_name()) {
            line.push_str(" · ");
            line.push_str(&name.to_string_lossy().replace(char::is_control, "?"));
        }
    }
    line
}

pub fn reporter(mode: ProgressMode, json: bool) -> impl FnMut(IndexProgress<'_>) {
    let enabled = mode == ProgressMode::Always || (mode == ProgressMode::Auto && !json);
    let mut last = None;
    let mut has_eta = false;
    let mut has_file = false;
    let mut displayed = None;
    let mut errors = 0;
    move |p: IndexProgress<'_>| {
        // Surface skipped documents immediately, even when progress is off.
        // --json already includes paths and reasons in the final report.
        if let (Some(path), Some(warning)) = (p.path, p.warning) {
            if mode != ProgressMode::Json && (enabled || !json) {
                let name = path.to_string_lossy().replace(char::is_control, "?");
                let reason = warning.replace(char::is_control, " ");
                let _ = writeln!(io::stderr(), "Skipped {name}: {reason}");
            }
            if p.stage == IndexStage::Preparing {
                return;
            }
        }
        if !enabled && mode != ProgressMode::Json {
            return;
        }
        // Keep fast local indexing from producing one line per file. Always
        // report phase boundaries, the first useful estimate and failures.
        let first_file = p.path.is_some() && !has_file;
        // A write can be followed immediately by another slow model call.
        // Show that transition even if we just printed the previous batch.
        let embedding =
            p.stage == IndexStage::Embedding && displayed != Some(IndexStage::Embedding);
        let first_eta = p.eta_seconds.is_some() && !has_eta;
        let important = matches!(
            p.stage,
            IndexStage::Preparing | IndexStage::Committing | IndexStage::Done | IndexStage::Failed
        );
        let now = Instant::now();
        if !important
            && !first_file
            && !embedding
            && !first_eta
            && p.errors == errors
            && last.is_some_and(|then| now.duration_since(then) < Duration::from_secs(1))
        {
            return;
        }
        last = Some(now);
        has_file |= first_file;
        displayed = Some(p.stage);
        has_eta |= first_eta;
        errors = p.errors;
        if mode == ProgressMode::Json {
            let record = Record {
                event: "index_progress",
                progress: p,
            };
            if let Ok(line) = serde_json::to_string(&record) {
                let _ = writeln!(io::stderr(), "{line}");
            }
        } else {
            let _ = writeln!(io::stderr(), "{}", human(p));
        }
    }
}
