//! Shared input for a TOML literal, a name or the entire document.
//! The cursor is always a byte offset at a UTF-8 character boundary.
use super::super::view::clean;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{Frame, layout::Rect, widgets::Paragraph};
use unicode_width::UnicodeWidthStr;

#[derive(Default)]
pub(super) struct Buffer {
    pub text: String,
    cursor: usize,
}

impl Buffer {
    pub fn document(text: &str) -> Self {
        Self {
            cursor: 0,
            text: text.replace("\r\n", "\n"),
        }
    }

    pub fn new(text: &str) -> Self {
        let text = text.replace("\r\n", "\n");
        Self {
            cursor: text.len(),
            text,
        }
    }

    pub fn insert(&mut self, input: &str) {
        let mut input = input.replace("\r\n", "\n");
        input.retain(|c| !c.is_control() || matches!(c, '\n' | '\t'));
        self.text.insert_str(self.cursor, &input);
        self.cursor += input.len();
    }

    fn home(&self) -> usize {
        self.text[..self.cursor].rfind('\n').map_or(0, |i| i + 1)
    }

    fn end(&self) -> usize {
        self.cursor
            + self.text[self.cursor..]
                .find('\n')
                .unwrap_or(self.text.len() - self.cursor)
    }

    fn vertical(&mut self, up: bool) {
        let col = self.text[self.home()..self.cursor].chars().count();
        let start = if up {
            let Some(prev) = self.home().checked_sub(1) else {
                return;
            };
            self.cursor = prev;
            self.home()
        } else {
            let end = self.end();
            if end == self.text.len() {
                return;
            }
            end + 1
        };
        let row = self.text[start..].split('\n').next().unwrap_or_default();
        self.cursor = start + row.char_indices().nth(col).map_or(row.len(), |(i, _)| i);
    }

    pub fn key(&mut self, key: KeyEvent) {
        use KeyCode::*;
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let before = self.text.floor_char_boundary(self.cursor.saturating_sub(1));
        let after = self.text.ceil_char_boundary(self.cursor + 1);
        match key.code {
            Char('u') if ctrl => {
                let start = self.home();
                self.text.replace_range(start..self.end(), "");
                self.cursor = start;
            }
            Char(c) if !ctrl && !c.is_control() => {
                self.text.insert(self.cursor, c);
                self.cursor += c.len_utf8();
            }
            Tab => self.insert("    "),
            Enter => self.insert("\n"),
            Home => self.cursor = if ctrl { 0 } else { self.home() },
            End => self.cursor = if ctrl { self.text.len() } else { self.end() },
            Left => self.cursor = before,
            Right => self.cursor = after,
            Backspace => {
                self.text.replace_range(before..self.cursor, "");
                self.cursor = before;
            }
            Delete => self.text.replace_range(self.cursor..after, ""),
            Up | Down => self.vertical(key.code == Up),
            PageUp | PageDown => {
                for _ in 0..10 {
                    self.vertical(key.code == PageUp);
                }
            }
            _ => {}
        }
    }

    pub fn draw(&self, frame: &mut Frame<'_>, area: Rect) {
        let line = self.text[..self.cursor]
            .bytes()
            .filter(|&b| b == b'\n')
            .count();
        let column = clean(&self.text[self.home()..self.cursor].replace('\t', "    ")).width();
        let x = column.min(usize::from(area.width.saturating_sub(1)));
        let y = line.min(usize::from(area.height / 2));
        let visible = self
            .text
            .split('\n')
            .skip(line - y)
            .take(area.height.into())
            .map(|s| clean(&s.replace('\t', "    ")))
            .collect::<Vec<_>>()
            .join("\n");
        frame.render_widget(
            Paragraph::new(visible).scroll((0, (column - x).try_into().unwrap_or(u16::MAX))),
            area,
        );
        frame.set_cursor_position((area.x + x as u16, area.y + y as u16));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cursor_skips_multibyte_chars_and_pasted_controls() {
        let mut input = Buffer::new("東☕\nabc");
        for key in [KeyCode::Up, KeyCode::Left, KeyCode::Backspace] {
            input.key(KeyEvent::from(key));
        }
        input.insert("é\u{1b}");
        assert_eq!(input.text, "é☕\nabc");
        input.key(KeyEvent::from(KeyCode::Down));
        input.key(KeyEvent::from(KeyCode::Delete));
        assert_eq!(input.text, "é☕\nac");
    }
}
