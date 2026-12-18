//! Select one contiguous slice so the model and local citation see the same evidence.
use std::{cmp::Reverse, collections::HashMap, ops::Range};

use anyhow::Result;

fn words(text: &str) -> impl Iterator<Item = (Range<usize>, String)> + '_ {
    let mut offset = 0;
    text.split_inclusive(|c: char| !c.is_alphanumeric() && c != '_')
        .filter_map(move |part| {
            let start = offset;
            offset += part.len();
            let word = part.trim_end_matches(|c: char| !c.is_alphanumeric() && c != '_');
            (1..=128).contains(&word.len()).then(|| {
                (
                    start..start + word.len(),
                    word.trim_matches('_').to_lowercase(),
                )
            })
        })
}

// Prefer clusters of distinct terms. Anchor on the rarest term in the cluster
// so a shrinking window still retains a distinguishing name or identifier.
fn anchor(text: &str, question: &str) -> Option<Range<usize>> {
    let mut terms: HashMap<_, _> = crate::search::answer_words(question)
        .into_iter()
        .map(|term| (term, (0usize, 0..0)))
        .collect();
    let mut matches = Vec::new();
    for (span, term) in words(text) {
        if let Some((count, _)) = terms.get_mut(&term) {
            *count += 1;
            matches.push((span, term));
        }
    }
    let mut best = None;
    for (span, term) in matches {
        terms.get_mut(&term)?.1 = span.clone();
        let cluster = terms
            .values()
            .filter(|(_, last)| !last.is_empty() && span.start - last.start <= 160);
        let count = cluster.clone().count();
        let first = cluster.clone().map(|(_, last)| last.start).min()?;
        let (frequency, key) = cluster.min_by_key(|(freq, last)| (*freq, last.start))?;
        let score = (count, Reverse(*frequency), Reverse(span.start - first));
        if best.as_ref().is_none_or(|(previous, _)| score > *previous) {
            best = Some((score, key.clone()));
        }
    }
    best.map(|(_, key)| key)
}

pub(crate) fn line_offsets(text: &str, range: &Range<usize>) -> (usize, usize) {
    let start = text[..range.start].matches('\n').count();
    (start, start + text[range.clone()].matches('\n').count())
}

pub(crate) fn fitting_excerpt(
    text: &str,
    question: &str,
    mut fits: impl FnMut(&str, usize, usize) -> Result<bool>,
) -> Result<Option<Range<usize>>> {
    let key = anchor(text, question).unwrap_or(0..0);
    if key.start == 0 {
        let prefix = crate::budget::fitting_prefix(text, |s| fits(s, 0, s.matches('\n').count()))?;
        return Ok(prefix.filter(|s| s.len() >= key.end).map(|s| 0..s.len()));
    }

    // Grow around the match, allowing more room for the explanation that
    // follows it. At either edge, give the remaining space to the other side.
    let (mut low, mut high) = (key.len(), text.len());
    let mut best = None;
    while low < high {
        let len = low + (high - low) / 2;
        let left = key
            .start
            .saturating_sub((len - key.len()) / 3)
            .min(text.len() - len);
        let mut start = text.ceil_char_boundary(left);
        let mut end = text.floor_char_boundary(left + len);
        // Prefer whole words at the edges without dropping the matched term.
        if start > 0
            && !text[..start].ends_with(char::is_whitespace)
            && let Some(n) = text[start..key.start].find(char::is_whitespace)
        {
            start += n;
        }
        if end < text.len()
            && !text[end..].starts_with(char::is_whitespace)
            && let Some(n) = text[key.end..end].rfind(char::is_whitespace)
        {
            end = key.end + n;
        }
        let start = end - text[start..end].trim_start().len();
        let excerpt = text[start..end].trim_end();
        let range = start..start + excerpt.len();
        let (first, last) = line_offsets(text, &range);
        if fits(excerpt, first, last)? {
            best = Some(range);
            low = len + 1;
        } else {
            high = len;
        }
    }
    Ok(best)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn focuses_on_late_distinctive_terms_and_reports_original_lines() -> Result<()> {
        let text = format!(
            "Retry settings.\n{}\nRetry timeout_ms = 42\n{}",
            "other\n".repeat(200),
            "after ".repeat(100)
        );
        let selected =
            fitting_excerpt(&text, "What is the retry timeout_ms?", |s, first, last| {
                let start = text.find(s).unwrap();
                assert_eq!(first, text[..start].matches('\n').count());
                assert_eq!(last, first + s.matches('\n').count());
                Ok(s.len() <= 38)
            })?
            .unwrap();
        assert!(text[selected].contains("Retry timeout_ms = 42"));
        Ok(())
    }

    #[test]
    fn utf8_anchor_is_never_split_or_lost() -> Result<()> {
        let text = format!("{} 工程表 🗓️ {}", "α".repeat(6000), "β".repeat(6000));
        let mut calls = 0;
        let selected = fitting_excerpt(&text, "Which 工程表?", |s, _, _| {
            calls += 1;
            assert!(s.contains("工程表"));
            Ok(s.len() <= 34)
        })?
        .unwrap();
        assert!(text[selected].contains("工程表 🗓️"));
        assert!(calls <= 20);
        assert!(fitting_excerpt(&text, "工程表", |s, _, _| Ok(s.len() < 9))?.is_none());
        Ok(())
    }

    #[test]
    fn preserves_prefix_when_useful_or_without_literal_evidence() -> Result<()> {
        for question in ["Which guide?", "an unrelated question"] {
            let text = "guide\nmore details";
            let range = fitting_excerpt(text, question, |s, _, _| Ok(s.len() <= 10))?.unwrap();
            assert_eq!(&text[range], "guide\nmore");
        }
        Ok(())
    }
}
