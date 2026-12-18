//! Periodic incremental refreshes. The scheduler has no authority to grant
//! project or plugin access. Its health file contains no paths or document text.
use std::{
    cell::RefCell,
    collections::BTreeMap,
    fmt, fs,
    fs::{File, OpenOptions},
    io::{self, Write},
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::{
    Config, IndexProgress, checkpoint, discovery::Selection, http, index, plugins, portable, store,
    trust,
};

#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    pub local_interval_seconds: u64,
    pub remote_interval_seconds: u64,
    pub max_backoff_seconds: u64,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            local_interval_seconds: 60,
            remote_interval_seconds: 900,
            max_backoff_seconds: 3600,
        }
    }
}

impl Settings {
    pub fn validate(&self) -> Result<()> {
        for (name, value) in [
            ("local_interval_seconds", self.local_interval_seconds),
            ("remote_interval_seconds", self.remote_interval_seconds),
            ("max_backoff_seconds", self.max_backoff_seconds),
        ] {
            ensure!(
                (1..=31_536_000).contains(&value),
                "watch.{name} must be 1..=31536000"
            );
        }
        Ok(())
    }
}

#[derive(Debug)]
pub(crate) struct RetryAfter(pub u64);

impl fmt::Display for RetryAfter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "server requested a retry after {} seconds", self.0)
    }
}

impl std::error::Error for RetryAfter {}

pub(crate) fn retry_after(headers: &reqwest::header::HeaderMap) -> Option<u64> {
    let val = headers
        .get(reqwest::header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim();
    val.parse().ok().or_else(|| {
        let when = httpdate::parse_http_date(val).ok()?;
        let delay = when.duration_since(SystemTime::now()).unwrap_or_default();
        Some(delay.as_secs() + u64::from(delay.subsec_nanos() != 0))
    })
}

// Only the scheduler thread has a pinned revision. Ordinary library calls
// never reload configuration files or perform extra I/O before an HTTP request.
static STOP: AtomicBool = AtomicBool::new(false);
thread_local! {
    static REVISION: RefCell<Option<(Selection, blake3::Hash)>> = const { RefCell::new(None) };
}

fn revision(selection: &Selection) -> Result<blake3::Hash> {
    Ok(trust::read_layers(&selection.path, selection.requires_trust)?.1)
}

pub(crate) fn cancelled() -> bool {
    STOP.load(Ordering::Relaxed)
}

pub(crate) fn check_cancelled() -> Result<()> {
    ensure!(!cancelled(), "watch cancelled");
    REVISION.with_borrow(|pinned| {
        if let Some((selection, expected)) = pinned {
            ensure!(
                revision(selection)? == *expected,
                "watch configuration changed during refresh"
            );
        }
        Ok(())
    })
}

#[cfg(feature = "plugins")]
pub(crate) fn delay(duration: Duration) -> Result<()> {
    let start = Instant::now();
    while start.elapsed() < duration {
        ensure!(!cancelled(), "watch cancelled");
        thread::sleep(
            duration
                .saturating_sub(start.elapsed())
                .min(Duration::from_millis(100)),
        );
    }
    check_cancelled()
}

#[derive(Debug, Serialize, Deserialize, Default)]
pub struct SourceStatus {
    pub last_success: Option<u64>,
    pub next_refresh: u64,
    pub documents: usize,
    pub failures: u32,
    pub error: Option<String>,
}

impl SourceStatus {
    fn success(&mut self, now: u64, interval: u64, documents: usize) {
        *self = Self {
            last_success: Some(now),
            next_refresh: now.saturating_add(interval),
            documents,
            ..Self::default()
        };
    }

    fn failure(&mut self, now: u64, interval: u64, limit: u64, error: &anyhow::Error) {
        self.failures = self.failures.saturating_add(1);
        let backoff = interval.saturating_mul(1 << (self.failures - 1).min(32));
        let http = error.downcast_ref::<http::StatusError>();
        let retry = error
            .downcast_ref::<RetryAfter>()
            .map(|r| r.0)
            .or_else(|| http.and_then(|e| e.retry_after));
        // A configured maximum only caps exponential growth. The configured
        // poll interval and any longer server delay remain lower bounds.
        let delay = backoff.min(limit).max(interval).max(retry.unwrap_or(0));
        self.next_refresh = now.saturating_add(delay);
        self.error = Some(
            if let Some(lock) = error.downcast_ref::<checkpoint::WriterLockError>() {
                lock.to_string()
            } else if let Some(e) = http {
                format!("model request failed (HTTP {})", e.status.as_u16())
            } else if retry.is_some() {
                "server requested a later retry".into()
            } else {
                "refresh failed, check grants and run rust-rag doctor".into()
            },
        );
    }
}

/// Times are UTC Unix seconds. Only the local process state is reported.
#[derive(Debug, Serialize, Deserialize, Default)]
pub struct Status {
    pub running: bool,
    pub paused: bool,
    pub sources: BTreeMap<String, SourceStatus>,
}

impl fmt::Display for Status {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = match (self.running, self.paused) {
            (false, _) => "stopped",
            (_, true) => "paused, check configuration and project trust",
            _ => "running",
        };
        write!(f, "Watch {state}")?;
        for (name, source) in &self.sources {
            let last = source
                .last_success
                .map(|v| v.to_string())
                .unwrap_or_else(|| "never".into());
            write!(
                f,
                "\n  {} · {} documents · last success {last} · next {} (Unix seconds)",
                name.replace(char::is_control, "?"),
                source.documents,
                source.next_refresh
            )?;
            if let Some(error) = &source.error {
                write!(f, " · {}", error.replace(char::is_control, "?"))?;
            }
        }
        Ok(())
    }
}

