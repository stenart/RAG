//! Forms follow the actual clap tree, including new command options. There is
//! no shell between a field and its argument, even on Windows.
use super::{Cli, job::Request};
use anyhow::{Result, ensure};
use clap::{Command, CommandFactory};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use zeroize::Zeroizing;

pub const GROUPS: [&str; 7] = [
    "Overview",
    "Questions",
    "Indexing",
    "Plugins",
    "Credentials",
    "Configuration",
    "Tools",
];
pub const EDIT: &str = "Edit configuration";
pub const OPTIONS: &str = "Session options";

pub fn group(name: &str) -> usize {
    match name.split_ascii_whitespace().next().unwrap_or_default() {
        "status" | "doctor" | "config-path" => 0,
        "ask" | "search" | "context" | "fit" => 1,
        "index" | "snapshot" | "watch" => 2,
        "plugins" => 3,
        "credential" => 4,
        "trust" | "config" | "init" | "Edit" | "Session" => 5,
        _ => 6,
    }
}

#[derive(Clone)]
enum Kind {
    Toggle,
    Choice(Vec<String>),
    Value,
    Positional,
    Input,
    Secret,
}

#[derive(Clone)]
pub struct Field {
    pub name: String,
    pub help: String,
    pub required: bool,
    kind: Kind,
    value: Zeroizing<String>,
    cursor: usize,
}

impl Field {
    fn new(name: &str, help: &str, kind: Kind, required: bool) -> Self {
        Self {
            name: name.into(),
            help: help.into(),
            kind,
            value: Zeroizing::default(),
            required,
            cursor: 0,
        }
    }

    fn set(&mut self, value: &str) {
        self.value = Zeroizing::new(value.to_owned());
        self.cursor = self.value.len();
    }

    pub fn display(&self) -> String {
        match self.kind {
            Kind::Secret if !self.value.is_empty() => "••••••••  (hidden)".into(),
            Kind::Toggle if self.value.is_empty() => "[ ] off".into(),
            Kind::Toggle => "[x] on".into(),
            Kind::Choice(_) if self.value.is_empty() => "‹ default ›".into(),
            Kind::Choice(_) => format!("‹ {} ›", *self.value),
            _ if self.value.is_empty() && self.required => "required".into(),
            _ if self.value.is_empty() => "default".into(),
            _ => self.value.replace(['\r', '\n'], " ↵ "),
        }
    }

    /// Keep the caret in view for long questions and paths.
    pub fn editing(&self, width: usize) -> Option<String> {
        use unicode_width::UnicodeWidthChar;
        if !matches!(self.kind, Kind::Value | Kind::Positional | Kind::Input) {
            return None;
        }
        let mut start = self.cursor;
        let mut remaining = width.saturating_sub(2);
        for c in self.value[..self.cursor].chars().rev() {
            let w = if c == '\n' { 3 } else { c.width().unwrap_or(1) };
            if w > remaining {
                break;
            }
            start -= c.len_utf8();
            remaining -= w;
        }
        let prefix = if start > 0 { "…" } else { "" };
        Some(
            format!(
                "{prefix}{}▏{}",
                &self.value[start..self.cursor],
                &self.value[self.cursor..]
            )
            .replace('\n', " ↵ "),
        )
    }

    pub fn paste(&mut self, text: &str) {
        if matches!(self.kind, Kind::Toggle | Kind::Choice(_)) {
            return;
        }
        let text = text.trim_end_matches(['\r', '\n']);
        self.value.insert_str(self.cursor, text);
        self.cursor += text.len();
    }

    fn handle(&mut self, key: KeyEvent, suggestions: &[String]) {
        use KeyCode::*;
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        if control && key.code == Char('u') {
            self.set("");
            return;
        }
        if matches!(self.kind, Kind::Toggle) {
            if matches!(key.code, Char(' ') | Right | Left) {
                self.set(if self.value.is_empty() { "on" } else { "" });
            }
            return;
        }
        let choices = match &self.kind {
            Kind::Choice(values) => Some(values.as_slice()),
            _ if !suggestions.is_empty() => Some(suggestions),
            _ => None,
        };
        if let Some(values) = choices {
            if matches!(key.code, Right | Left)
                || (key.code == Char(' ') && matches!(self.kind, Kind::Choice(_)))
            {
                let current = values.iter().position(|v| v == &*self.value);
                let next = match (current, key.code) {
                    (None, Left) => values.len() - 1,
                    (None, _) => 0,
                    (Some(i), Left) => (i + values.len() - 1) % values.len(),
                    (Some(i), _) => (i + 1) % values.len(),
                };
                self.set(&values[next].clone());
                return;
            }
            if matches!(self.kind, Kind::Choice(_)) {
                return;
            }
        }
        let previous = self.value[..self.cursor]
            .char_indices()
            .next_back()
            .map(|(i, _)| i)
            .unwrap_or_default();
        match key.code {
            Home => self.cursor = 0,
            End => self.cursor = self.value.len(),
            Left => self.cursor = previous,
            Right => {
                self.cursor += self.value[self.cursor..]
                    .chars()
                    .next()
                    .map_or(0, char::len_utf8)
            }
            Backspace if self.cursor > 0 => {
                self.value.remove(previous);
                self.cursor = previous;
            }
            Delete if self.cursor < self.value.len() => {
                self.value.remove(self.cursor);
            }
            Char('j') if control && self.name == "root" => {
                self.value.insert(self.cursor, '\n');
                self.cursor += 1;
            }
            Char(c) if !control && !c.is_control() => {
                self.value.insert(self.cursor, c);
                self.cursor += c.len_utf8();
            }
            _ => {}
        }
    }
}

