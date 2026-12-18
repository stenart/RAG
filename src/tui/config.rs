//! Edit one layer at a time. All changes remain in memory until a validated
//! diff is explicitly accepted. The editor never runs a configured command.
mod fields;
mod file;
#[cfg(test)]
mod tests;
mod text;
mod view;

use std::path::Path;

use anyhow::{Result, ensure};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use rust_rag::Config;
use similar::TextDiff;

use fields::Row;
use file::Stack;
use text::Buffer;

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Browse,
    Value,
    Name(&'static str),
    Raw,
    Review,
    Discard,
}

pub(super) struct Editor {
    stack: Stack,
    draft: String,
    rows: Vec<Row>,
    selected: usize,
    mode: Mode,
    input: Buffer,
    diff: Vec<String>,
    scroll: (usize, u16),
    notice: String,
    error: bool,
}

impl Editor {
    pub(super) fn open(explicit: Option<&Path>) -> Result<Self> {
        let stack = Stack::open(explicit)?;
        let mut editor = Self {
            draft: stack.current().raw.clone(),
            stack,
            rows: Vec::new(),
            selected: 0,
            mode: Mode::Browse,
            input: Buffer::default(),
            diff: Vec::new(),
            scroll: (0, 0),
            notice: String::new(),
            error: false,
        };
        editor.refresh(None);
        Ok(editor)
    }

    fn refresh(&mut self, added: Option<&str>) {
        let (rows, error) = fields::rows(&self.stack.inputs(&self.draft), self.stack.active, added);
        let target = added.or_else(|| self.rows.get(self.selected).map(|row| row.path.as_str()));
        self.selected = target
            .and_then(|path| {
                rows.iter().position(|row| {
                    row.path == path
                        || row
                            .path
                            .strip_prefix(path)
                            .is_some_and(|rest| rest.starts_with('.'))
                })
            })
            .unwrap_or(0);
        self.rows = rows;
        self.error = error.is_some();
        self.notice = error.unwrap_or_default();
    }

    fn row(&self) -> &Row {
        &self.rows[self.selected]
    }

    fn dirty(&self) -> bool {
        self.draft != self.stack.current().raw
    }

    fn update(&mut self, text: String) {
        let original = &self.stack.current().raw;
        // toml_edit normalizes line endings. Avoid rewriting the entire file
        // just because a Windows user edited a single value.
        self.draft = if original.contains("\r\n") {
            text.replace("\r\n", "\n").replace('\n', "\r\n")
        } else {
            text
        };
        self.mode = Mode::Browse;
        self.refresh(None);
    }

    fn review(&mut self) -> Result<()> {
        if self.mode == Mode::Raw {
            self.update(self.input.text.clone());
            self.mode = Mode::Raw;
        }
        let inputs = self.stack.inputs(&self.draft);
        Config::validate_layers(&inputs)?;
        if !self.dirty() {
            self.notice = "Configuration is valid. No changes to save.".into();
            self.error = false;
            return Ok(());
        }
        self.diff = TextDiff::from_lines(&self.stack.current().raw, &self.draft)
            .unified_diff()
            .context_radius(2)
            .to_string()
            .lines()
            .map(|line| super::view::clean(&line.replace('\t', "    ")))
            .collect();
        self.scroll = (0, 0);
        self.mode = Mode::Review;
        self.error = false;
        self.notice =
            "Validated all active layers. Saving does not grant trust or permissions.".into();
        Ok(())
    }

    fn add(&mut self, kind: &str) -> Result<()> {
        let name = self.input.text.trim();
        ensure!(
            fields::valid_name(name),
            "Use 1–96 ASCII letters, numbers, underscores or hyphens."
        );
        let path = match kind {
            "provider" => format!("providers.{name}"),
            "source" => format!("plugins.{name}"),
            _ => format!("{}.credentials.{name}", self.row().group),
        };
        self.mode = Mode::Browse;
        self.refresh(Some(&path));
        if !self.error {
            self.notice = "Edit a field to add or override it in this layer.".into();
        }
        Ok(())
    }

    fn jump(&mut self, backwards: bool) {
        let group = &self.row().group;
        let section = if backwards {
            self.rows[..self.selected]
                .iter()
                .rfind(|r| r.group != *group)
                .unwrap_or_else(|| self.rows.last().unwrap())
        } else {
            self.rows[self.selected..]
                .iter()
                .find(|r| r.group != *group)
                .unwrap_or(&self.rows[0])
        };
        self.selected = self
            .rows
            .iter()
            .position(|r| r.group == section.group)
            .unwrap_or(0);
    }

