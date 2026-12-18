//! Interactive CLI front end. Only a terminal opens this interface. Child
//! processes reuse the non-interactive CLI for every operational command.
mod config;
mod form;
mod job;
mod view;

use super::Cli;
use anyhow::{Result, ensure};
use crossterm::{
    cursor::Show,
    event::{
        self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyCode, KeyEvent, KeyEventKind,
        KeyModifiers,
    },
    execute,
    terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode},
};
use form::{EDIT, Form, GROUPS, OPTIONS, group};
use job::{Job, Output, Request};
use ratatui::{Terminal, backend::CrosstermBackend};
use serde_json::Value;
use std::{
    io::{self, IsTerminal},
    path::Path,
    time::Duration,
};

struct Restore;
impl Drop for Restore {
    fn drop(&mut self) {
        let _ = execute!(
            io::stdout(),
            DisableBracketedPaste,
            LeaveAlternateScreen,
            Show
        );
        let _ = disable_raw_mode();
    }
}

pub fn run(cli: &Cli) -> Result<()> {
    ensure!(
        io::stdin().is_terminal() && io::stdout().is_terminal(),
        "the TUI requires an interactive terminal"
    );
    let mut app = App::new(cli);
    enable_raw_mode()?;
    let _restore = Restore;
    execute!(io::stdout(), EnterAlternateScreen, EnableBracketedPaste)?;
    let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
    app.refresh();
    loop {
        app.tick();
        terminal.draw(|frame| view::draw(frame, &mut app))?;
        if app.busy() && !event::poll(Duration::from_millis(80))? {
            continue;
        }
        match event::read()? {
            Event::Key(key) if key.kind != KeyEventKind::Release => {
                if app.key(key) {
                    break;
                }
            }
            Event::Paste(text) if app.page > 0 => {
                let text = zeroize::Zeroizing::new(text);
                match &mut app.screen {
                    Screen::Form(form) => {
                        if let Some(field) = form.fields.get_mut(form.focus) {
                            field.paste(&text);
                        }
                    }
                    Screen::Editor(editor) => editor.paste(&text),
                    _ => {}
                }
            }
            _ => {}
        }
    }
    Ok(())
}

#[derive(Default)]
struct Dashboard {
    job: Option<Job>,
    path: String,
    status: Value,
    issue: String,
    plugins: Vec<String>,
    credentials: Vec<String>,
    pending: usize,
}

impl Dashboard {
    fn suggestions(&self, field: &str) -> &[String] {
        match field {
            "name" => &self.plugins,
            "model" => &self.credentials,
            _ => &[],
        }
    }

    fn update(&mut self, job: &Job, success: bool) -> Option<&'static str> {
        let data = &job.output.data;
        if !success && matches!(job.name.as_str(), "config-path" | "status") {
            self.issue = job
                .output
                .log
                .iter()
                .find(|line| !line.starts_with('{'))
                .cloned()
                .unwrap_or_else(|| "Unable to load the project. Open doctor for details.".into());
        }
        match job.name.as_str() {
            "config-path" => {
                self.path = data["config"].as_str().unwrap_or_default().into();
                Some("status")
            }
            "status" => {
                self.status = data.clone();
                Some("plugins list")
            }
            "plugins list" => {
                for plugin in data["plugins"].as_array().into_iter().flatten() {
                    if let Some(name) = plugin["name"].as_str() {
                        self.plugins.push(name.to_owned());
                        self.pending +=
                            usize::from(plugin["enabled"] == true && plugin["approved"] == false);
                    }
                }
                Some("credential list")
            }
            "credential list" => {
                self.credentials = data["credentials"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|t| t["settable"] == true)
                    .filter_map(|t| t["target"].as_str().map(str::to_owned))
                    .collect();
                None
            }
            _ => None,
        }
    }
}

struct Report {
    name: String,
    success: bool,
    output: Output,
    review: bool,
    raw: bool,
    scroll: usize,
    bottom: bool,
}

