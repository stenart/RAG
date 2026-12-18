//! Read-only GitHub Wiki capability. The guest sees one immutable tree and can
//! read listed regular blobs by exact path and object ID. It never runs Git,
//! selects a remote, operates on a checkout or sees a credential.

use std::{
    collections::BTreeMap,
    env, fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::Serialize;
use tempfile::TempDir;
use zeroize::Zeroizing;

use crate::{Config, plugins, watch};

const MAX_TREE: u64 = 8 * 1024 * 1024;
const MAX_BLOB: u64 = 16 * 1024 * 1024;
const MAX_PACK: u64 = 256 * 1024 * 1024;
const MAX_FILES: usize = 10_000;

fn remote(repository: &str) -> Result<String> {
    ensure!(
        plugins::repository(repository),
        "invalid GitHub Wiki OWNER/REPO"
    );
    Ok(format!("https://github.com/{repository}.wiki.git"))
}

fn oid(s: &str) -> bool {
    s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

#[derive(Serialize)]
struct Blob {
    path: String,
    revision: String,
    size: u64,
}

fn parse_tree(bytes: &[u8], limit: u64) -> Result<BTreeMap<String, Blob>> {
    let mut files = BTreeMap::new();
    let tree = std::str::from_utf8(bytes).context("GitHub Wiki tree contains a non-UTF-8 path")?;
    ensure!(
        tree.is_empty() || tree.ends_with('\0'),
        "incomplete GitHub Wiki tree"
    );
    for (count, record) in tree.split_terminator('\0').enumerate() {
        ensure!(count < MAX_FILES, "GitHub Wiki tree exceeds 10,000 entries");
        let (header, path) = record
            .split_once('\t')
            .context("invalid GitHub Wiki entry")?;
        let fields: Vec<_> = header.split_ascii_whitespace().collect();
        let [mode, kind, revision, size] = fields.as_slice() else {
            bail!("invalid GitHub Wiki entry");
        };
        // Never follow symlinks or recurse into submodules.
        if matches!(*mode, "120000" | "160000") {
            continue;
        }
        ensure!(
            matches!(*mode, "100644" | "100755")
                && *kind == "blob"
                && oid(revision)
                && !path.contains('\\')
                && !path.chars().any(char::is_control)
                && path.split('/').all(|s| !matches!(s, "" | "." | "..")),
            "unsupported GitHub Wiki tree entry"
        );
        let size = size
            .parse::<u64>()
            .context("invalid GitHub Wiki blob size")?;
        if size > limit {
            tracing::warn!(bytes = size, "omitting oversized GitHub Wiki file");
            continue;
        }
        let blob = Blob {
            path: path.into(),
            revision: (*revision).into(),
            size,
        };
        ensure!(
            files.insert(path.into(), blob).is_none(),
            "duplicate GitHub Wiki path"
        );
    }
    Ok(files)
}

pub(crate) struct GitRepo {
    executable: PathBuf,
    directory: TempDir,
    cache: PathBuf,
    url: String,
    token: Option<Zeroizing<String>>,
    proxy: String,
    timeout: Duration,
    max_bytes: u64,
    files: Option<BTreeMap<String, Blob>>,
}

impl GitRepo {
    pub(crate) fn open(
        settings: &Config,
        repository: &str,
        token: Option<Zeroizing<String>>,
    ) -> Result<Self> {
        let url = remote(repository)?;
        let mut scope = blake3::Hasher::new_derive_key("rust-rag GitHub Wiki objects v1");
        scope.update(url.as_bytes());
        if let Some(key) = &token {
            scope.update(blake3::hash(key.as_bytes()).as_bytes());
        }
        let cache = dirs::cache_dir()
            .context("missing user cache directory")?
            .join("rust-rag")
            .join("wiki")
            .join(scope.finalize().to_hex().as_str());
        let git = if cfg!(windows) { "git.exe" } else { "git" };
        let executable = env::split_paths(&env::var_os("PATH").unwrap_or_default())
            .filter(|dir| dir.is_absolute())
            .map(|dir| dir.join(git))
            .find(|path| path.is_file())
            .context("install Git 2.31 or newer on PATH to index GitHub Wiki")?;
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(cache.join("objects/pack"))?;
        let directory = tempfile::Builder::new()
            .prefix("session-")
            .tempdir_in(&cache)?;
        Ok(Self {
            executable,
            directory,
            cache,
            url,
            token,
            proxy: settings.network.proxy.clone(),
            timeout: Duration::from_secs(settings.timeout_seconds),
            max_bytes: settings.files.max_bytes.min(MAX_BLOB),
            files: None,
        })
    }

    fn command(&self, action: &str) -> Command {
        // Always use a new bare repository. Reuse only raw objects and a
        // validated shallow tip, never the project's or a cached Git config.
        let dir = self.directory.path();
        let mut cmd = Command::new(&self.executable);
        cmd.current_dir(dir)
            .env_clear()
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .env("HOME", dir)
            .env("USERPROFILE", dir)
            .env("XDG_CONFIG_HOME", dir)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", dir.join("no-global-config"))
            .env("GIT_DIR", dir)
            .env("GIT_OBJECT_DIRECTORY", self.cache.join("objects"))
            .env("GIT_ALLOW_PROTOCOL", "https")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_NO_REPLACE_OBJECTS", "1")
            .args([
                "--no-pager",
                "-c",
                "credential.helper=",
                "-c",
                "credential.interactive=false",
                "-c",
                "http.followRedirects=false",
                "-c",
                "http.sslVerify=true",
                "-c",
                "fetch.fsckObjects=true",
                "-c",
                "fetch.unpackLimit=1",
                "-c",
                "gc.auto=0",
                "-c",
                "core.hooksPath=disabled-hooks",
            ]);
        #[cfg(windows)]
        cmd.args(["-c", "http.sslBackend=schannel"]);
        // In particular, do not inherit GIT_CONFIG_*, GIT_TRACE*, GIT_SSL_*
        // or a credential/helper/askpass setting from the calling process.
        for key in ["PATH", "SystemRoot", "WINDIR", "TMP", "TEMP", "TMPDIR"] {
            if let Some(value) = env::var_os(key) {
                cmd.env(key, value);
            }
        }
        cmd.arg(action);
        cmd
    }

    fn fetch_command(&self) -> Command {
        let mut cmd = self.command("fetch");
        // Keep private repository names and credentials out of argv and out
        // of any persistent Git config. Only the fetch process needs them.
        cmd.env("GIT_CONFIG_KEY_0", "remote.wiki.url")
            .env("GIT_CONFIG_VALUE_0", &self.url)
            .env("GIT_CONFIG_KEY_1", "http.lowSpeedLimit")
            .env("GIT_CONFIG_VALUE_1", "1")
            .env("GIT_CONFIG_KEY_2", "http.lowSpeedTime")
            .env("GIT_CONFIG_VALUE_2", self.timeout.as_secs().to_string());
        let mut count = 3;
        if let Some(key) = &self.token {
            let auth = Zeroizing::new(format!("x-access-token:{}", key.as_str()));
            let mut value = Zeroizing::new("Authorization: Basic ".to_string());
            STANDARD.encode_string(auth.as_bytes(), &mut value);
            cmd.env(
                format!("GIT_CONFIG_KEY_{count}"),
                format!("http.{}.extraHeader", self.url),
            )
            .env(format!("GIT_CONFIG_VALUE_{count}"), value.as_str());
            count += 1;
        }
        if self.proxy == "system" {
            for key in ["HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy"] {
                if let Some(value) = env::var_os(key) {
                    cmd.env(key, value);
                }
            }
        } else {
            let proxy = if self.proxy == "direct" {
                ""
            } else {
                &self.proxy
            };
            cmd.env(format!("GIT_CONFIG_KEY_{count}"), "http.proxy")
                .env(format!("GIT_CONFIG_VALUE_{count}"), proxy);
            count += 1;
        }
        for key in ["NO_PROXY", "no_proxy"] {
            if let Some(value) = env::var_os(key) {
                cmd.env(key, value);
            }
        }
        cmd.env("GIT_CONFIG_COUNT", count.to_string()).args([
            "--quiet",
            "--no-tags",
            "--no-write-fetch-head",
            "--no-recurse-submodules",
            "--no-auto-maintenance",
            "--depth=1",
            "wiki",
            "+HEAD:refs/heads/snapshot",
        ]);
        cmd
    }

    fn fetch(&self) -> Result<()> {
        let packs = self.cache.join("objects/pack");
        let previous = pack_size(&packs)?;
        let mut child = self
            .fetch_command()
            .stdout(Stdio::null())
            .spawn()
            .context("cannot start GitHub Wiki fetch")?;
        let started = Instant::now();
        loop {
            let result = child.try_wait();
            if let Ok(Some(status)) = result {
                ensure!(
                    status.success(),
                    "GitHub Wiki fetch failed. Check access, wiki initialization, proxy and Git installation"
                );
                ensure!(
                    pack_size(&packs)?.saturating_sub(previous) <= MAX_PACK,
                    "GitHub Wiki pack exceeds 256 MiB"
                );
                return Ok(());
            }
            if watch::cancelled()
                || result.is_err()
                || started.elapsed() >= self.timeout
                || !pack_size(&packs).is_ok_and(|s| s.saturating_sub(previous) <= MAX_PACK)
            {
                let _ = child.kill();
                let _ = child.wait();
                watch::check_cancelled()?;
                bail!("GitHub Wiki fetch failed or exceeded its time or pack size limit");
            }
            thread::sleep(Duration::from_millis(50));
        }
    }

    pub(crate) fn list(&mut self) -> Result<String> {
        if self.files.is_none() {
            let lock = fs::File::options()
                .create(true)
                .truncate(false)
                .write(true)
                .open(self.cache.join("fetch.lock"))?;
            lock.try_lock()
                .context("another GitHub Wiki refresh is using this cache")?;
            let dir = self.directory.path();
            run(
                self.command("init").args([
                    "--bare",
                    "--quiet",
                    "--template=",
                    "--object-format=sha1",
                ]),
                0,
            )?;
            let tip = self.cache.join("tip");
            if let Ok(previous) = fs::read_to_string(&tip)
                && oid(previous.trim())
                && run(self.command("cat-file").args(["-e", previous.trim()]), 0).is_ok()
            {
                fs::write(dir.join("refs/heads/snapshot"), previous.trim())?;
                fs::write(dir.join("shallow"), format!("{}\n", previous.trim()))?;
            }
            self.fetch()?;
            let head = run(
                self.command("rev-parse")
                    .args(["--verify", "refs/heads/snapshot"]),
                41,
            )?;
            ensure!(
                oid(std::str::from_utf8(&head)?.trim()),
                "invalid GitHub Wiki snapshot"
            );
            let tree = run(
                self.command("ls-tree")
                    .args(["-r", "-z", "-l", "refs/heads/snapshot"]),
                MAX_TREE,
            )?;
            self.files = Some(parse_tree(&tree, self.max_bytes)?);
            let mut temp = tempfile::NamedTempFile::new_in(&self.cache)?;
            temp.write_all(&head)?;
            temp.persist(&tip)?;
        }
        let list = self.files.as_ref().unwrap().values().collect::<Vec<_>>();
        let json = serde_json::to_string(&list)?;
        ensure!(
            json.len() as u64 <= MAX_TREE,
            "GitHub Wiki listing exceeds 8 MiB"
        );
        Ok(json)
    }

    pub(crate) fn read(&mut self, path: &str, revision: &str) -> Result<Vec<u8>> {
        let file = self
            .files
            .as_ref()
            .and_then(|files| files.get(path))
            .filter(|file| file.revision == revision)
            .context("GitHub Wiki blob is outside the current listing")?;
        let bytes = run(
            self.command("cat-file").args(["blob", &file.revision]),
            file.size,
        )?;
        ensure!(
            bytes.len() as u64 == file.size,
            "incomplete GitHub Wiki blob"
        );
        Ok(bytes)
    }
}

fn pack_size(dir: &Path) -> Result<u64> {
    let mut size = 0u64;
    for entry in fs::read_dir(dir)? {
        match entry?.metadata() {
            Ok(meta) => size = size.saturating_add(meta.len()),
            // Git renames pack files atomically while downloading.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(size)
}

// Local plumbing only. Git diagnostics can contain URLs, credentials and text.
fn run(cmd: &mut Command, limit: u64) -> Result<Vec<u8>> {
    let mut child = cmd
        .stdout(Stdio::piped())
        .spawn()
        .context("cannot start Git")?;
    let mut bytes = Vec::new();
    let result = child
        .stdout
        .take()
        .unwrap()
        .take(limit + 1)
        .read_to_end(&mut bytes);
    if result.is_err() || bytes.len() as u64 > limit {
        let _ = child.kill();
        let _ = child.wait();
        bail!("GitHub Wiki response exceeded its limit or could not be read");
    }
    ensure!(
        child.wait()?.success(),
        "GitHub Wiki could not read the Git snapshot"
    );
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    const REV: &str = "0123456789abcdef0123456789abcdef01234567";

    #[test]
    fn repository_cannot_change_the_transport_or_origin() -> Result<()> {
        assert_eq!(
            remote("Example/.github")?,
            "https://github.com/Example/.github.wiki.git"
        );
        for value in [
            "git://host/x",
            "example/..",
            "../name",
            "a/name.git/other",
            "x/y@host",
            "x/a%2fb",
            "a/a\\b",
            "x/#fragment",
        ] {
            assert!(remote(value).is_err());
        }
        Ok(())
    }

    #[test]
    fn only_listed_regular_blobs_are_readable() -> Result<()> {
        let tree = format!(
            "100644 blob {REV}   4\tA/Page 1.md\0\
             100755 blob {REV}   5\tToo-large.md\0\
             120000 blob {REV}   3\tSymlink.md\0\
             160000 commit {REV} -\tSubmodule\0"
        );
        let listing = parse_tree(tree.as_bytes(), 4)?;
        assert_eq!(listing.len(), 1);
        assert_eq!(listing["A/Page 1.md"].revision, REV);
        for invalid in [
            format!("100644 blob {REV} 4\t../secret.md\0"),
            format!("100644 blob {REV} 4\tpath.md"),
            format!("{tree}{tree}"),
            "100644 blob --help 4\tpage.md\0".to_owned(),
        ] {
            assert!(parse_tree(invalid.as_bytes(), 4).is_err());
        }
        let directory = tempfile::tempdir()?;
        let mut repo = GitRepo {
            executable: directory.path().join("no-git"),
            cache: directory.path().to_owned(),
            directory,
            url: remote("example/wiki")?,
            token: None,
            proxy: "direct".to_owned(),
            timeout: Duration::from_secs(5),
            max_bytes: MAX_BLOB,
            files: Some(listing),
        };
        for (path, rev) in [
            ("A/Page 1.md", "HEAD"),
            ("Symlink.md", REV),
            ("Too-large.md", REV),
            ("../secret", REV),
        ] {
            let err = repo.read(path, rev).unwrap_err();
            assert!(err.to_string().contains("outside the current listing"));
        }
        assert!(
            !repo
                .fetch_command()
                .get_envs()
                .filter_map(|(_, value)| value)
                .any(|value| value.to_string_lossy().contains("Authorization:"))
        );
        Ok(())
    }
}
