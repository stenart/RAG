//! Read-only discovery. Validate packages without instantiating components,
//! requesting approvals, or resolving any credentials.
use super::*;

fn installed(cfg: &Config, errors: &mut Vec<String>) -> Result<Vec<Manifest>> {
    let entries = match fs::read_dir(&cfg.paths.plugins) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        other => other.with_context(|| format!("cannot list {}", cfg.paths.plugins.display()))?,
    };
    let mut ids = BTreeSet::new();
    for entry in entries {
        let entry = entry?;
        let Ok(id) = entry.file_name().into_string() else {
            continue;
        };
        if !identifier(&id) || !entry.file_type()?.is_dir() {
            continue;
        }
        // A source checkout may also have SDK, WIT and build directories.
        match entry.path().join("manifest.toml").try_exists() {
            Ok(false) => continue,
            Err(e) => errors.push(format!("{id}: {e}")),
            Ok(true) => {
                ids.insert(id);
            }
        }
    }
    let mut packages = Vec::new();
    for id in ids {
        match package(cfg, &id, None, false) {
            Ok((manifest, _)) => packages.push(manifest),
            Err(e) => errors.push(format!("{id}: {e:#}")),
        }
    }
    Ok(packages)
}

pub(super) fn list_plugins(cfg: &Config, json: bool) -> Result<()> {
    let mut errors = Vec::new();
    let available = installed(cfg, &mut errors)?;
    let mut plugins = Vec::new();
    for (name, instance) in instances(cfg)? {
        let id = instance.plugin.clone();
        let review = Approved::from_instance(cfg, &name, instance).and_then(|p| p.summary());
        match review {
            Ok(summary) => plugins.push(summary),
            Err(e) => {
                errors.push(format!("{name}: {e:#}"));
                plugins.push(json!({"name":name, "plugin":id, "enabled":true, "approved":false, "error":e.to_string()}));
            }
        }
    }
    for (name, instance) in &cfg.plugins {
        if !instance.enabled {
            plugins.push(json!({"name":name, "plugin":instance.plugin, "enabled":false}));
        }
    }
    if json {
        println!(
            "{}",
            json!({
                "directory":cfg.paths.plugins, "runtime":cfg!(feature="plugins"),
                "available":available, "plugins":plugins, "errors":errors
            })
        );
        return Ok(());
    }
    println!("Installed packages in {}", cfg.paths.plugins.display());
    if available.is_empty() {
        println!("  None. Build the plugins or check paths.plugins.");
    }
    for m in available {
        let slots = m
            .credentials
            .iter()
            .map(|(name, slot)| {
                format!(
                    "{name} ({})",
                    if slot.required {
                        "required"
                    } else {
                        "optional"
                    }
                )
            })
            .collect::<Vec<_>>()
            .join(", ");
        println!(
            "  {}  {}  {}",
            m.id,
            m.version,
            if slots.is_empty() {
                "no credentials"
            } else {
                &slots
            }
        );
    }
    println!("Configured instances");
    if plugins.is_empty() {
        println!("  None. Add a [plugins.NAME] section to your configuration.");
    }
    for p in plugins {
        let status = if p["enabled"] == false {
            "disabled"
        } else if p.get("error").is_some() {
            "unavailable"
        } else if p["approved"] == true {
            "approved"
        } else {
            "needs approval"
        };
        println!(
            "  {}  {}  {status}",
            p["name"].as_str().unwrap_or_default().escape_default(),
            p["plugin"].as_str().unwrap_or_default().escape_default()
        );
    }
    if !cfg!(feature = "plugins") {
        println!("Build rust-rag with --features plugins to run source plugins.");
    }
    for error in errors {
        eprintln!("Warning: {error}");
    }
    Ok(())
}

#[derive(Serialize)]
struct Target {
    target: String,
    source: &'static str,
    settable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    required: Option<bool>,
}

impl Target {
    fn new(name: &str, model: &Model, required: Option<bool>) -> Self {
        let source = if model.api_key_keyring.is_some() {
            "keyring"
        } else if model.api_key_env.is_some() {
            "env"
        } else {
            "unbound"
        };
        Self {
            target: name.into(),
            source,
            settable: credentials::StoredKey::check_target(model, name).is_ok(),
            required,
        }
    }
}

pub fn list_credentials(cfg: &Config, json: bool) -> Result<()> {
    let mut targets = vec![
        Target::new("embeddings", &cfg.embeddings, None),
        Target::new("chat", &cfg.chat, None),
        Target::new("reranker", &cfg.reranker.endpoint, None),
    ];
    for id in cfg.providers.keys() {
        targets.push(Target::new(
            &format!("provider.{id}"),
            &cfg.provider_model(id)?,
            None,
        ));
    }
    if !cfg.plugins.contains_key("confluence") && !cfg.confluence.base_url.is_empty() {
        targets.push(Target::new(
            "confluence",
            &cfg.confluence.credentials(),
            Some(true),
        ));
    }
    let mut errors = Vec::new();
    for (name, instance) in instances(cfg)? {
        let plugin = match Approved::from_instance(cfg, &name, instance) {
            Ok(p) => p,
            Err(e) => {
                errors.push(format!("{name}: {e:#}"));
                continue;
            }
        };
        for (slot, spec) in &plugin.manifest.credentials {
            let binding = plugin
                .instance
                .credentials
                .get(slot)
                .cloned()
                .unwrap_or_default();
            let model = plugin.instance.model(slot, &binding);
            targets.push(Target::new(
                &format!("{name}.{slot}"),
                &model,
                Some(spec.required),
            ));
        }
    }
    if json {
        println!("{}", json!({"credentials":targets, "errors":errors}));
        return Ok(());
    }
    for t in targets {
        let requirement = match t.required {
            Some(true) => "  required",
            Some(false) => "  optional",
            None => "",
        };
        let action = match t.source {
            _ if t.settable => "credential set",
            "env" => "set in environment",
            "keyring" => "check endpoint and OS support",
            _ => "configure a keyring or environment binding",
        };
        println!("  {}  {}{requirement}  {action}", t.target, t.source);
    }
    for error in errors {
        eprintln!("Warning: {error}");
    }
    Ok(())
}
