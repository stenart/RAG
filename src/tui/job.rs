//! A child gets exactly the regular CLI trust checks, locks, network policy
//! and exit status. Never inherit the TUI's terminal or put secrets in argv.
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::{
    collections::VecDeque,
    io::{BufRead, BufReader, Read, Write},
    process::{Child, Command, Stdio},
    sync::mpsc::{self, Receiver, SyncSender, TryRecvError},
    thread,
    time::Instant,
};
use zeroize::Zeroizing;

pub struct Request {
    pub name: String,
    pub args: Vec<String>,
    pub input: Option<Zeroizing<String>>,
}

impl Request {
    pub fn new(name: &str) -> Self {
        Self {
            name: name.into(),
            args: Vec::new(),
            input: None,
        }
    }

    /// The caller must display the matching inspection and receive a positive
    /// keystroke. The CLI rechecks the digest against the current installation.
    pub fn approved(review: &Value) -> Result<Self> {
        let digest = review["digest"]
            .as_str()
            .context("missing approval digest")?;
        let name = review["name"].as_str().context("missing plugin name")?;
        ensure!(
            digest.len() == 64
                && digest.bytes().all(|b| b.is_ascii_hexdigit())
                && review["permissions"].is_object(),
            "incomplete permission review"
        );
        Ok(Self {
            name: "plugins approve".into(),
            args: vec![
                format!("--review-digest={digest}"),
                "--".into(),
                name.into(),
            ],
            input: Some(Zeroizing::new("yes\n".to_owned())),
        })
    }

    fn argv(&self, globals: &[String]) -> Vec<String> {
        std::iter::once("--json".to_owned())
            .chain(globals.iter().cloned())
            .chain(self.name.split_ascii_whitespace().map(str::to_owned))
            .chain(self.args.iter().cloned())
            .collect()
    }
}

#[derive(Default)]
pub struct Output {
    pub data: Value,
    pub progress: Value,
    pub log: VecDeque<String>,
}

impl Output {
    fn push(&mut self, stderr: bool, line: String) {
        if let Ok(value) = serde_json::from_str::<Value>(&line) {
            match value["event"].as_str() {
                Some("watch_progress") | Some("index_progress") => {
                    self.progress = value;
                    return;
                }
                Some("watch_error" | "watch_refresh" | "watch_paused" | "watch_stopped") => {
                    self.progress = Value::Null;
                }
                _ if !stderr => {
                    self.data = value;
                    return;
                }
                _ => {}
            }
        }
        // Keep long-running watch and trace sessions bounded.
        if self.log.len() == 200 {
            self.log.pop_front();
        }
        self.log.push_back(line);
    }
}

fn read_lines(pipe: impl Read + Send + 'static, stderr: bool, tx: SyncSender<(bool, String)>) {
    thread::spawn(move || {
        for line in BufReader::new(pipe).lines() {
            let item = match line {
                Ok(line) => (stderr, line),
                Err(e) => {
                    let _ = tx.send((true, format!("Could not read command output: {e}")));
                    break;
                }
            };
            if tx.send(item).is_err() {
                break;
            }
        }
    });
}

pub struct Job {
    child: Child,
    lines: Receiver<(bool, String)>,
    pub started: Instant,
    pub output: Output,
    pub name: String,
}

impl Job {
    pub fn start(req: Request, globals: &[String]) -> Result<Self> {
        let mut child = Command::new(std::env::current_exe()?)
            .args(req.argv(globals))
            .env_remove("RUST_RAG_TRACE")
            .stdin(if req.input.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("could not launch rust-rag")?;
        let (tx, lines) = mpsc::sync_channel(256);
        read_lines(child.stdout.take().unwrap(), false, tx.clone());
        read_lines(child.stderr.take().unwrap(), true, tx.clone());
        if let Some(input) = req.input {
            let mut pipe = child.stdin.take().unwrap();
            thread::spawn(move || {
                if let Err(e) = pipe.write_all(input.as_bytes()) {
                    let _ = tx.send((true, format!("Could not write command input: {e}")));
                }
            });
        }
        Ok(Self {
            child,
            lines,
            started: Instant::now(),
            output: Output::default(),
            name: req.name,
        })
    }

    pub fn poll(&mut self) -> Result<Option<bool>> {
        // Bound each pass so a trace flood cannot starve the keyboard. Drain
        // both pipes to EOF before using the exit code or presenting a review.
        for _ in 0..1024 {
            match self.lines.try_recv() {
                Ok((stderr, line)) => self.output.push(stderr, line),
                Err(TryRecvError::Disconnected) => {
                    return Ok(self.child.try_wait()?.map(|s| s.success()));
                }
                Err(TryRecvError::Empty) => break,
            }
        }
        Ok(None)
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        // Esc, Ctrl+C and terminal errors must never orphan a watcher.
        if !matches!(self.child.try_wait(), Ok(Some(_))) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use serde_json::json;

    #[test]
    fn permission_digest_is_bound_to_the_inspection() {
        let mut inspect = json!({"name":"-example","permissions":{}});
        assert!(Request::approved(&inspect).is_err());
        inspect["digest"] = json!("f".repeat(64));
        let req = Request::approved(&inspect).unwrap();
        assert_eq!(req.input.as_ref().unwrap().as_str(), "yes\n");
        let argv = req.argv(&[]);
        assert!(argv.contains(&format!("--review-digest={}", "f".repeat(64))));
        assert!(!argv.iter().any(|arg| arg.contains("yes")));
        super::super::Cli::try_parse_from(std::iter::once("rust-rag".to_owned()).chain(argv))
            .unwrap();
    }

    #[test]
    fn progress_stream_does_not_replace_final_result() {
        let mut output = Output::default();
        for _ in 0..500 {
            output.push(true, "trace".into());
        }
        output.push(false, json!({"chunks":3}).to_string());
        output.push(
            true,
            json!({"event":"index_progress","percent":100}).to_string(),
        );
        assert_eq!(output.log.len(), 200);
        assert_eq!(output.data["chunks"], 3);
        assert_eq!(output.progress["percent"], 100);
    }
}
