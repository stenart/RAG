//! A single editable layer in a snapshot of the active TOML stack.
//! Never trust a project, read credentials, or open paths supplied by TOML.
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use rust_rag::{Config, discovery};
use toml_edit::{DocumentMut, Item, Table, Value};

#[derive(PartialEq)]
pub(super) struct Layer {
    pub selected: PathBuf,
    pub file: PathBuf,
    pub raw: String,
}

fn read(explicit: Option<&Path>) -> Result<Vec<Layer>> {
    let selection = discovery::select(explicit)?
        .context("No active configuration. Create one with Init before editing.")?;
    selection
        .paths()?
        .into_iter()
        .map(|selected| {
            let file = selected.canonicalize()?;
            let raw = fs::read_to_string(&file).context("Cannot read configuration as UTF-8")?;
            Ok(Layer {
                selected,
                file,
                raw,
            })
        })
        .collect()
}

pub(super) struct Stack {
    explicit: Option<PathBuf>,
    pub files: Vec<Layer>,
    pub active: usize,
}

impl Stack {
    pub fn open(explicit: Option<&Path>) -> Result<Self> {
        let files = read(explicit)?;
        Ok(Self {
            active: files.len() - 1,
            files,
            explicit: explicit.map(Path::to_owned),
        })
    }

    pub fn current(&self) -> &Layer {
        &self.files[self.active]
    }

    pub fn inputs(&self, draft: &str) -> Vec<(PathBuf, String)> {
        self.files
            .iter()
            .enumerate()
            .map(|(i, layer)| {
                let text = if i == self.active { draft } else { &layer.raw };
                (layer.file.clone(), text.to_owned())
            })
            .collect()
    }

    pub fn save(&mut self, draft: &str) -> Result<()> {
        Config::validate_layers(&self.inputs(draft))?;
        let layer = self.current();
        let path = &layer.file;
        ensure!(
            layer.selected.symlink_metadata()?.is_file(),
            "The selected file is a symlink. Edit its target explicitly."
        );
        let permissions = path.metadata()?.permissions();
        ensure!(!permissions.readonly(), "The selected file is read-only");
        let mut pending =
            tempfile::NamedTempFile::new_in(path.parent().context("Missing parent")?)?;
        pending.write_all(draft.as_bytes())?;
        pending.as_file().set_permissions(permissions)?;
        pending.as_file().sync_all()?;
        // A newly discovered project, a retargeted path or changes to inherited
        // settings can all invalidate the preview, even if this file is intact.
        ensure!(
            read(self.explicit.as_deref())? == self.files,
            "Configuration changed on disk. Reopen the editor before saving."
        );
        pending
            .persist(path)
            .context("Could not replace the configuration")?;
        self.files[self.active].raw = draft.to_owned();
        Ok(())
    }
}

/// Edit only the specified key. Preserve key spelling, whitespace and comments
/// around existing values, including dotted keys and inline tables.
pub(super) fn set(text: &str, path: &str, value: Option<&str>) -> Result<String> {
    let mut doc = text
        .parse::<DocumentMut>()
        .map_err(|_| anyhow::anyhow!("Repair the syntax in the TOML editor first (F4)."))?;
    let mut table = doc.as_table_mut() as &mut dyn toml_edit::TableLike;
    let mut parts = path.split('.').peekable();
    while let Some(key) = parts.next() {
        if parts.peek().is_none() {
            match value {
                None => {
                    table.remove(key);
                }
                Some(input) => {
                    let mut literal = input.trim().parse::<Value>().map_err(|_| {
                        anyhow::anyhow!("Use one TOML value. Quote strings and paths.")
                    })?;
                    if let Some(item) = table.get_mut(key) {
                        let old = item
                            .as_value_mut()
                            .context("Use F4 to edit a full section with its comments.")?;
                        *literal.decor_mut() = old.decor().clone();
                        *old = literal;
                    } else {
                        table.insert(key, Item::Value(literal));
                    }
                }
            }
            break;
        }
        if !table.contains_key(key) {
            if value.is_none() {
                return Ok(text.to_owned());
            }
            let mut section = Table::new();
            section.set_implicit(true);
            table.insert(key, Item::Table(section));
        }
        table = table
            .get_mut(key)
            .and_then(Item::as_table_like_mut)
            .context("Use F4 to fix the containing section.")?;
    }
    Ok(doc.to_string())
}
