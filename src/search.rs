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
#[derive(Clone, Debug, Serialize)]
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
    match_terms(db, &expression, limit)
}

fn match_terms(db: &Connection, expression: &str, limit: usize) -> Result<Ranked> {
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

// Keep quoted filenames with spaces intact. Quoting also permits literal
// lookups for language keywords that are ordinary words in English.
fn question_parts(query: &str) -> impl Iterator<Item = (bool, &str)> {
    query
        .split(['"', '`'])
        .enumerate()
        .map(|(i, part)| (i % 2 == 1, part))
}

// The embedding API and the reranker always receive the original question.
// Keep identifiers intact and preserve abbreviations that overlap stop words.
pub(crate) fn answer_words(query: &str) -> Vec<String> {
    // Reuse the built-in defaults independently of injection-only overrides.
    let stop = crate::config::DEFAULT_STOP_WORDS.split_whitespace();
    let filler = "about am been being its some they those us were";
    let stop: BTreeSet<_> = stop.chain(filler.split_whitespace()).collect();
    let verbs = "describe explain find give mean means show tell";
    let mut words = BTreeSet::new();
    let mut secondary = BTreeSet::new();
    let terms = question_parts(query).flat_map(|(literal, part)| {
        part.split(|c: char| !c.is_alphanumeric() && c != '_')
            .map(move |word| (literal, word))
    });
    for (literal, token) in terms {
        if words.len() == 64 {
            break;
        }
        let token = token.trim_matches('_');
        if token.is_empty() {
            continue;
        }
        let word = token.to_lowercase();
        if literal || (token.len() > 1 && token.chars().all(char::is_uppercase)) {
            words.insert(word);
        } else if verbs.split_whitespace().any(|v| v == word) {
            secondary.insert(word);
        } else if !stop.contains(word.as_str()) {
            words.insert(word);
        }
    }
    // A word like "mean" is itself a valid subject when used alone.
    if words.is_empty() {
        words = secondary;
    }
    words.into_iter().collect()
}

// The index stores paths separately from FTS content. Only inspect the files
// table for explicit filenames. Never add path metadata to the scoring text.
fn named_files(db: &Connection, query: &str, limit: usize) -> Result<BTreeSet<i64>> {
    let names: BTreeSet<_> = question_parts(query)
        .flat_map(|(literal, part)| part.split(move |c: char| !literal && c.is_whitespace()))
        .map(|s| {
            s.trim_matches(|c: char| !c.is_alphanumeric() && !matches!(c, '_' | '.'))
                .trim_end_matches('.')
        })
        .filter(|s| {
            s.rsplit_once('.').is_some_and(|(stem, ext)| {
                !stem.is_empty()
                    && ext.starts_with(char::is_alphabetic)
                    && ext.chars().all(char::is_alphanumeric)
            })
        })
        .map(|s| s.replace('\\', "/").trim_start_matches("./").to_lowercase())
        .take(8)
        .collect();
    let mut files = BTreeSet::new();
    if names.is_empty() {
        return Ok(files);
    }
    let mut stmt = db.prepare("SELECT id, path FROM files ORDER BY path")?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let path = row.get_ref(1)?.as_str()?.replace('\\', "/").to_lowercase();
        if names.iter().any(|name| {
            path.strip_suffix(name)
                .is_some_and(|p| p.is_empty() || p.ends_with('/'))
        }) {
            files.insert(row.get(0)?);
            if files.len() == limit {
                break;
            }
        }
    }
    Ok(files)
}