// State and locks live in the private work directory, outside the
// searchable database and its exported snapshots.
fn read_state(path: &Path) -> Result<Option<Status>> {
    if !path.try_exists()? {
        return Ok(None);
    }
    let metadata = fs::symlink_metadata(path)?;
    ensure!(
        metadata.is_file() && metadata.len() < 8 * 1024 * 1024,
        "invalid watch status file"
    );
    Ok(Some(serde_json::from_slice(&fs::read(path)?)?))
}

fn save(path: &Path, state: &Status) -> Result<()> {
    let mut tmp = tempfile::NamedTempFile::new_in(path.parent().unwrap())?;
    serde_json::to_writer(&mut tmp, state)?;
    tmp.persist(path).context("cannot persist watch status")?;
    Ok(())
}

pub fn status(cfg: &Config) -> Result<Option<Status>> {
    let database = &cfg.paths.database;
    if !database.parent().is_some_and(Path::is_dir) {
        return Ok(None);
    }
    let dir = checkpoint::directory(database)?;
    if !dir.try_exists()? || !dir.symlink_metadata()?.is_dir() {
        return Ok(None);
    }
    let path = dir.join("watch.state");
    let Some(mut state) = read_state(&path)? else {
        return Ok(None);
    };
    // A kill or power loss can leave running=true on disk. A process lock
    // distinguishes that case without trusting a potentially reused PID.
    state.running = match File::open(path.with_extension("lock")) {
        Ok(file) => matches!(file.try_lock_shared(), Err(fs::TryLockError::WouldBlock)),
        Err(_) => false,
    };
    Ok(Some(state))
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn intervals(cfg: &Config) -> Result<BTreeMap<String, u64>> {
    let mut plan = BTreeMap::new();
    if !cfg.paths.roots.is_empty() {
        plan.insert("local".to_owned(), cfg.watch.local_interval_seconds);
    }
    for (name, instance) in plugins::instances(cfg)? {
        plan.insert(
            name,
            instance
                .interval_seconds
                .unwrap_or(cfg.watch.remote_interval_seconds),
        );
    }
    Ok(plan)
}

impl Status {
    fn reconcile(&mut self, intervals: &BTreeMap<String, u64>) {
        self.sources.retain(|name, _| intervals.contains_key(name));
        for (name, interval) in intervals {
            let status = self.sources.entry(name.clone()).or_default();
            if status.failures == 0 {
                status.next_refresh = status
                    .last_success
                    .map_or(0, |t| t.saturating_add(*interval));
            }
        }
    }

    fn due(&self, now: u64) -> Option<String> {
        self.sources
            .iter()
            .filter(|(_, s)| s.next_refresh <= now)
            .min_by_key(|(_, s)| s.next_refresh)
            .map(|(name, _)| name.clone())
    }
}

fn needs_full(cfg: &Config) -> Result<bool> {
    if !cfg.paths.database.try_exists()? {
        return Ok(true);
    }
    let db = store::open(&cfg.paths.database, false)?;
    let Some(meta) = store::metadata(&db)? else {
        return Ok(true);
    };
    Ok(meta.signature != cfg.signature(cfg.tokenizer_bytes()?.as_deref())?)
}

fn counts(cfg: &Config) -> Result<BTreeMap<String, usize>> {
    let db = store::open(&cfg.paths.database, false)?;
    let mut stmt = db.prepare("SELECT source, count(*) FROM file_sources GROUP BY source")?;
    Ok(stmt
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?)
}

fn event(json: bool, value: serde_json::Value, text: impl fmt::Display) {
    // No filenames, retrieved text, provider response bodies or config values.
    if json {
        let _ = writeln!(io::stdout().lock(), "{value}");
    } else {
        let _ = writeln!(io::stderr().lock(), "{text}");
    }
}

fn refresh(
    cfg: &Config,
    scope: &str,
    plan: &BTreeMap<String, u64>,
    state: &mut Status,
    json: bool,
) -> Result<()> {
    let mut last_message = Instant::now();
    let mut report = |p: IndexProgress<'_>| {
        if last_message.elapsed() >= Duration::from_secs(2) {
            event(
                json,
                json!({"event":"watch_progress","source":scope,"progress":p}),
                format_args!(
                    "[{scope}] {}% · {}/{} · {} errors",
                    p.percent, p.completed, p.total, p.errors
                ),
            );
            last_message = Instant::now();
        }
    };
    let result = check_cancelled().and_then(|_| index::scheduled(cfg, scope, &mut report));
    if cancelled() && result.is_err() {
        return Ok(());
    }
    let finished = now();
    match result {
        Ok(report) => {
            let documents = counts(cfg)?;
            for (name, interval) in plan {
                if scope == "*" || scope == name {
                    state.sources.get_mut(name).unwrap().success(
                        finished,
                        *interval,
                        *documents.get(name).unwrap_or(&0),
                    );
                }
            }
            event(
                json,
                json!({
                    "event": "watch_refresh", "source":scope, "updated":report.updated,
                    "unchanged":report.unchanged, "removed":report.removed,
                    "skipped":report.skipped.len(), "resumed":report.resumed,
                    "recovered":report.recovered, "recovered_vectors":report.recovered_vectors
                }),
                format_args!(
                    "[{scope}] {} updated · {} unchanged · {} removed · {} skipped",
                    report.updated,
                    report.unchanged,
                    report.removed,
                    report.skipped.len()
                ),
            );
        }
        Err(error) => {
            // A full refresh is a single atomic attempt. Retry no sooner
            // than the slowest participating source allows.
            let interval = plan
                .get(scope)
                .copied()
                .unwrap_or_else(|| plan.values().copied().max().unwrap_or(60));
            let mut next = 0;
            let mut reason = None;
            for (name, status) in &mut state.sources {
                if scope == "*" || scope == name {
                    status.failure(finished, interval, cfg.watch.max_backoff_seconds, &error);
                    next = next.max(status.next_refresh);
                    reason = status.error.as_deref();
                }
            }
            event(
                json,
                json!({"event":"watch_error","source":scope,"next_refresh":next, "message":reason}),
                format_args!(
                    "[{scope}] {}. Next attempt at {next} (Unix seconds).",
                    reason.unwrap_or("refresh failed")
                ),
            );
        }
    }
    Ok(())
}

