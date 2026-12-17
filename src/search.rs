use std::collections::{BTreeSet, HashMap};

use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, params};
use serde::Serialize;

use crate::{
    config::{Config, Mode},
    model::Remote,
    store,
};

/// Citation IDs are one-based ranks, scoped to this result set.
#[derive(Debug, Serialize)]
pub struct Hit {
    pub id: usize,
    pub path: String,
    pub location: String,
    pub start_line: usize,
    pub end_line: usize,
    pub score: f64,
    pub text: String,
}

type Ranked = Vec<(i64, f64)>;

fn keywords(db: &Connection, query: &str, limit: usize, stop_words: &[String]) -> Result<Ranked> {
    // Treat search text (including programming-language syntax) as data, never
    // an FTS5 expression. Split under_scores as SQLite's unicode61 does.
    // Common question words should not select unrelated files on their own.
    // Manual searches use an empty set. Embeddings always see the full query.
    let stop: BTreeSet<_> = stop_words.iter().map(|s| s.to_lowercase()).collect();
    let words: BTreeSet<_> = query
        .split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty())
        .map(str::to_lowercase)
        .filter(|s| !stop.contains(s))
        .take(64)
        .map(|s| format!("\"{s}\""))
        .collect();
    if words.is_empty() {
        return Ok(vec![]);
    }
    let expression = words.into_iter().collect::<Vec<_>>().join(" OR ");
    let mut stmt = db.prepare(
        "SELECT rowid, -rank FROM terms WHERE terms MATCH ?1 ORDER BY rank, rowid LIMIT ?2",
    )?;
    Ok(stmt
        .query_map(params![expression, limit], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?)
}

fn rank(mut candidates: Ranked, limit: usize) -> Ranked {
    candidates.sort_unstable_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    candidates.truncate(limit);
    candidates
}

fn nearest(db: &Connection, query: &[f32], limit: usize) -> Result<Ranked> {
    let mut stmt = db.prepare("SELECT id, embedding FROM chunks")?;
    let mut rows = stmt.query([])?;
    let mut top = vec![];
    while let Some(row) = rows.next()? {
        let bytes = row.get_ref(1)?.as_blob()?;
        ensure!(
            bytes.len() == query.len() * 4,
            "inconsistent embedding dimensions in index"
        );
        // Both sides are unit vectors. Stream the little-endian floats directly
        // from the SQLite row, retaining only a bounded set of candidates.
        let score = bytes
            .as_chunks::<4>()
            .0
            .iter()
            .zip(query)
            .map(|(b, q)| f64::from(f32::from_le_bytes(*b)) * f64::from(*q))
            .sum::<f64>();
        ensure!(score.is_finite(), "invalid vector in index");
        top.push((row.get(0)?, score));
        if top.len() == limit * 2 {
            top = rank(top, limit);
        }
    }
    Ok(rank(top, limit))
}

fn fuse(a: Ranked, b: Ranked, limit: usize) -> Ranked {
    // Reciprocal rank fusion avoids comparing BM25 magnitudes with cosines.
    let mut scores = HashMap::new();
    for list in [a, b] {
        for (i, (id, _)) in list.into_iter().enumerate() {
            *scores.entry(id).or_default() += 1.0 / (60.0 + (i + 1) as f64);
        }
    }
    rank(scores.into_iter().collect(), limit)
}

pub(crate) fn retrieve(
    cfg: &Config,
    query: &str,
    k: Option<usize>,
    tokenizer: Option<&[u8]>,
    automatic_stop_words: Option<&[String]>,
) -> Result<Vec<Hit>> {
    let final_limit = cfg.top_k(k)?;
    let target = if cfg.reranker.enabled {
        cfg.reranker.candidates
    } else {
        final_limit
    };
    let limit = cfg.deduplication.pool(target);
    ensure!(!query.trim().is_empty(), "query cannot be empty");
    let mut db = store::open(&cfg.paths.database, false)?;
    let tx = db.transaction()?;
    let mut meta = store::metadata(&tx)?.context("no completed index. Run rust-rag index")?;
    let signature = cfg.signature(tokenizer)?;
    ensure!(
        meta.signature == signature,
        "index settings have changed. Run rust-rag index"
    );
    let mode = cfg.retrieval.mode;
    let pool = if mode == Mode::Hybrid {
        (target * 4).max(60).max(limit)
    } else {
        limit
    };
    let lexical = if mode != Mode::Vector {
        keywords(&tx, query, pool, automatic_stop_words.unwrap_or_default())?
    } else {
        vec![]
    };
    let mut semantic = if cfg.vectors() && meta.dimension.is_some() {
        let remote = Remote::new(cfg, &cfg.embeddings, "embeddings")?;
        let vectors = remote.embed(&[query], &mut meta.dimension)?;
        nearest(&tx, &vectors[0], pool)?
    } else {
        vec![]
    };
    // Apply the cosine threshold *before* fusion. A low-confidence vector
    // match can't earn a rank boost, but a lexical match remains eligible.
    if automatic_stop_words.is_some() && cfg.adaptive.enabled && cfg.adaptive.min_cosine > -1.0 {
        semantic.retain(|&(_, score)| score >= cfg.adaptive.min_cosine);
    }
    let candidates = match mode {
        Mode::Hybrid => fuse(lexical, semantic, limit),
        Mode::Lexical => lexical,
        Mode::Vector => semantic,
    };
    let mut stmt = tx.prepare(
        "SELECT f.path, c.location, c.start_line, c.end_line, c.text
         FROM chunks c JOIN files f ON f.id = c.file_id WHERE c.id = ?1",
    )?;
    let mut distinct = cfg.deduplication.distinct();
    let mut diverse = cfg.deduplication.diverse();
    let mut hits = Vec::new();
    for (id, score) in candidates {
        let hit = stmt.query_row([id], |r| {
            Ok(Hit {
                id: hits.len() + 1,
                score,
                path: r.get(0)?,
                location: r.get(1)?,
                start_line: r.get(2)?,
                end_line: r.get(3)?,
                text: r.get(4)?,
            })
        })?;
        // Don't submit copies to the reranker. For similar but nonidentical
        // passages, let the final scorer decide which citation survives.
        if distinct(&hit.text) && (cfg.reranker.enabled || diverse(&hit.text)) {
            hits.push(hit);
            if hits.len() == target {
                break;
            }
        }
    }
    drop(stmt);
    drop(tx);
    if cfg.reranker.enabled && !hits.is_empty() {
        hits = crate::rerank::rerank(cfg, query, hits, target)?;
        let mut selected = Vec::new();
        for mut hit in hits {
            if diverse(&hit.text) {
                hit.id = selected.len() + 1;
                selected.push(hit);
                if selected.len() == final_limit {
                    break;
                }
            }
        }
        hits = selected;
    }
    Ok(hits)
}