fn answer_keywords(db: &Connection, query: &str, limit: usize, min_ratio: f64) -> Result<Ranked> {
    // Quoted underscore-separated terms form adjacent phrases under unicode61.
    let words: Vec<_> = answer_words(query)
        .into_iter()
        .map(|s| format!("\"{s}\""))
        .collect();
    let mut scores = HashMap::new();
    if !words.is_empty() {
        // Keep BM25 ordering within each tier. Complete coverage of the
        // informative terms beats repeating just one term many times.
        // FTS5 gives very common terms a tiny positive IDF. A shared word
        // alone can otherwise bring an unrelated document into the answer.
        // Compare raw scores before boosting complete and named-file matches.
        let matches = match_terms(db, &words.join(" OR "), limit)?;
        let minimum = matches.first().map_or(0.0, |(_, best)| best * min_ratio);
        for (id, score) in matches {
            if words.len() == 1 || score >= minimum {
                scores.insert(id, score / (1.0 + score));
            }
        }
        if words.len() > 1 {
            for (id, score) in match_terms(db, &words.join(" AND "), limit)? {
                scores.insert(id, 1.0 + score / (1.0 + score));
            }
        }
    }
    let files = named_files(db, query, limit)?;
    if !files.is_empty() {
        let mut missing = files.clone();
        let mut owner = db.prepare("SELECT file_id FROM chunks WHERE id = ?1")?;
        for (id, score) in &mut scores {
            let file = owner.query_row([id], |r| r.get::<_, i64>(0))?;
            if files.contains(&file) {
                *score += 2.0;
                missing.remove(&file);
            }
        }
        // A filename need not appear in its own content. Use just the first
        // chunk of each named file when none of its passages matched.
        let mut first =
            db.prepare("SELECT id FROM chunks WHERE file_id = ?1 ORDER BY id LIMIT 1")?;
        for file in missing {
            if let Some(row) = first.query([file])?.next()? {
                scores.insert(row.get(0)?, 2.0);
            }
        }
    }
    Ok(rank(scores.into_iter().collect(), limit))
}

enum Purpose<'a> {
    Search,
    Automatic(&'a [String]),
    Answer,
}

pub(crate) fn for_answer(cfg: &Config, query: &str, k: Option<usize>) -> Result<Vec<Hit>> {
    lookup(
        cfg,
        query,
        k,
        cfg.tokenizer_bytes()?.as_deref(),
        Purpose::Answer,
    )
}

pub(crate) fn retrieve(
    cfg: &Config,
    query: &str,
    k: Option<usize>,
    tokenizer: Option<&[u8]>,
    automatic_stop_words: Option<&[String]>,
) -> Result<Vec<Hit>> {
    let purpose = automatic_stop_words.map_or(Purpose::Search, Purpose::Automatic);
    lookup(cfg, query, k, tokenizer, purpose)
}