/// Run the CLI's opt-in index watcher. The caller pins the original selection
/// (including its trust requirement) and reapplies CLI overrides on each load.
pub fn run(selection: Selection, load: impl Fn() -> Result<Config>, json: bool) -> Result<()> {
    let initial = load()?;
    portable::ensure_writable(&initial)?;
    // Only keep the scheduler lock across sleeps. Manual refreshes can
    // acquire the separate writer lock whenever the watcher is idle.
    let path = checkpoint::Lock::acquire(&initial)?.dir.join("watch.state");
    let lock_path = path.with_extension("lock");
    ensure!(!lock_path.is_symlink(), "unsafe watch lock");
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(lock_path)?;
    lock.try_lock()
        .context("another watcher is already running for this database")?;
    let mut state = read_state(&path)?.unwrap_or_default();
    ctrlc::set_handler(|| STOP.store(true, Ordering::Relaxed))?;
    state.running = true;
    state.paused = false;
    let mut previous = None;
    save(&path, &state)?;
    while !cancelled() {
        // Check the grant while idle. Parse config and inspect the database
        // only at a scheduled tick or after a configuration change.
        let current = (|| -> Result<_> {
            let digest = revision(&selection)?;
            if !state.paused && previous == Some(digest) && state.due(now()).is_none() {
                return Ok(None);
            }
            let cfg = load()?;
            ensure!(
                cfg.paths.database == initial.paths.database,
                "watch database changed"
            );
            ensure!(
                revision(&selection)? == digest,
                "watch configuration changed"
            );
            let plan = intervals(&cfg)?;
            let full = needs_full(&cfg)?;
            Ok(Some((cfg, digest, plan, full)))
        })();
        if let Ok(Some((cfg, digest, plan, full))) = current {
            let changed = previous != Some(digest) || state.paused;
            state.paused = false;
            previous = Some(digest);
            state.reconcile(&plan);
            let mut due = state.due(now());
            if full {
                let blocked = state
                    .sources
                    .values()
                    .filter(|s| s.failures > 0)
                    .map(|s| s.next_refresh)
                    .max()
                    .unwrap_or(0);
                due = (blocked <= now()).then(|| "*".to_owned());
            }
            if let Some(scope) = &due {
                // Check the revision again between documents, network
                // requests, and before publication, even in a long refresh.
                let pinned = Selection {
                    path: selection.path.clone(),
                    requires_trust: selection.requires_trust,
                };
                REVISION.set(Some((pinned, digest)));
                let result = refresh(&cfg, scope, &plan, &mut state, json);
                REVISION.set(None);
                result?;
            }
            if changed || due.is_some() {
                save(&path, &state)?;
            }
        } else if current.is_err() && !state.paused {
            state.paused = true;
            save(&path, &state)?;
            event(
                json,
                json!({"event":"watch_paused"}),
                "Watch paused. Check the original database, configuration, tokenizer and project trust.",
            );
        }
        // Coalesce edits and recheck grants while idle. Missed intervals are
        // never replayed in a burst after machine sleep or service restart.
        for _ in 0..10 {
            if cancelled() {
                break;
            }
            thread::sleep(Duration::from_millis(100));
        }
    }
    state.running = false;
    save(&path, &state)?;
    event(json, json!({"event":"watch_stopped"}), "Watch stopped.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::header::{HeaderMap, RETRY_AFTER};

    #[test]
    fn coalesces_missed_ticks_and_preserves_remote_backoff_across_restart() -> Result<()> {
        let intervals = BTreeMap::from([("local".into(), 60), ("wiki".into(), 900)]);
        let mut state = Status::default();
        state.reconcile(&intervals);
        state.sources.get_mut("local").unwrap().success(1000, 60, 2);
        state.sources.get_mut("wiki").unwrap().success(1000, 900, 7);
        assert!(state.due(1059).is_none());
        assert_eq!(state.due(1060).as_deref(), Some("local"));
        // Simulate waking up a long time after both timers elapsed.
        assert_eq!(state.due(10_000).as_deref(), Some("local"));
        state
            .sources
            .get_mut("local")
            .unwrap()
            .success(10_000, 60, 3);
        assert_eq!(state.due(10_000).as_deref(), Some("wiki"));
        let error = anyhow::Error::new(RetryAfter(5000)).context("private upstream body");
        state
            .sources
            .get_mut("wiki")
            .unwrap()
            .failure(10_000, 900, 3600, &error);
        let text = serde_json::to_string(&state)?;
        assert!(!text.contains("private"));
        let mut reloaded: Status = serde_json::from_str(&text)?;
        reloaded.reconcile(&intervals);
        let wiki = &reloaded.sources["wiki"];
        assert_eq!(wiki.last_success, Some(1000));
        assert_eq!(wiki.documents, 7);
        assert_eq!(wiki.next_refresh, 15_000);
        assert!(reloaded.due(10_001).is_none());
        assert_eq!(reloaded.due(10_060).as_deref(), Some("local"));
        Ok(())
    }

    #[test]
    fn failures_back_off_then_reset_on_success() {
        let mut status = SourceStatus::default();
        let err = anyhow::anyhow!("sensitive provider message");
        for (now, expected) in [(0, 60), (60, 180), (180, 380), (380, 580)] {
            status.failure(now, 60, 200, &err);
            assert_eq!(status.next_refresh, expected);
        }
        status.success(580, 60, 9);
        assert_eq!(status.failures, 0);
        assert_eq!(status.error, None);
        assert_eq!(status.next_refresh, 640);
    }

    #[test]
    fn parses_http_retry_after() {
        let mut headers = HeaderMap::new();
        assert_eq!(retry_after(&headers), None);
        headers.insert(RETRY_AFTER, "120".parse().unwrap());
        assert_eq!(retry_after(&headers), Some(120));
        let date = httpdate::fmt_http_date(SystemTime::now() + Duration::from_secs(60));
        headers.insert(RETRY_AFTER, date.parse().unwrap());
        assert!((57..=60).contains(&retry_after(&headers).unwrap()));
        headers.insert(RETRY_AFTER, "invalid".parse().unwrap());
        assert_eq!(retry_after(&headers), None);
    }

    #[test]
    fn intervals_must_be_positive() {
        for setting in [
            "local_interval_seconds",
            "remote_interval_seconds",
            "max_backoff_seconds",
        ] {
            let config: Settings = toml::from_str(&format!("{setting}=0")).unwrap();
            assert!(config.validate().is_err());
        }
    }
}