    fn browse(&mut self, key: KeyCode) -> Result<()> {
        use KeyCode::*;
        match key {
            Up => self.selected = self.selected.checked_sub(1).unwrap_or(self.rows.len() - 1),
            Down => self.selected = (self.selected + 1) % self.rows.len(),
            Home => self.selected = 0,
            End => self.selected = self.rows.len() - 1,
            Left | PageUp => self.jump(true),
            Right | PageDown => self.jump(false),
            Tab | BackTab => {
                ensure!(
                    !self.dirty(),
                    "Save or discard this draft before switching layers."
                );
                let n = self.stack.files.len();
                self.stack.active = (self.stack.active + if key == Tab { 1 } else { n - 1 }) % n;
                self.draft = self.stack.current().raw.clone();
                self.refresh(None);
            }
            F(4) => {
                self.mode = Mode::Raw;
                self.input = Buffer::document(&self.draft);
            }
            Enter => {
                let row = self.row();
                self.input = Buffer::new(row.local.as_deref().unwrap_or(&row.effective));
                self.mode = Mode::Value;
            }
            Delete => {
                let draft = file::set(&self.draft, &self.row().path, None)?;
                self.update(draft);
            }
            Char('p' | 'P' | 'i' | 'I' | 'k' | 'K') => {
                let kind = match key {
                    Char('p' | 'P') => "provider",
                    Char('i' | 'I') => "source",
                    _ => {
                        ensure!(
                            self.row().group.starts_with("plugins."),
                            "Choose a plugin source first (I)."
                        );
                        "credential slot"
                    }
                };
                self.input = Buffer::default();
                self.mode = Mode::Name(kind);
            }
            _ => {}
        }
        Ok(())
    }

    fn handle(&mut self, key: KeyEvent) -> Result<bool> {
        use KeyCode::*;
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let back = key.code == Esc || ctrl && key.code == Char('c');
        let confirm = key.kind == crossterm::event::KeyEventKind::Press
            && !key
                .modifiers
                .intersects(KeyModifiers::ALT | KeyModifiers::CONTROL);
        if back {
            match self.mode {
                Mode::Browse if self.dirty() => self.mode = Mode::Discard,
                Mode::Browse => return Ok(true),
                Mode::Raw => self.update(self.input.text.clone()),
                _ => {
                    self.mode = Mode::Browse;
                    self.refresh(None);
                }
            }
        } else if ctrl && key.code == Char('s') && matches!(self.mode, Mode::Browse | Mode::Raw) {
            self.review()?;
        } else {
            match self.mode {
                Mode::Browse => self.browse(key.code)?,
                Mode::Discard => match key.code {
                    Char('y' | 'Y') if confirm => return Ok(true),
                    Char('n' | 'N') => self.mode = Mode::Browse,
                    _ => {}
                },
                Mode::Review => match key.code {
                    Char('y' | 'Y') if confirm => {
                        self.stack.save(&self.draft)?;
                        self.mode = Mode::Browse;
                        self.refresh(None);
                        self.notice =
                            "Saved. Review project trust and plugin permissions before use.".into();
                    }
                    Up | PageUp => {
                        self.scroll.0 =
                            self.scroll
                                .0
                                .saturating_sub(if key.code == Up { 1 } else { 10 })
                    }
                    Down | PageDown => {
                        self.scroll.0 = (self.scroll.0 + if key.code == Down { 1 } else { 10 })
                            .min(self.diff.len().saturating_sub(1))
                    }
                    Left => self.scroll.1 = self.scroll.1.saturating_sub(20),
                    Right => self.scroll.1 = self.scroll.1.saturating_add(20),
                    Home => self.scroll = (0, 0),
                    _ => {}
                },
                Mode::Value if key.code == Enter => {
                    let draft = file::set(&self.draft, &self.row().path, Some(&self.input.text))?;
                    self.update(draft);
                }
                Mode::Name(kind) if key.code == Enter => self.add(kind)?,
                Mode::Raw if key.code == F(4) => self.update(self.input.text.clone()),
                _ => self.input.key(key),
            }
        }
        Ok(false)
    }

    pub(super) fn key(&mut self, key: KeyEvent) -> bool {
        if key.kind == crossterm::event::KeyEventKind::Release {
            return false;
        }
        self.handle(key).unwrap_or_else(|e| {
            self.notice = format!("{e:#}");
            self.error = true;
            false
        })
    }

    pub(super) fn paste(&mut self, text: &str) {
        if matches!(self.mode, Mode::Value | Mode::Name(_) | Mode::Raw) {
            self.input.insert(text);
        }
    }
}