fn lookup(
    cfg: &Config,
    query: &str,
    k: Option<usize>,
    tokenizer: Option<&[u8]>,
    purpose: Purpose<'_>,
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
    if !crate::portable::compatible(cfg, &meta, tokenizer)? {
        if meta.snapshot {
            anyhow::bail!(
                "snapshot embedding model mismatch. Use lexical retrieval or the original embedding endpoint and model"
            );
        }
        anyhow::bail!("index settings have changed. Run rust-rag index");
    }
    let mode = cfg.retrieval.mode;
    let pool = if mode == Mode::Hybrid {
        (target * 4).max(60).max(limit)
    } else {
        limit
    };
    let lexical = if mode != Mode::Vector {
        match purpose {
            Purpose::Search => keywords(&tx, query, pool, &[])?,
            Purpose::Automatic(stop) => keywords(&tx, query, pool, stop)?,
            Purpose::Answer => {
                // A configured reranker gets the whole candidate pool.
                let ratio = if cfg.reranker.enabled {
                    0.0
                } else {
                    cfg.ask.min_lexical_ratio
                };
                answer_keywords(&tx, query, pool, ratio)?
            }
        }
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
    if matches!(purpose, Purpose::Automatic(_))
        && cfg.adaptive.enabled
        && cfg.adaptive.min_cosine > -1.0
    {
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
        let mut hit = stmt.query_row([id], |r| {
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
        hit.path = crate::portable::expand(cfg, hit.path, meta.snapshot)?;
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

#[cfg(test)]
mod tests {
    use super::*;

    fn corpus(files: &[(&str, &[&str])]) -> Result<Connection> {
        let db = Connection::open_in_memory()?;
        db.execute_batch(include_str!("schema.sql"))?;
        for (path, texts) in files {
            db.execute("INSERT INTO files(path, digest) VALUES (?1, '')", [path])?;
            let file = db.last_insert_rowid();
            for text in *texts {
                db.execute(
                    "INSERT INTO chunks(file_id, text, location, start_line, end_line)
                     VALUES (?1, ?2, '', 1, 1)",
                    params![file, text],
                )?;
            }
        }
        Ok(db)
    }

    #[test]
    fn answer_terms_avoid_question_noise_but_keep_identifiers() -> Result<()> {
        assert_eq!(answer_words("What does IT mean?"), ["it"]);
        assert_eq!(answer_words("Explain is_enabled"), ["is_enabled"]);
        assert_eq!(answer_words("What does `as` do?"), ["as"]);
        assert_eq!(answer_words("Déploiement 版本"), ["déploiement", "版本"]);
        let db = corpus(&[
            ("noise.md", &["What is the mean? Is logging enabled?"]),
            ("flags.md", &["is_enabled controls the flag."]),
        ])?;
        assert!(answer_keywords(&db, "What is the quorum?", 5, 0.0)?.is_empty());
        assert_eq!(answer_keywords(&db, "What is is_enabled?", 5, 0.0)?[0].0, 2);
        // The conventional keyword search still accepts the individual words.
        assert!(!keywords(&db, "What is the quorum?", 5, &[])?.is_empty());
        Ok(())
    }

    #[test]
    fn complete_lexical_coverage_beats_repeated_partial_matches() -> Result<()> {
        let db = corpus(&[
            ("noise.md", &["release release release release"]),
            (
                "guide.md",
                &["Before a production release rotate all signing keys."],
            ),
        ])?;
        let hits = answer_keywords(&db, "How do we rotate release keys?", 1, 0.0)?;
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].0, 2);
        Ok(())
    }

    #[test]
    fn incidental_common_words_need_not_connect_unrelated_passages() -> Result<()> {
        let db = corpus(&[
            (
                "access.md",
                &["The visitor badge permits access to the courtyard."],
            ),
            ("keys.md", &["To rotate an access key, restart the agent."]),
            ("hours.md", &["Opening hours are posted at reception."]),
        ])?;
        let question = "Which areas can visitors access with a badge?";
        let ratio = Config::default().ask.min_lexical_ratio;
        let hits = answer_keywords(&db, question, 5, ratio)?;
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].0, 1);
        assert_eq!(answer_keywords(&db, question, 5, 0.0)?.len(), 2);
        assert_eq!(answer_keywords(&db, "access", 5, ratio)?.len(), 2);
        Ok(())
    }

    #[test]
    fn explicit_filenames_match_locally_and_prefer_matching_passages() -> Result<()> {
        let db = corpus(&[
            (
                "/repo/docs/guide.md",
                &["See api/backoff.rs for retry_delay."],
            ),
            ("/repo/old/backoff.rs", &["legacy implementation"]),
            ("/repo/api/backoff.rs", &["license", "fn retry_delay() {}"]),
            ("/repo/Release Guide.md", &["Packaging notes"]),
        ])?;
        assert_eq!(
            answer_keywords(&db, "Where is `api/backoff.rs`?", 1, 0.0)?[0].0,
            3
        );
        assert_eq!(
            answer_keywords(&db, r"Explain API\BACKOFF.RS retry_delay", 5, 0.0)?[0].0,
            4
        );
        assert_eq!(
            answer_keywords(&db, r#"Find "Release Guide.md""#, 1, 0.0)?[0].0,
            5
        );
        assert!(answer_keywords(&db, "is this 1.5?", 5, 0.0)?.is_empty());
        Ok(())
    }
}
