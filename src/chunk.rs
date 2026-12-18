use anyhow::{Result, anyhow, ensure};
use tokenizers::{EncodeOptions, Tokenizer};

// Bound tokenizer working memory even for very long, minified source files.
const BLOCK_BYTES: usize = 32 * 1024;

// Most pre-tokenizers skip indentation. Recover it when the first token
// starts a line, bounding the lookbehind on very long whitespace runs.
fn with_indent(text: &str, position: usize) -> usize {
    let mut start = position;
    while start > 0 && position - start < 256 {
        match text.as_bytes()[start - 1] {
            b' ' | b'\t' => start -= 1,
            b'\n' => return start,
            _ => return position,
        }
    }
    if start == 0 { 0 } else { position }
}

pub(crate) struct Chunker {
    tokenizer: Option<LocalTokenizer>,
    size: usize,
    overlap: usize,
}

pub struct Chunk {
    pub text: String,
    pub start_line: usize,
    pub end_line: usize,
}

// Invalidate old offset-based windows and suspended runs only for indexes
// that actually split with a local tokenizer.
pub(crate) fn tokenizer_signature(json: &[u8]) -> String {
    format!("measured-v1:{}", blake3::hash(json))
}

pub(crate) struct LocalTokenizer(Tokenizer);

pub(crate) fn load_tokenizer(json: &[u8]) -> Result<LocalTokenizer> {
    tokenizers::from_bytes(json)
        .map(LocalTokenizer)
        .map_err(|e| anyhow!("invalid Hugging Face tokenizer JSON: {e}"))
}

impl LocalTokenizer {
    pub fn count(&self, text: &str, special: bool) -> Result<usize> {
        // Both indexing and budgeting must see the entire, unpadded input.
        let options = EncodeOptions::default()
            .without_padding()
            .without_truncation()
            .with_add_special_tokens(special);
        let mut ids = Vec::with_capacity(text.len() / 4);
        self.0
            .encode_into(text, &options, &mut ids)
            .map_err(|e| anyhow!("tokenization failed: {e}"))?;
        Ok(ids.len())
    }

    // Tokenizers 1.x returns IDs without offsets. Measure original UTF-8
    // slices so normalization never rewrites source text or line numbers.
    // Grow the probe for sparse encodings, then bisect. BPE merges need
    // not be monotone, so only return a span we actually measured.
    fn fitted_bytes(&self, text: &str, limit: usize, suffix: bool) -> Result<usize> {
        if limit == 0 || text.is_empty() {
            return Ok(0);
        }
        let slice = |n: usize| {
            if suffix {
                &text[text.ceil_char_boundary(text.len() - n)..]
            } else {
                &text[..text.floor_char_boundary(n)]
            }
        };
        let (mut low, mut high) = (0, text.len() + 1);
        let mut probe = limit.saturating_mul(4).min(text.len());
        while low + 1 < high {
            if self.count(slice(probe), false)? <= limit {
                low = probe;
            } else {
                high = probe;
            }
            probe = if high > text.len() {
                (low * 2).min(text.len())
            } else {
                low + (high - low) / 2
            };
        }
        Ok(slice(low).len())
    }
}

impl Chunker {
    pub fn new(json: Option<&[u8]>, size: usize, overlap: usize) -> Result<Self> {
        ensure!(size > overlap, "chunk size must be greater than overlap");
        let tokenizer = json.map(load_tokenizer).transpose()?;
        Ok(Self {
            tokenizer,
            size,
            overlap,
        })
    }

    pub fn split(&self, text: &str) -> Result<Vec<Chunk>> {
        let mut chunks = Vec::new();
        let (mut line, mut previous, mut scanned) = (1, 0, 0);
        let mut last_span = None;
        let mut emit = |from: usize, to: usize| -> Result<()> {
            scanned += to - from;
            ensure!(
                scanned <= 128 * 1024 * 1024 && chunks.len() < 100_000,
                "too many overlapping chunks in section; increase chunk size or reduce overlap"
            );
            let raw = text[from..to].trim_start();
            if raw.is_empty() {
                return Ok(());
            }
            let start = with_indent(text, to - raw.len())
                .max(text.ceil_char_boundary(to.saturating_sub(2 * BLOCK_BYTES)));
            let value = text[start..to].trim_end();
            let span = (start, value.len());
            // Adjacent overlapping windows can trim to the same source span.
            if last_span != Some(span) {
                last_span = Some(span);
                line += text[previous..start].matches('\n').count();
                previous = start;
                chunks.push(Chunk {
                    text: value.to_owned(),
                    start_line: line,
                    end_line: line + value.matches('\n').count(),
                });
            }
            Ok(())
        };

        if let Some(tokenizer) = &self.tokenizer {
            let mut from = 0;
            while from < text.len() {
                let end = text.floor_char_boundary(from + 2 * BLOCK_BYTES);
                let block = &text[from..end];
                // A single Unicode scalar can consume multiple byte-level
                // tokens. Always advance by at least one complete scalar.
                let width = tokenizer
                    .fitted_bytes(block, self.size, false)?
                    .max(block.ceil_char_boundary(1));
                let to = from + width;
                emit(from, to)?;
                if to == text.len() {
                    break;
                }
                let overlap = tokenizer.fitted_bytes(&text[from..to], self.overlap, true)?;
                from = if overlap < width { to - overlap } else { to };
            }
            return Ok(chunks);
        }

        let mut starts = Vec::new();
        let mut base = 0;
        while base < text.len() {
            let mut end = text.floor_char_boundary(base + BLOCK_BYTES);
            if end < text.len() {
                // Prefer a natural boundary when encoding the next block.
                let tail = text.ceil_char_boundary(end - BLOCK_BYTES / 4);
                if let Some(i) = text[tail..end].rfind(char::is_whitespace) {
                    end = tail + i;
                }
            }
            starts.extend(text[base..end].char_indices().map(|(i, _)| base + i));
            let mut first = 0;
            while starts.len() - first > self.size {
                emit(starts[first], starts[first + self.size])?;
                first += self.size - self.overlap;
            }
            // Carry the unfinished character window across at most two blocks.
            starts.drain(..first);
            if end == text.len() || starts[0] < base {
                emit(starts[0], end)?;
                starts.clear();
            }
            base = end;
        }
        Ok(chunks)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WORDS: &[u8] = br#"{
        "version": "1.0",
        "truncation": {"direction":"Right","max_length":1,"strategy":"LongestFirst","stride":0},
        "padding": {"strategy":{"Fixed":10},"direction":"Right","pad_to_multiple_of":null,
                    "pad_id":0,"pad_type_id":0,"pad_token":"[PAD]"},
        "normalizer": {"type":"Lowercase"},
        "pre_tokenizer": {"type":"WhitespaceSplit"},
        "model": {"type":"WordLevel","unk_token":"[UNK]","vocab":{"[UNK]":0}}
    }"#;

