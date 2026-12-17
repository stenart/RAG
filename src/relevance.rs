//! Retrieval controls applied at query time. Neither setting changes the index.
use std::{
    collections::{BTreeSet, HashSet},
    hash::{DefaultHasher, Hash, Hasher},
};

use anyhow::{Result, ensure};
use serde::Deserialize;

/// Automatic context only. Explicit searches and questions always run.
#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Adaptive {
    pub enabled: bool,
    pub skip_greetings: bool,
    pub min_cosine: f64,
    pub min_relative_score: f64,
}

impl Default for Adaptive {
    fn default() -> Self {
        Self {
            enabled: true,
            skip_greetings: true,
            min_cosine: 0.15,
            min_relative_score: 0.25,
        }
    }
}

impl Adaptive {
    pub(crate) fn validate(&self) -> Result<()> {
        ensure!(
            (-1.0..=1.0).contains(&self.min_cosine),
            "adaptive.min_cosine must be between -1 and 1"
        );
        ensure!(
            (0.0..=1.0).contains(&self.min_relative_score),
            "adaptive.min_relative_score must be between 0 and 1"
        );
        Ok(())
    }

    pub(crate) fn skip(&self, question: &str) -> bool {
        if !self.enabled || !self.skip_greetings {
            return false;
        }
        let trimmed = question.trim();
        if !trimmed.chars().any(char::is_alphanumeric) {
            return true;
        }
        // Whole utterances only. Never reject a query for being short, or
        // discard a real question that happens to begin with "hello".
        if trimmed.len() > 96 {
            return false;
        }
        let phrase = trimmed
            .trim_matches(['!', '.', '?', ','])
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_ascii_lowercase();
        matches!(
            phrase.as_str(),
            "hi" | "hi there"
                | "hello"
                | "hello there"
                | "hey"
                | "good morning"
                | "good afternoon"
                | "good evening"
                | "thanks"
                | "thanks a lot"
                | "thank you"
                | "thank you very much"
                | "ok"
                | "okay"
                | "ok thanks"
                | "okay thanks"
                | "got it"
                | "yes"
                | "no"
                | "bye"
                | "goodbye"
        )
    }

    pub(crate) fn cutoff(&self, best: f64) -> Option<f64> {
        // A ratio is meaningless on an all-negative native reranker scale.
        // Leave those decisions to the provider-specific absolute cutoff.
        (self.enabled && self.min_relative_score > 0.0 && best > 0.0)
            .then_some(best * self.min_relative_score)
    }
}

/// Preserve the highest ranked citation for each distinct passage.
#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Deduplication {
    pub enabled: bool,
    pub similarity: f64,
    pub overfetch: usize,
}

impl Default for Deduplication {
    fn default() -> Self {
        Self {
            enabled: true,
            similarity: 0.85,
            overfetch: 4,
        }
    }
}

impl Deduplication {
    pub(crate) fn validate(&self) -> Result<()> {
        ensure!(
            self.similarity > 0.0 && self.similarity <= 1.0,
            "deduplication.similarity must be greater than 0 and at most 1"
        );
        ensure!(
            (1..=16).contains(&self.overfetch),
            "deduplication.overfetch must be 1..=16"
        );
        Ok(())
    }

    pub(crate) fn pool(&self, target: usize) -> usize {
        if self.enabled {
            (target * self.overfetch).min(800)
        } else {
            target
        }
    }

    /// Keep code case and punctuation. Whitespace, including CRLF, is collapsed
    /// without allocating another copy of a potentially large passage.
    pub(crate) fn distinct(&self) -> impl FnMut(&str) -> bool {
        let mut seen = HashSet::new();
        move |text| {
            if !self.enabled {
                return true;
            }
            let mut hash = blake3::Hasher::new();
            for word in text.split_whitespace() {
                hash.update(word.as_bytes()).update(b" ");
            }
            seen.insert(hash.finalize())
        }
    }

    pub(crate) fn diverse(&self) -> impl FnMut(&str) -> bool {
        let mut kept = Vec::new();
        move |text| {
            if !self.enabled || self.similarity == 1.0 {
                return true;
            }
            let grams = trigrams(text);
            // Short or highly repetitive snippets lack enough distinct evidence.
            if grams.len() < 8 {
                return true;
            }
            if kept
                .iter()
                .any(|other| similar(&grams, other, self.similarity))
            {
                return false;
            }
            kept.push(grams);
            true
        }
    }
}

// Use the smallest hashes as a deterministic sample. The first SAMPLE members
// of the *union* of two samples are exactly the smallest in the full union.
const SAMPLE: usize = 512;

fn trigrams(text: &str) -> BTreeSet<u64> {
    let mut grams = BTreeSet::new();
    let mut words = text.split_whitespace();
    let (Some(mut first), Some(mut second)) = (words.next(), words.next()) else {
        return grams;
    };
    for third in words {
        let mut hash = DefaultHasher::new();
        (first, second, third).hash(&mut hash);
        let value = hash.finish();
        if grams.len() < SAMPLE || grams.last().is_some_and(|&last| value < last) {
            grams.insert(value);
            if grams.len() > SAMPLE {
                grams.pop_last();
            }
        }
        (first, second) = (second, third);
    }
    grams
}

fn similar(a: &BTreeSet<u64>, b: &BTreeSet<u64>, threshold: f64) -> bool {
    let mut shared = 0;
    let mut total = 0;
    for gram in a.union(b).take(SAMPLE) {
        shared += usize::from(a.contains(gram) && b.contains(gram));
        total += 1;
    }
    shared as f64 >= threshold * total as f64
}
