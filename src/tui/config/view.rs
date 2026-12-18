use ratatui::{
    Frame,
    layout::{
        Constraint::{Length, Min, Percentage},
        Layout, Rect,
    },
    style::{Color::*, Style, Stylize},
    text::Line,
    widgets::{Block, Paragraph, Wrap},
};

use super::{super::view::clean, Editor, Mode};

fn panel(title: &str, focus: bool) -> Block<'_> {
    Block::bordered()
        .title(title.cyan().bold())
        .border_style(Style::new().fg(if focus { Cyan } else { DarkGray }))
}

fn hints(mode: Mode) -> &'static str {
    match mode {
        Mode::Browse => {
            "←→ Section   ↑↓ Field   Enter Edit   Del Inherit   Tab Layer   F4 TOML\nP Provider   I Source   K Credential slot   Ctrl+S Review   Esc Back"
        }
        Mode::Name(_) => {
            "Enter Open section   Ctrl+U Clear   Esc Cancel\nSet a credential reference only. Use Credentials to store a secret."
        }
        Mode::Value => {
            "Enter Apply to draft   Ctrl+U Clear   Esc Cancel\nUse TOML values. Quote strings. Use Credentials to store a secret."
        }
        Mode::Raw => {
            "Ctrl+S Validate and review   F4/Esc Return to form with changes\nCtrl+Home/End Top/bottom   PgUp/PgDn Scroll   Ctrl+U Clear line"
        }
        Mode::Review => {
            "Y Save this file   Esc Continue editing\n↑↓ Lines   ←→ Columns   PgUp/PgDn Page   Home Start"
        }
        Mode::Discard => "Y Discard and close   Esc Keep editing",
    }
}

impl Editor {
    pub(crate) fn draw(&self, frame: &mut Frame<'_>, area: Rect) {
        if area.width < 70 || area.height < 20 {
            frame.render_widget(
                Paragraph::new("Resize to 70 × 20 or larger.").yellow(),
                area,
            );
            return;
        }
        let [title, path, body, status, help] =
            Layout::vertical([Length(1), Length(2), Min(10), Length(2), Length(2)]).areas(area);
        let dirty = self.dirty()
            || self.mode == Mode::Raw && self.input.text != self.draft.replace("\r\n", "\n");
        frame.render_widget(
            Line::from(vec![
                " Configuration  ".bold().cyan(),
                format!(
                    "Layer {} / {}",
                    self.stack.active + 1,
                    self.stack.files.len()
                )
                .into(),
                if dirty {
                    "    ● Unsaved".light_yellow()
                } else {
                    "".into()
                },
            ]),
            title,
        );
        frame.render_widget(
            Paragraph::new(clean(&self.stack.current().selected.to_string_lossy()))
                .wrap(Wrap::default()),
            path,
        );
        match self.mode {
            Mode::Raw => {
                let block = panel(" TOML · draft ", true);
                let inside = block.inner(body);
                frame.render_widget(block, body);
                self.input.draw(frame, inside);
            }
            Mode::Review => {
                let block = panel(" Review changes · only Y writes to disk ", true);
                let visible = self
                    .diff
                    .iter()
                    .skip(self.scroll.0)
                    .take(usize::from(body.height))
                    .map(|s| match s.chars().next() {
                        Some('+') => Line::from(s.as_str()).light_green(),
                        Some('-') => Line::from(s.as_str()).light_red(),
                        Some('@') => Line::from(s.as_str()).cyan(),
                        _ => Line::from(s.as_str()),
                    })
                    .collect::<Vec<_>>();
                frame.render_widget(
                    Paragraph::new(visible)
                        .block(block)
                        .scroll((0, self.scroll.1)),
                    body,
                );
            }
            Mode::Discard => frame.render_widget(
                Paragraph::new("Discard all unsaved edits to this file?")
                    .light_yellow()
                    .block(panel(" Unsaved changes ", true)),
                body,
            ),
            Mode::Browse => self.form(frame, body),
            Mode::Value | Mode::Name(_) => {
                let [form, entry] = Layout::vertical([Min(5), Length(4)]).areas(body);
                self.form(frame, form);
                let prompt = match self.mode {
                    Mode::Name(kind) => format!(" New {kind} name "),
                    _ => format!(" {} · TOML value ", self.row().path),
                };
                let block = panel(&prompt, true);
                let inside = block.inner(entry);
                frame.render_widget(block, entry);
                self.input.draw(frame, inside);
            }
        }
        let color = if self.error { LightRed } else { LightGreen };
        frame.render_widget(
            Paragraph::new(clean(&self.notice))
                .fg(color)
                .wrap(Wrap::default()),
            status,
        );
        frame.render_widget(Paragraph::new(hints(self.mode)).cyan(), help);
    }

    fn form(&self, frame: &mut Frame<'_>, area: Rect) {
        let [left, right] = Layout::horizontal([Percentage(40), Min(1)]).areas(area);
        let row = self.row();
        let start = self.rows[..self.selected].partition_point(|r| r.group < row.group);
        let group = self.rows[start..]
            .iter()
            .take_while(|r| r.group == row.group)
            .count();
        let height = usize::from(left.height.saturating_sub(2));
        let current = self.selected - start;
        let offset = current
            .saturating_sub(height / 2)
            .min(group.saturating_sub(height));
        let lines = self.rows[start + offset..start + group]
            .iter()
            .take(height)
            .enumerate()
            .map(|(i, r)| {
                let label = r
                    .path
                    .strip_prefix(&row.group)
                    .unwrap_or(&r.path)
                    .trim_start_matches('.');
                let mark = if r.local.is_some() { "●" } else { " " };
                let line = Line::from(format!("{mark} {label}"));
                if i + offset == current {
                    line.black().on_cyan().bold()
                } else {
                    line
                }
            })
            .collect::<Vec<_>>();
        let heading = format!(" {} · {}/{} ", row.group, current + 1, group);
        frame.render_widget(
            Paragraph::new(lines).block(panel(&heading, self.mode == Mode::Browse)),
            left,
        );
        let fallback = if row.default.is_empty() {
            "unset"
        } else {
            &row.default
        };
        let value = if row.effective.is_empty() {
            "unset"
        } else {
            &row.effective
        };
        let info = vec![
            Line::from(vec!["Effective  ".cyan(), clean(value).bold()]),
            Line::from(vec!["From  ".cyan(), clean(&row.origin).into()]),
            Line::from(vec![
                "This layer  ".cyan(),
                clean(row.local.as_deref().unwrap_or("inherit")).light_yellow(),
            ]),
            Line::from(vec!["Default  ".cyan(), fallback.into()]),
            Line::default(),
            Line::from(row.help),
        ];
        frame.render_widget(
            Paragraph::new(info)
                .wrap(Wrap::default())
                .block(panel(" Field details ", false)),
            right,
        );
    }
}
