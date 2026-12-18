//! Synchronous indexing observations. No document text, paths or error details
//! are serialized into progress records. A CLI may display borrowed details locally.
use std::{
    path::Path,
    time::{Duration, Instant},
};

use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum IndexStage {
    Scanning,
    Preparing,
    Indexing,
    Embedding,
    Writing,
    Committing,
    Done,
    Failed,
}

/// The live counts describe the current attempt. Only `Done` confirms a commit.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct IndexProgress<'a> {
    pub stage: IndexStage,
    pub recovered: usize,
    pub recovered_vectors: usize,
    /// Eligible files processed, including unchanged and skipped documents.
    pub completed: usize,
    /// During discovery this is the number of eligible files found so far.
    pub total: usize,
    /// Approximate file progress, including the current batch. Only a
    /// successful commit reaches 100 percent.
    pub percent: u8,
    /// Chunks written during this attempt, excluding reused rows.
    pub chunks: usize,
    /// Extraction errors skipped so far, plus any fatal failure.
    pub errors: usize,
    /// Files over the size limit are separate from the eligible file count.
    pub oversized: usize,
    pub elapsed_seconds: u64,
    /// Approximate remaining processing time. None until work can be measured.
    pub eta_seconds: Option<u64>,
    /// Current source, for local display only.
    #[serde(skip)]
    pub path: Option<&'a Path>,
    /// Nonfatal file warning. Fatal errors are returned to the caller.
    #[serde(skip)]
    pub warning: Option<&'a str>,
}

// Ignore setup time when measuring throughput. For a long file, each section
// contributes an equal fraction of a file and each batch advances its section.
fn estimate(elapsed: Duration, completed: usize, total: usize, fraction: f64) -> Option<u64> {
    let processed = completed as f64 + fraction;
    if processed <= 0.0 || processed >= total as f64 || elapsed.is_zero() {
        return None;
    }
    let remaining = elapsed.as_secs_f64() * (total as f64 - processed) / processed;
    Some(remaining.ceil() as u64)
}

pub(crate) struct Progress<'a> {
    notify: &'a mut dyn FnMut(IndexProgress<'_>),
    started: Instant,
    work_started: Instant,
    pub total: usize,
    pub recovered: usize,
    pub recovered_vectors: usize,
    pub completed: usize,
    pub chunks: usize,
    pub errors: usize,
    pub oversized: usize,
    pub fraction: f64,
    pub stage: IndexStage,
}

impl<'a> Progress<'a> {
    pub fn new(notify: &'a mut dyn FnMut(IndexProgress<'_>)) -> Self {
        let started = Instant::now();
        Self {
            notify,
            started,
            work_started: started,
            total: 0,
            recovered: 0,
            recovered_vectors: 0,
            completed: 0,
            chunks: 0,
            errors: 0,
            oversized: 0,
            fraction: 0.0,
            stage: IndexStage::Preparing,
        }
    }

    pub fn start_files(&mut self) {
        self.work_started = Instant::now();
        self.update(IndexStage::Indexing, None, None);
    }

    pub fn finish_file(&mut self, path: &Path, warning: Option<&str>) {
        self.completed += 1;
        self.fraction = 0.0;
        self.errors += usize::from(warning.is_some());
        self.update(IndexStage::Indexing, Some(path), warning);
    }

    pub fn update(&mut self, stage: IndexStage, path: Option<&Path>, warning: Option<&str>) {
        self.stage = stage;
        let eta_seconds = match stage {
            IndexStage::Done => Some(0),
            IndexStage::Indexing | IndexStage::Embedding | IndexStage::Writing => estimate(
                self.work_started.elapsed(),
                self.completed,
                self.total,
                self.fraction,
            ),
            _ => None,
        };
        let percent = if stage == IndexStage::Done {
            100
        } else if self.total > 0 {
            let ratio = (self.completed as f64 + self.fraction) / self.total as f64;
            ((ratio * 100.0) as u8).min(99)
        } else {
            0
        };
        (self.notify)(IndexProgress {
            stage,
            recovered: self.recovered,
            recovered_vectors: self.recovered_vectors,
            percent,
            completed: self.completed,
            total: self.total,
            chunks: self.chunks,
            errors: self.errors,
            oversized: self.oversized,
            elapsed_seconds: self.started.elapsed().as_secs(),
            eta_seconds,
            path,
            warning,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn estimate_uses_completed_files_and_partial_batches() {
        let elapsed = Duration::from_secs(10);
        assert_eq!(estimate(elapsed, 0, 0, 0.0), None);
        assert_eq!(estimate(elapsed, 0, 8, 0.0), None);
        assert_eq!(estimate(elapsed, 2, 8, 0.0), Some(30));
        assert_eq!(estimate(elapsed, 0, 1, 0.25), Some(30));
        assert_eq!(estimate(elapsed, 2, 5, 0.5), Some(10));
        assert_eq!(estimate(Duration::from_millis(6), 1, 2, 0.0), Some(1));
        assert_eq!(estimate(elapsed, 8, 8, 0.0), None);
    }
}