enum Screen {
    Menu,
    Form(Form),
    Confirm(Form),
    Running(Job, bool),
    Report(Report),
    Editor(Box<config::Editor>),
}

struct App {
    actions: Vec<Form>,
    session: Form,
    dashboard: Dashboard,
    screen: Screen,
    section: usize,
    selected: usize,
    notice: String,
    page: usize,
}

impl App {
    fn new(cli: &Cli) -> Self {
        Self {
            actions: Form::actions(),
            session: Form::session(cli),
            dashboard: Dashboard::default(),
            screen: Screen::Menu,
            section: 0,
            selected: 0,
            notice: String::new(),
            page: 10,
        }
    }

    fn busy(&self) -> bool {
        matches!(self.screen, Screen::Running(..)) || self.dashboard.job.is_some()
    }

    fn refresh(&mut self) {
        self.dashboard = Dashboard::default();
        self.background("config-path");
    }

    fn background(&mut self, name: &str) {
        match Job::start(Request::new(name), &self.session.args()) {
            Ok(job) => self.dashboard.job = Some(job),
            Err(error) => self.dashboard.issue = format!("{error:#}"),
        }
    }

    fn tick(&mut self) {
        if let Some(job) = &mut self.dashboard.job {
            match job.poll() {
                Ok(Some(success)) => {
                    let job = self.dashboard.job.take().unwrap();
                    if let Some(next) = self.dashboard.update(&job, success) {
                        self.background(next);
                    }
                }
                Ok(None) => {}
                Err(error) => {
                    self.dashboard.job = None;
                    self.dashboard.issue = format!("{error:#}");
                }
            }
        }
        if let Screen::Running(job, reviewing) = &mut self.screen {
            let success = match job.poll() {
                Ok(None) => return,
                Ok(Some(success)) => success,
                Err(error) => {
                    job.output.log.push_back(format!("{error:#}"));
                    false
                }
            };
            let review = *reviewing && success;
            self.screen = Screen::Report(Report {
                name: job.name.clone(),
                output: std::mem::take(&mut job.output),
                success,
                review,
                raw: false,
                scroll: 0,
                bottom: false,
            });
        }
    }

    fn menu(&self) -> Vec<&Form> {
        self.actions
            .iter()
            .filter(|a| group(&a.name) == self.section)
            .collect()
    }

    fn open_editor(&mut self) {
        match config::Editor::open(self.session.value("config").map(Path::new)) {
            Ok(editor) => self.screen = Screen::Editor(Box::new(editor)),
            Err(error) => self.notice = format!("{error:#}"),
        }
    }

    fn open(&mut self, form: Form) {
        match form.name.as_str() {
            EDIT => self.open_editor(),
            OPTIONS => self.screen = Screen::Form(self.session.clone()),
            _ if !form.fields.is_empty() => self.screen = Screen::Form(form),
            _ => self.submit(form, false),
        }
    }

    fn submit(&mut self, mut form: Form, confirmed: bool) {
        if let Err(error) = form.validate() {
            form.focus = form
                .fields
                .iter()
                .position(|f| f.required && form.value(&f.name).is_none())
                .unwrap_or(form.focus);
            self.notice = error.to_string();
            self.screen = Screen::Form(form);
        } else if form.name == OPTIONS {
            self.session = form;
            self.refresh();
        } else if !confirmed && form.confirmation().is_some() {
            self.screen = Screen::Confirm(form);
        } else {
            let mut req = form.request();
            let review = req.name == "plugins approve";
            if review {
                req.name = "plugins inspect".into();
            }
            self.start(req, review);
        }
    }

    fn start(&mut self, req: Request, review: bool) {
        match Job::start(req, &self.session.args()) {
            Ok(job) => self.screen = Screen::Running(job, review),
            Err(error) => self.notice = format!("{error:#}"),
        }
    }