#[derive(Clone)]
pub struct Form {
    pub name: String,
    pub help: String,
    pub fields: Vec<Field>,
    pub focus: usize,
}

impl Form {
    fn new(name: &str, help: &str) -> Self {
        Self {
            name: name.into(),
            help: help.into(),
            fields: Vec::new(),
            focus: 0,
        }
    }

    fn from_command(command: &Command, name: &str) -> Self {
        let about = command
            .get_about()
            .map(ToString::to_string)
            .unwrap_or_else(|| match name {
                "plugins inspect" => "Inspect code, permissions and credential bindings.".into(),
                "plugins approve" => {
                    "Review an instance and approve its exact code and scope.".into()
                }
                "plugins revoke" => "Revoke permission for a plugin instance.".into(),
                _ => name.into(),
            });
        let mut form = Self::new(name, &about);
        let global = name == OPTIONS;
        for arg in command.get_arguments() {
            if arg.is_global_set() != global || arg.is_hide_set() {
                continue;
            }
            let id = arg.get_long().unwrap_or_else(|| arg.get_id().as_str());
            if matches!(id, "help" | "version" | "json" | "stdin" | "review-digest") {
                continue;
            }
            let kind = if !arg.get_action().takes_values() {
                Kind::Toggle
            } else if arg.is_positional() {
                Kind::Positional
            } else if arg.get_possible_values().is_empty() {
                Kind::Value
            } else {
                let mut values = vec![String::new()];
                values.extend(
                    arg.get_possible_values()
                        .iter()
                        .map(|v| v.get_name().to_owned()),
                );
                Kind::Choice(values)
            };
            let help = match id {
                "query" => "Type or paste a question. Quotes are unnecessary.".into(),
                "name" => "Enter an instance name or use ← → to pick one from plugins list.".into(),
                "model" => {
                    "Enter a credential target or use ← → to pick one from credential list.".into()
                }
                "root" => {
                    "Override paths.roots. Paste one path per line or press Ctrl+J between paths."
                        .into()
                }
                "config" => {
                    "Pin a file. Explicit paths bypass project trust unless require-trust is on."
                        .into()
                }
                _ => arg.get_help().map(ToString::to_string).unwrap_or_default(),
            };
            let mut field = Field::new(id, &help, kind, arg.is_required_set());
            if id == "progress" {
                field.set("json");
            }
            form.fields.push(field);
        }
        form.fields.sort_by_key(|f| !f.required);
        match name {
            "credential set" => form.fields.push(Field::new(
                "secret",
                "Type or paste the key here. Sent only to the OS key store via a private pipe.",
                Kind::Secret,
                true,
            )),
            "context" => form.fields.push(Field::new(
                "question",
                "Type or paste the question for OpenCode.",
                Kind::Input,
                true,
            )),
            "fit" => form.fields.push(Field::new(
                "request",
                "Paste an OpenCode fit request as JSON.",
                Kind::Input,
                true,
            )),
            _ => {}
        }
        form
    }

    pub fn actions() -> Vec<Self> {
        fn visit(parent: &Command, prefix: &str, actions: &mut Vec<Form>) {
            for sub in parent.get_subcommands() {
                if matches!(sub.get_name(), "tui" | "help") || sub.is_hide_set() {
                    continue;
                }
                let name = format!("{prefix}{}", sub.get_name());
                if sub.has_subcommands() {
                    visit(sub, &format!("{name} "), actions);
                } else {
                    actions.push(Form::from_command(sub, &name));
                }
            }
        }
        let mut actions = vec![
            Self::new(
                EDIT,
                "Edit a configuration layer, review changes and save TOML.",
            ),
            Self::new(
                OPTIONS,
                "Override paths, project trust and tracing until you quit.",
            ),
        ];
        let mut root = Cli::command();
        root.build();
        visit(&root, "", &mut actions);
        actions.sort_by_key(|a| match a.name.as_str() {
            "status" | "ask" | "index" => 0,
            _ => 1,
        });
        actions
    }

