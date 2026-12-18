//! Declarative source configuration and per-user capability grants.
//! Parse the manifest and verify the component before running any guest code.
//! Credentials are bound by the host and never passed into guest settings.
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{self, IsTerminal, Write},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use zeroize::Zeroizing;

use crate::{Config, config::Model, credentials, discovery, scan};

mod inventory;
pub use inventory::list_credentials;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Credential {
    pub env: Option<String>,
    pub keyring: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Attachments {
    pub enabled: bool,
    pub extensions: Vec<String>,
    pub max_bytes: u64,
    pub max_attachments: usize,
}

impl Default for Attachments {
    fn default() -> Self {
        Self {
            enabled: false,
            extensions: vec!["pdf".into(), "docx".into(), "xlsx".into()],
            max_bytes: 16 * 1024 * 1024,
            max_attachments: 10_000,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Retry {
    pub max_retries: u32,
    pub initial_delay_seconds: u64,
    pub max_delay_seconds: u64,
}

impl Default for Retry {
    fn default() -> Self {
        Self {
            max_retries: 3,
            initial_delay_seconds: 2,
            max_delay_seconds: 30,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Instance {
    pub enabled: bool,
    pub plugin: String,
    pub manifest: Option<PathBuf>,
    pub base_url: String,
    pub credentials: BTreeMap<String, Credential>,
    pub settings: toml::Table,
    pub repository: Option<String>,
    pub spaces: Vec<String>,
    pub page_size: u32,
    pub max_pages: usize,
    pub attachments: Attachments,
    pub retry: Retry,
    pub interval_seconds: Option<u64>,
}

impl Default for Instance {
    fn default() -> Self {
        Self {
            enabled: false,
            plugin: String::new(),
            manifest: None,
            base_url: String::new(),
            credentials: BTreeMap::new(),
            settings: toml::Table::new(),
            repository: None,
            spaces: Vec::new(),
            page_size: 50,
            max_pages: 10_000,
            attachments: Attachments::default(),
            retry: Retry::default(),
            interval_seconds: None,
        }
    }
}

fn identifier(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 96
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
}

pub(crate) fn repository(s: &str) -> bool {
    s.split_once('/').is_some_and(|(owner, repo)| {
        (1..=39).contains(&owner.len())
            && !owner.starts_with('-')
            && !owner.ends_with('-')
            && owner
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'-')
            && !repo.is_empty()
            && repo.len() <= 100
            && !matches!(repo, "." | "..")
            && repo
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.'))
    })
}

impl Instance {
    /// Only non-secret fields may cross the component boundary.
    pub fn guest_settings(&self) -> Value {
        let mut settings = json!(self.settings);
        settings["base_url"] = json!(self.base_url);
        settings["repository"] = json!(self.repository);
        settings["spaces"] = json!(self.spaces);
        settings["page_size"] = json!(self.page_size);
        settings["max_pages"] = json!(self.max_pages);
        settings["attachments"] = json!(self.attachments);
        settings
    }

    fn normalize(&mut self, name: &str) -> Result<()> {
        ensure!(
            identifier(&self.plugin),
            "set plugins.{name}.plugin to the plugin ID"
        );
        if self.plugin == "github-wiki" {
            if self.base_url.is_empty() {
                self.base_url = "https://github.com".into();
            }
            ensure!(
                self.base_url.trim_end_matches('/') == "https://github.com"
                    && self.repository.as_deref().is_some_and(repository),
                "plugins.{name} requires a GitHub.com repository in owner/name form"
            );
        }
        let url = Model {
            base_url: self.base_url.clone(),
            ..Default::default()
        }
        .endpoint_url("plugin")?;
        ensure!(
            url.scheme() == "https" || credentials::loopback(&url),
            "plugins.{name}.base_url requires HTTPS except on loopback"
        );
        self.base_url = url.as_str().trim_end_matches('/').to_owned();
        if self.plugin == "confluence" {
            let mut keys = BTreeSet::new();
            ensure!(
                !self.spaces.is_empty()
                    && self.spaces.iter().all(|s| !s.is_empty()
                        && s.len() <= 255
                        && !s.chars().any(|c| c.is_control() || c.is_whitespace())
                        && keys.insert(s.to_lowercase())),
                "plugins.{name}.spaces requires distinct space keys"
            );
        }
        ensure!(
            (1..=200).contains(&self.page_size) && (1..=1_000_000).contains(&self.max_pages),
            "plugins.{name} page_size must be 1..=200 and max_pages 1..=1000000"
        );
        if self.attachments.enabled {
            let files = &mut self.attachments;
            ensure!(
                (1..=64 * 1024 * 1024).contains(&files.max_bytes)
                    && (1..=1_000_000).contains(&files.max_attachments),
                "plugins.{name} attachment limits must be 1..=67108864 bytes and 1..=1000000 items"
            );
            for ext in &mut files.extensions {
                *ext = ext.trim_start_matches('.').to_ascii_lowercase();
            }
            files.extensions.sort();
            files.extensions.dedup();
            ensure!(
                !files.extensions.is_empty()
                    && files
                        .extensions
                        .iter()
                        .all(|s| matches!(s.as_str(), "pdf" | "docx" | "xlsx")),
                "plugins.{name} attachment extensions must select from pdf, docx and xlsx"
            );
        }
        ensure!(
            self.interval_seconds
                .is_none_or(|s| (1..=31_536_000).contains(&s)),
            "plugins.{name}.interval_seconds must be 1..=31536000"
        );
        ensure!(
            self.retry.max_retries <= 10
                && self.retry.initial_delay_seconds <= self.retry.max_delay_seconds
                && self.retry.max_delay_seconds <= 3600,
            "plugins.{name} permits up to 10 retries with initial <= maximum <= 3600 seconds"
        );
        for (slot, source) in &self.credentials {
            ensure!(
                identifier(slot) && (source.keyring.is_some() ^ source.env.is_some()),
                "plugins.{name}.credentials must specify exactly one keyring or env per named credential"
            );
            self.model(slot, source).validate("plugin")?;
        }
        Ok(())
    }

    fn model(&self, slot: &str, source: &Credential) -> Model {
        // A GitHub credential is restricted to this wiki, never the entire host.
        let base_url = if self.plugin == "github-wiki" && slot == "pat" {
            format!(
                "{}/{}.wiki.git",
                self.base_url,
                self.repository.as_deref().unwrap_or_default()
            )
        } else {
            self.base_url.clone()
        };
        Model {
            base_url,
            api_key_env: source.env.clone(),
            api_key_keyring: source.keyring.clone(),
            ..Default::default()
        }
    }
}

/// Expand the older single [confluence] source as an ordinary named instance.
/// No path expansion, credential access, component loading or network I/O here.
pub fn instances(cfg: &Config) -> Result<BTreeMap<String, Instance>> {
    let mut list = cfg.plugins.clone();
    let legacy = &cfg.confluence;
    if legacy.enabled {
        ensure!(
            !list.contains_key("confluence"),
            "choose either [confluence] or [plugins.confluence]"
        );
        list.insert(
            "confluence".into(),
            Instance {
                enabled: true,
                plugin: "confluence".into(),
                base_url: legacy.base_url.clone(),
                spaces: legacy.spaces.clone(),
                page_size: legacy.page_size,
                max_pages: legacy.max_pages,
                attachments: legacy.attachments.clone(),
                retry: legacy.retry.clone(),
                credentials: BTreeMap::from([(
                    "pat".into(),
                    Credential {
                        env: legacy.api_key_env.clone(),
                        keyring: legacy.api_key_keyring.clone(),
                    },
                )]),
                ..Default::default()
            },
        );
    }
    list.retain(|_, instance| instance.enabled);
    for (name, instance) in &mut list {
        ensure!(
            identifier(name) && !matches!(name.as_str(), "local" | "provider"),
            "invalid or reserved plugin instance name"
        );
        instance.normalize(name)?;
    }
    Ok(list)
}

pub fn validate(cfg: &Config) -> Result<()> {
    let enabled = instances(cfg)?;
    ensure!(
        cfg!(feature = "plugins") || enabled.is_empty(),
        "plugins are enabled. Build rust-rag with --features plugins"
    );
    Ok(())
}

pub fn signature(cfg: &Config) -> Result<String> {
    let mut list = instances(cfg)?;
    if list.is_empty() {
        return Ok(String::new());
    }
    for i in list.values_mut() {
        // Limits on listing size, timers and retry policy cannot change content.
        i.page_size = 0;
        i.max_pages = 0;
        i.attachments.max_attachments = 0;
        i.retry = Retry::default();
        i.interval_seconds = None;
        i.manifest = None;
    }
    let custom = cfg
        .confluence
        .enabled
        .then_some(&cfg.confluence.component_sha256);
    let bytes = serde_json::to_vec(&(list, custom))?;
    Ok(blake3::hash(&bytes).to_hex().to_string())
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub id: String,
    pub version: String,
    pub interface: String,
    pub component: String,
    pub component_sha256: String,
    #[serde(default)]
    pub credentials: BTreeMap<String, Slot>,
    pub permissions: Permissions,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Slot {
    pub required: bool,
    pub scheme: String,
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct Permissions {
    pub http: Vec<Route>,
    pub git: bool,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Route {
    pub method: String,
    pub path: String,
    pub credential: Option<String>,
    #[serde(default)]
    pub attachment: bool,
    #[serde(default)]
    pub query: Option<BTreeMap<String, String>>,
}

fn external(path: &Path) -> Result<(Manifest, PathBuf)> {
    let bytes = scan::read_limited(path, 256 * 1024)
        .with_context(|| format!("cannot read plugin manifest {}", path.display()))?;
    let manifest: Manifest = toml::from_str(std::str::from_utf8(&bytes)?)
        .map_err(|_| anyhow::anyhow!("invalid plugin manifest TOML or unknown permissions"))?;
    let component = &manifest.component;
    ensure!(
        component.ends_with(".wasm")
            && component
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-' | b'_')),
        "manifest component must be a .wasm filename in the package directory"
    );
    let file = path.with_file_name(component);
    Ok((manifest, file))
}

pub fn reserved(cfg: &Config) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    for manifest in cfg.plugins.values().filter_map(|p| p.manifest.as_ref()) {
        paths.push(manifest.clone());
        if let Ok((_, path)) = external(manifest) {
            paths.push(path);
        }
    }
    paths
}

impl Manifest {
    fn validate_package(&self, id: &str) -> Result<()> {
        ensure!(
            self.id == id
                && self.interface == "rust-rag:source@1.0.0"
                && !self.version.is_empty()
                && self.version.len() <= 96
                && !self.version.chars().any(char::is_control),
            "plugin manifest ID or interface mismatch"
        );
        for (name, slot) in &self.credentials {
            ensure!(
                identifier(name) && matches!(slot.scheme.as_str(), "basic" | "bearer"),
                "invalid plugin credential name or authentication scheme"
            );
        }
        if self.permissions.git {
            ensure!(
                self.credentials
                    .get("pat")
                    .is_some_and(|s| s.scheme == "basic"),
                "Git requires a basic pat slot"
            );
        }
        for r in &self.permissions.http {
            let path = &r.path;
            ensure!(
                matches!(r.method.as_str(), "GET" | "HEAD" | "POST")
                    && r.credential
                        .as_ref()
                        .is_none_or(|name| self.credentials.contains_key(name))
                    && r.query
                        .as_ref()
                        .is_none_or(|fields| fields.iter().all(|(k, v)| {
                            !k.is_empty() && !k.chars().chain(v.chars()).any(char::is_control)
                        }))
                    && path.len() <= 4096
                    && path.split('/').all(|segment| matches!(
                        segment,
                        "*" | "**" | "{id}" | "{item_id}" | "{parent_id}" | "{filename}"
                    ) || !matches!(segment, "" | "." | "..")
                        && segment
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"-_.~".contains(&b)))
                    && !path.contains("**/"),
                "invalid plugin HTTP route or undeclared credential"
            );
        }
        Ok(())
    }

    fn validate(&self, instance: &Instance) -> Result<()> {
        ensure!(
            instance
                .credentials
                .keys()
                .all(|k| self.credentials.contains_key(k)),
            "credential is not declared by this plugin"
        );
        if self.permissions.git {
            ensure!(
                instance.base_url == "https://github.com"
                    && instance.repository.as_deref().is_some_and(repository),
                "Git requires a GitHub.com wiki repository"
            );
        }
        Ok(())
    }
}

/// Directory packages and explicit manifest overrides use the same validation.
/// A legacy component override still takes its permissions from the installed manifest.
fn package(
    cfg: &Config,
    id: &str,
    path: Option<&Path>,
    legacy: bool,
) -> Result<(Manifest, Vec<u8>)> {
    use sha2::{Digest, Sha256};
    let (mut manifest, mut component) = if let Some(path) = path {
        external(path)?
    } else {
        ensure!(identifier(id), "invalid plugin ID");
        let dir = cfg.paths.plugins.join(id);
        let meta = fs::symlink_metadata(&dir).with_context(|| {
            format!("cannot open plugin directory {}. Build and install the package or check paths.plugins", dir.display())
        })?;
        ensure!(
            meta.is_dir(),
            "expected a plugin directory at {}",
            dir.display()
        );
        external(&dir.join("manifest.toml"))?
    };
    manifest.validate_package(id)?;
    let mut checksum = "manifest component_sha256";
    if legacy && let Some(path) = &cfg.confluence.component {
        component = path.clone();
        manifest.component_sha256 = cfg
            .confluence
            .component_sha256
            .clone()
            .context("missing confluence.component_sha256")?;
        checksum = "confluence.component_sha256";
    }
    let bytes = scan::read_limited(&component, 8 * 1024 * 1024)
        .with_context(|| format!("cannot read plugin component {}", component.display()))?;
    let digest = hex::encode(Sha256::digest(&bytes));
    ensure!(
        digest.eq_ignore_ascii_case(&manifest.component_sha256),
        "plugin {id} does not match {checksum}"
    );
    Ok((manifest, bytes))
}

/// The grant includes the selected config path as well as the resolved path.
/// Neither approving a symlink elsewhere nor copying the package into a new
/// checkout confers privileges in this project.
fn record(cfg: &Config, name: &str) -> Result<PathBuf> {
    ensure!(identifier(name), "invalid plugin instance name");
    let primary = cfg
        .sources()
        .last()
        .context("plugin approval needs a configuration file")?;
    let selected = cfg.selected.as_ref().unwrap_or(primary);
    let user = discovery::user_path()?;
    let dir = user.with_file_name("plugin-grants");
    let project = selected.parent().context("plugin project path missing")?;
    if selected != &user {
        ensure!(
            !dir.starts_with(project) && !dir.canonicalize().is_ok_and(|d| d.starts_with(project)),
            "plugin grants must be stored outside the project"
        );
    }
    let mut key = blake3::Hasher::new_derive_key("rust-rag plugin grant v1");
    key.update(selected.as_os_str().as_encoded_bytes());
    key.update(&[0]);
    key.update(primary.as_os_str().as_encoded_bytes());
    key.update(&[0]);
    key.update(name.as_bytes());
    Ok(dir.join(key.finalize().to_hex().as_str()))
}

pub struct Approved {
    pub name: String,
    pub manifest: Manifest,
    pub instance: Instance,
    pub bytes: Vec<u8>,
    pub digest: String,
    grant: PathBuf,
}

impl Approved {
    fn review(cfg: &Config, name: &str) -> Result<Self> {
        let instance = instances(cfg)?
            .remove(name)
            .with_context(|| format!("no enabled plugin named {name}"))?;
        Self::from_instance(cfg, name, instance)
    }

    fn from_instance(cfg: &Config, name: &str, mut instance: Instance) -> Result<Self> {
        let (manifest, bytes) = package(
            cfg,
            &instance.plugin,
            instance.manifest.as_deref(),
            name == "confluence" && cfg.confluence.enabled,
        )?;
        manifest.validate(&instance)?;
        // Register required slots before asking for approval. Optional slots
        // remain unbound until explicitly configured (e.g. public GitHub).
        for (slot, definition) in &manifest.credentials {
            if definition.required {
                instance
                    .credentials
                    .entry(slot.clone())
                    .or_insert_with(|| Credential {
                        keyring: Some(format!("rust-rag.{name}.{slot}")),
                        env: None,
                    });
            }
        }
        let grant = record(cfg, name)?;
        let mut scope = instance.clone();
        scope.retry = Retry::default();
        scope.interval_seconds = None;
        let digest = blake3::hash(&serde_json::to_vec(&(
            name,
            &manifest,
            scope,
            grant.file_name().and_then(|n| n.to_str()),
        ))?)
        .to_hex()
        .to_string();
        Ok(Self {
            name: name.into(),
            manifest,
            instance,
            bytes,
            digest,
            grant,
        })
    }

    fn granted(&self) -> Result<bool> {
        match fs::symlink_metadata(&self.grant) {
            Ok(m) if m.is_file() && m.len() == 64 => {
                Ok(fs::read(&self.grant)? == self.digest.as_bytes())
            }
            Ok(_) => Ok(false),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e).context("cannot check plugin approval"),
        }
    }

    pub fn recheck(&self) -> Result<()> {
        ensure!(
            self.granted()?,
            "plugin {} needs approval. Review and run rust-rag plugins approve {}",
            self.name,
            self.name
        );
        Ok(())
    }

    fn model(&self, slot: &str) -> Result<Model> {
        let binding = self.instance.credentials.get(slot).context(
            "bind this plugin credential to a keyring account or environment variable first",
        )?;
        Ok(self.instance.model(slot, binding))
    }

    pub(crate) fn key(&self, slot: &str) -> Result<Option<Zeroizing<String>>> {
        self.recheck()?;
        let spec = self
            .manifest
            .credentials
            .get(slot)
            .context("credential is not declared by this plugin")?;
        if !spec.required && !self.instance.credentials.contains_key(slot) {
            return Ok(None);
        }
        let model = self.model(slot)?;
        let url = model.endpoint_url("plugin")?;
        let key = credentials::resolve(&model, "plugin", &url)?;
        ensure!(
            !spec.required || key.is_some(),
            "missing required plugin credential"
        );
        Ok(key)
    }

    fn summary(&self) -> Result<Value> {
        let mut review = Vec::new();
        self.display_review(&mut review)?;
        Ok(json!({
            "review":String::from_utf8(review)?,
            "name":self.name,"plugin":self.manifest.id,"version":self.manifest.version,"enabled":true,
            "component_sha256":self.manifest.component_sha256,
            "base_url":self.instance.base_url,"repository":self.instance.repository,
            "spaces":self.instance.spaces,"attachments":self.instance.attachments,
            "permissions":self.manifest.permissions,"credentials":self.manifest.credentials,
            "bindings":self.instance.credentials,
            "settings_keys": self.instance.settings.keys().collect::<Vec<_>>(),
            "approved":self.granted()?,"digest":self.digest
        }))
    }

    fn display_review(&self, mut out: impl Write) -> Result<()> {
        let i = &self.instance;
        let m = &self.manifest;
        writeln!(
            out,
            "Plugin review · {}  /  {} {}",
            self.name, m.id, m.version
        )?;
        writeln!(
            out,
            "Approval        {}",
            if self.granted()? {
                "approved"
            } else {
                "pending"
            }
        )?;
        writeln!(out, "Scope           this user and project only")?;
        writeln!(out, "SHA-256         {}", m.component_sha256)?;
        writeln!(out, "Site            {}", i.base_url)?;
        if !i.spaces.is_empty() {
            writeln!(out, "Spaces          {}", i.spaces.join(", "))?;
        }
        if i.attachments.enabled {
            writeln!(
                out,
                "Attachments     {} ({} bytes each)",
                i.attachments.extensions.join(", "),
                i.attachments.max_bytes
            )?;
        }
        writeln!(out, "\nNetwork access")?;
        if !m.permissions.git
            && !m
                .permissions
                .http
                .iter()
                .any(|r| !r.attachment || i.attachments.enabled)
        {
            writeln!(out, "  None")?;
        }
        if m.permissions.git {
            writeln!(
                out,
                "Git read        {}.wiki.git",
                i.repository.as_deref().unwrap_or_default()
            )?;
        }
        for r in &m.permissions.http {
            if !r.attachment || i.attachments.enabled {
                writeln!(
                    out,
                    "HTTP            {} {} (credential {})",
                    r.method,
                    r.path,
                    r.credential.as_deref().unwrap_or("none")
                )?;
                if let Some(query) = &r.query {
                    writeln!(out, "  Query         {}", serde_json::to_string(query)?)?;
                } else {
                    writeln!(out, "  Query         any parameters")?;
                }
            }
        }
        if !m.credentials.is_empty() {
            writeln!(out, "\nCredentials · applied by Rust")?;
        }
        for (slot, spec) in &m.credentials {
            let Some(source) = i.credentials.get(slot) else {
                writeln!(out, "  {slot} · unbound (optional)")?;
                continue;
            };
            let (kind, label) = match &source.env {
                Some(env) => ("environment", env.as_str()),
                None => (
                    "OS password store",
                    source.keyring.as_deref().unwrap_or_default(),
                ),
            };
            writeln!(
                out,
                "  {slot} · {} · {} · {kind} {label:?}",
                spec.scheme,
                if spec.required {
                    "required"
                } else {
                    "optional"
                }
            )?;
        }
        if !i.settings.is_empty() {
            writeln!(
                out,
                "Review settings in [plugins.{}.settings] before approving.",
                self.name
            )?;
        }
        Ok(())
    }

    fn approve(&self, cfg: &Config) -> Result<()> {
        self.display_review(io::stderr().lock())?;
        eprint!("Allow these plugin permissions? [y/N] ");
        io::stderr().flush()?;
        let mut reply = String::new();
        io::stdin().read_line(&mut reply)?;
        ensure!(
            matches!(reply.trim().to_ascii_lowercase().as_str(), "y" | "yes"),
            "plugin permissions declined"
        );
        ensure!(
            Self::review(cfg, &self.name)?.digest == self.digest,
            "plugin changed during review. Inspect it again before approving"
        );
        let dir = self.grant.parent().context("missing grant directory")?;
        fs::create_dir_all(dir)?;
        ensure!(
            fs::symlink_metadata(dir)?.is_dir(),
            "invalid plugin grant directory"
        );
        let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
        tmp.write_all(self.digest.as_bytes())?;
        tmp.persist(&self.grant)
            .context("cannot save plugin approval")?;
        Ok(())
    }

    fn setup(&self) -> Result<()> {
        for (slot, binding) in &self.instance.credentials {
            if binding.keyring.is_some() && self.key(slot).is_err() {
                let label = format!("{}.{}", self.name, slot);
                let key = Zeroizing::new(rpassword::prompt_password(format!(
                    "Enter {label} for {} (hidden, blank cancels): ",
                    self.instance.base_url
                ))?);
                ensure!(!key.is_empty(), "credential setup cancelled");
                self.recheck()?;
                credentials::StoredKey::for_model(&self.model(slot)?, &label)?.set(&key)?;
            }
        }
        Ok(())
    }
}

/// Always validate the exact bytes that the runtime will instantiate.
pub fn authorize(cfg: &Config, name: &str) -> Result<Approved> {
    let review = Approved::review(cfg, name)?;
    review.recheck()?;
    Ok(review)
}

pub fn prepare(cfg: &Config, interactive: bool) -> Result<()> {
    let interactive = interactive && io::stdin().is_terminal() && io::stderr().is_terminal();
    for name in instances(cfg)?.keys() {
        let review = Approved::review(cfg, name)?;
        if interactive && !review.granted()? {
            review.approve(cfg)?;
        }
        review.recheck()?;
        if interactive {
            review.setup()?;
        }
    }
    Ok(())
}

pub fn credential(cfg: &Config, target: &str) -> Result<Model> {
    if target == "confluence" && !cfg.plugins.contains_key("confluence") {
        return Ok(cfg.confluence.credentials());
    }
    let (name, slot) = if target == "confluence" {
        ("confluence", "pat")
    } else {
        target
            .split_once('.')
            .context("expected a model name or <plugin instance>.<slot>")?
    };
    let plugin = Approved::review(cfg, name)?;
    ensure!(
        plugin.manifest.credentials.contains_key(slot),
        "undeclared plugin credential"
    );
    plugin.model(slot)
}

pub fn manage(cfg: &Config, action: &str, name: Option<&str>, json: bool) -> Result<()> {
    manage_reviewed(cfg, action, name, json, None)
}

/// Match a previous interactive review before accepting a separate confirmation.
pub fn manage_reviewed(
    cfg: &Config,
    action: &str,
    name: Option<&str>,
    json: bool,
    expected: Option<&str>,
) -> Result<()> {
    let output = match action {
        "list" => return inventory::list_plugins(cfg, json),
        "inspect" | "approve" => {
            let plugin = Approved::review(cfg, name.context("expected plugin name")?)?;
            if action == "approve" {
                ensure!(
                    expected.is_none_or(|d| d == plugin.digest),
                    "plugin changed since inspection. Review its permissions again"
                );
                plugin.approve(cfg)?;
                if !json {
                    println!("Approved {} for this project.", plugin.name);
                    return Ok(());
                }
            } else if !json {
                return plugin.display_review(io::stdout().lock());
            }
            plugin.summary()?
        }
        "revoke" => {
            // Permit revocation after a component or manifest is removed.
            let name = name.context("expected plugin name")?;
            match fs::remove_file(record(cfg, name)?) {
                Ok(()) => (),
                Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                Err(e) => return Err(e).context("cannot revoke plugin approval"),
            }
            json!({"name":name,"approved":false})
        }
        _ => bail!("unknown plugin operation"),
    };
    if json {
        println!("{output}")
    } else {
        println!("{}", serde_json::to_string_pretty(&output)?)
    }
    Ok(())
}