    #[test]
    fn token_counts_ignore_padding_and_truncation_and_respect_specials() -> Result<()> {
        let mut config: serde_json::Value = serde_json::from_slice(WORDS)?;
        config["model"]["vocab"] = serde_json::json!({"[UNK]":0, "[CLS]":1, "[SEP]":2});
        config["post_processor"] = serde_json::json!({
            "type":"BertProcessing", "cls":["[CLS]",1], "sep":["[SEP]",2]
        });
        let tokenizer = load_tokenizer(&serde_json::to_vec(&config)?)?;
        assert_eq!(tokenizer.count("one two three", false)?, 3);
        assert_eq!(tokenizer.count("one two three", true)?, 5);
        Ok(())
    }

    #[test]
    fn json_windows_keep_original_spelling_lines_and_tail() -> Result<()> {
        let chunks = Chunker::new(Some(WORDS), 2, 1)?.split("\nCafé\n東京  Alpha\nBETA ")?;
        let spans: Vec<_> = chunks
            .iter()
            .map(|c| (c.text.as_str(), c.start_line, c.end_line))
            .collect();
        assert_eq!(
            spans,
            [
                ("Café\n東京", 2, 3),
                ("東京  Alpha", 3, 3),
                ("Alpha\nBETA", 3, 4)
            ]
        );
        Ok(())
    }

    #[test]
    fn token_windows_retain_indentation_and_omit_blank_lines() -> Result<()> {
        let chunks = Chunker::new(Some(WORDS), 2, 0)?.split("if ok:\n\n    return True")?;
        assert_eq!(chunks[1].text, "    return True");
        assert_eq!(chunks[1].start_line, 3);
        Ok(())
    }

    #[test]
    fn multiple_tokens_can_share_a_unicode_scalar() -> Result<()> {
        let json = br#"{
            "pre_tokenizer":{"type":"ByteLevel","add_prefix_space":false,"trim_offsets":false,"use_regex":true},
            "model":{"type":"BPE","vocab":{"[UNK]":0},"merges":[],"unk_token":"[UNK]"}
        }"#;
        let chunks = Chunker::new(Some(json), 1, 0)?.split("🦀栞a")?;
        let values: Vec<_> = chunks.iter().map(|c| c.text.as_str()).collect();
        assert_eq!(values, ["🦀", "栞", "a"]);
        Ok(())
    }

    #[test]
    fn character_fallback_counts_unicode_scalars() -> Result<()> {
        let splitter = Chunker::new(None, 3, 1)?;
        let chunks = splitter.split("a🦀cβd")?;
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0].text, "a🦀c");
        assert_eq!(chunks[1].text, "cβd");
        assert!(splitter.split(" \n\t ")?.is_empty());
        assert!(splitter.split("")?.is_empty());
        Ok(())
    }

    #[test]
    fn overlap_survives_block_boundaries() -> Result<()> {
        let text = "ø".repeat(BLOCK_BYTES + 5);
        let chunks = Chunker::new(None, 512, 32)?.split(&text)?;
        let n = chunks.iter().map(|c| c.text.chars().count()).sum::<usize>();
        assert_eq!(n - 32 * (chunks.len() - 1), text.chars().count());
        Ok(())
    }

    #[test]
    fn sparse_tokens_still_yield_bounded_chunks() -> Result<()> {
        let text = "x".repeat(4 * BLOCK_BYTES + 1);
        let chunks = Chunker::new(Some(WORDS), 512, 0)?.split(&text)?;
        assert!(chunks.iter().all(|c| c.text.len() <= 2 * BLOCK_BYTES));
        assert_eq!(
            chunks.iter().map(|c| c.text.len()).sum::<usize>(),
            text.len()
        );
        Ok(())
    }

    #[test]
    fn invalid_config_is_rejected() {
        assert!(Chunker::new(None, 0, 0).is_err());
        assert!(Chunker::new(None, 4, 4).is_err());
        assert!(Chunker::new(Some(b"{}"), 4, 1).is_err());
    }
}