    fn menu_key(&mut self, key: KeyCode) -> bool {
        use KeyCode::*;
        let n = GROUPS.len();
        let count = self.menu().len();
        let section = match key {
            Right | Tab => (self.section + 1) % n,
            Left | BackTab => (self.section + n - 1) % n,
            Char(c @ '1'..='7') => (c as usize) - ('1' as usize),
            Esc | Char('q') => return true,
            _ => {
                match key {
                    Down => self.selected = (self.selected + 1) % count,
                    Up => self.selected = (self.selected + count - 1) % count,
                    Home => self.selected = 0,
                    End => self.selected = count - 1,
                    Enter => self.open(self.menu()[self.selected].clone()),
                    Char('e') => self.open_editor(),
                    Char('o') => self.screen = Screen::Form(self.session.clone()),
                    Char('r') => self.refresh(),
                    _ => {}
                }
                return false;
            }
        };
        self.section = section;
        self.selected = 0;
        false
    }

    fn key(&mut self, key: KeyEvent) -> bool {
        use KeyCode::*;
        if self.page == 0
            && key.code != Esc
            && !(key.modifiers.contains(KeyModifiers::CONTROL) && key.code == Char('c'))
            && !(matches!(self.screen, Screen::Menu) && key.code == Char('q'))
        {
            return false;
        }
        self.notice.clear();
        if let Screen::Editor(editor) = &mut self.screen {
            if editor.key(key) {
                self.screen = Screen::Menu;
                self.refresh();
            }
            return false;
        }
        let ctrl_c = key.modifiers.contains(KeyModifiers::CONTROL) && key.code == Char('c');
        if ctrl_c && matches!(self.screen, Screen::Menu) {
            return true;
        }
        if ctrl_c || (key.code == Esc && !matches!(self.screen, Screen::Menu)) {
            let refresh = matches!(self.screen, Screen::Running(..) | Screen::Report(_));
            if matches!(self.screen, Screen::Running(..)) {
                self.notice = "Command stopped. Check status for saved progress.".into();
            }
            self.screen = Screen::Menu;
            if refresh {
                self.refresh();
            }
            return false;
        }
        let yes = key.kind == KeyEventKind::Press
            && matches!(key.code, Char('y' | 'Y'))
            && !key
                .modifiers
                .intersects(KeyModifiers::ALT | KeyModifiers::CONTROL);
        match &mut self.screen {
            Screen::Menu => return self.menu_key(key.code),
            Screen::Form(form) if key.code != Enter => {
                if let Some(field) = form.fields.get(form.focus) {
                    form.key(key, self.dashboard.suggestions(&field.name));
                }
            }
            Screen::Form(_) | Screen::Confirm(_) => {
                if matches!(self.screen, Screen::Confirm(_))
                    && !yes
                    && !matches!(key.code, Char('n' | 'N') | Enter)
                {
                    return false;
                }
                match std::mem::replace(&mut self.screen, Screen::Menu) {
                    Screen::Form(form) => self.submit(form, false),
                    Screen::Confirm(form) if yes => self.submit(form, true),
                    _ => {}
                }
            }
            Screen::Report(report) => match key.code {
                Up => report.scroll = report.scroll.saturating_sub(1),
                Down => report.scroll = report.scroll.saturating_add(1),
                PageUp => report.scroll = report.scroll.saturating_sub(self.page),
                PageDown => report.scroll = report.scroll.saturating_add(self.page),
                Home => report.scroll = 0,
                End => report.scroll = usize::MAX,
                Char('j') => {
                    report.raw = !report.raw;
                    report.scroll = 0;
                }
                Char('n' | 'N') | Enter | Char('q') => {
                    self.screen = Screen::Menu;
                    self.refresh();
                }
                _ if report.review && yes && report.bottom && !report.raw => {
                    match Request::approved(&report.output.data) {
                        Ok(req) => self.start(req, false),
                        Err(error) => self.notice = format!("{error:#}"),
                    }
                }
                _ => {}
            },
            _ => {}
        }
        false
    }
}

#[cfg(test)]
mod tests;