    pub fn session(cli: &Cli) -> Self {
        let mut form = Self::from_command(&Cli::command(), OPTIONS);
        form.help =
            "Temporary overrides for every action. Blank paths use normal discovery.".into();
        for field in &mut form.fields {
            let path = match field.name.as_str() {
                "config" => cli.config.as_ref(),
                "database" => cli.database.as_ref(),
                "tokenizer" => cli.tokenizer.as_ref(),
                "root" => {
                    field.set(
                        &cli.roots
                            .iter()
                            .map(|p| p.to_string_lossy())
                            .collect::<Vec<_>>()
                            .join("\n"),
                    );
                    None
                }
                "trace" if cli.trace => {
                    field.set("on");
                    None
                }
                "require-trust" if cli.require_trust => {
                    field.set("on");
                    None
                }
                _ => None,
            };
            if let Some(path) = path {
                field.set(&path.to_string_lossy());
            }
        }
        form
    }

    pub fn value(&self, name: &str) -> Option<&str> {
        self.fields
            .iter()
            .find(|f| f.name == name && !f.value.is_empty())
            .map(|f| f.value.as_str())
    }

    pub fn key(&mut self, key: KeyEvent, suggestions: &[String]) {
        use KeyCode::*;
        let count = self.fields.len();
        if count == 0 {
            return;
        }
        match key.code {
            Tab | Down => self.focus = (self.focus + 1) % count,
            BackTab | Up => self.focus = (self.focus + count - 1) % count,
            _ => self.fields[self.focus].handle(key, suggestions),
        }
    }

    pub fn validate(&self) -> Result<()> {
        for field in self.fields.iter().filter(|f| f.required) {
            ensure!(
                !field.value.trim().is_empty(),
                "Enter a value for {}.",
                field.name
            );
        }
        if self.name == "index" && self.value("resume").is_some() {
            ensure!(
                self.value("dry-run").is_none() && self.value("rebuild").is_none(),
                "Choose resume separately from dry-run and rebuild."
            );
        }
        if self.name == "ask" {
            ensure!(
                self.value("verify").is_none() || self.value("no-verify").is_none(),
                "Choose either verify or no-verify."
            );
        }
        if let Some(top_k) = self.value("top-k") {
            ensure!(
                top_k.parse::<usize>().is_ok_and(|n| (1..=50).contains(&n)),
                "Enter a top-k value between 1 and 50."
            );
        }
        Ok(())
    }

    pub fn confirmation(&self) -> Option<&'static str> {
        match self.name.as_str() {
            "trust grant" => Some(
                "Grant project trust? Review all layers in the editor first. Configured files may be sent to model endpoints.",
            ),
            "trust revoke" => Some("Remove the project trust grant?"),
            "credential set" => {
                Some("Save this key in the OS password store, replacing any previous key?")
            }
            "credential delete" => Some("Remove this credential from the OS password store?"),
            "plugins revoke" => Some("Revoke permission for this plugin instance?"),
            "cache clear" => Some("Delete cached embeddings and token counts?"),
            "opencode install" if self.value("replace").is_some() => {
                Some("Replace the installed OpenCode adapter?")
            }
            "index" if self.value("dry-run").is_none() && self.value("resume").is_none() => Some(
                "Start indexing and discard any unfinished checkpoint? Use resume to continue it.",
            ),
            "watch" => Some(
                "Start scheduled updates using the configured roots, plugins and model endpoints?",
            ),
            "config generate"
                if self.value("output").is_some() && self.value("check").is_none() =>
            {
                Some("Write the generated configuration to the chosen path?")
            }
            _ => None,
        }
    }

    pub fn args(&self) -> Vec<String> {
        let mut args = Vec::new();
        let mut positionals = Vec::new();
        for field in &self.fields {
            let value = field.value.as_str();
            match field.kind {
                Kind::Secret => args.push("--stdin".into()),
                Kind::Input => {}
                _ if value.is_empty() => {}
                Kind::Positional => positionals.push(value.to_owned()),
                Kind::Toggle => args.push(format!("--{}", field.name)),
                _ if field.name == "root" => args.extend(
                    value
                        .lines()
                        .filter(|v| !v.is_empty())
                        .map(|v| format!("--root={v}")),
                ),
                _ => args.push(format!("--{}={value}", field.name)),
            }
        }
        if !positionals.is_empty() {
            args.push("--".into());
            args.extend(positionals);
        }
        args
    }

    pub fn request(&mut self) -> Request {
        let mut req = Request::new(&self.name);
        req.args = self.args();
        if let Some(field) = self
            .fields
            .iter_mut()
            .find(|f| matches!(f.kind, Kind::Input | Kind::Secret))
        {
            req.input = Some(std::mem::take(&mut field.value));
            field.cursor = 0;
        }
        req
    }
}
