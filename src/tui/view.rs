//! Keep all paths, remote content and diagnostics as inert display text.
use super::{App, Dashboard, Form, GROUPS, Report, Screen, job::Job};
use ratatui::{
    Frame,
    layout::{
        Constraint::{Length, Min},
        Layout, Rect,
    },
    style::{
        Color::{self, *},
        Style, Stylize,
    },
    text::Line,
    widgets::{Block, Gauge, List, ListState, Paragraph, Wrap},
};
use serde_json::Value;
use unicode_width::UnicodeWidthChar;

pub(super) fn clean(value: &str) -> String {
    value.replace(
        |c: char| c.is_control() || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'),
        "�",
    )
}

fn label(value: &Value) -> &str {
    value.as_str().unwrap_or_default()
}

fn panel<'a>(title: &'a str) -> Block<'a> {
    Block::bordered()
        .title(title.cyan().bold())
        .border_style(DarkGray)
}

fn list(frame: &mut Frame<'_>, area: Rect, title: &str, items: Vec<String>, selected: usize) {
    let list = List::new(items)
        .block(panel(title))
        .highlight_symbol(" ▸ ")
        .highlight_style(Style::new().black().on_light_yellow().bold());
    frame.render_stateful_widget(
        list,
        area,
        &mut ListState::default().with_selected(Some(selected)),
    );
}

pub(super) fn draw(frame: &mut Frame<'_>, app: &mut App) {
    let area = frame.area();
    if area.width < 70 || area.height < 20 {
        app.page = 0;
        frame.render_widget(
            Paragraph::new("Rust RAG needs 70 × 20 cells. Resize to continue. Esc goes back.")
                .wrap(Wrap { trim: true }),
            area,
        );
        return;
    }
    app.page = area.height.saturating_sub(6) as usize;
    if let Screen::Editor(editor) = &app.screen {
        editor.draw(frame, area);
        return;
    }
    let [header, main, footer] = Layout::vertical([Length(1), Min(0), Length(2)]).areas(area);
    let path = if app.dashboard.path.is_empty() {
        app.session.value("config").unwrap_or("Automatic discovery")
    } else {
        &app.dashboard.path
    };
    let title = Line::from(vec![
        format!(" Rust RAG  v{} ", env!("CARGO_PKG_VERSION"))
            .black()
            .on_cyan()
            .bold(),
        format!("   {}", clean(path)).gray(),
    ]);
    frame.render_widget(title, header);
    let help = match &mut app.screen {
        Screen::Menu => {
            menu(frame, main, app);
            "← → sections  ↑ ↓ actions  Enter open  e edit  o options  r refresh  q quit"
        }
        Screen::Form(form) => {
            fields(frame, main, form, &app.dashboard);
            "Tab / ↑ ↓ move  ← → / Space choose  Ctrl+U clear  Enter submit  Esc back"
        }
        Screen::Confirm(form) => {
            let mut lines = vec![
                Line::from(
                    form.confirmation()
                        .unwrap_or_default()
                        .light_yellow()
                        .bold(),
                ),
                Line::from(""),
                Line::from(format!("Configuration    {}", clean(path))),
            ];
            for field in &form.fields {
                lines.push(Line::from(format!(
                    "{:<17}{}",
                    field.name,
                    clean(&field.display())
                )));
            }
            frame.render_widget(
                Paragraph::new(lines)
                    .block(panel(&format!(" Confirm · {} ", form.name)))
                    .wrap(Wrap { trim: false }),
                main,
            );
            "y confirm  n / Enter decline  Esc cancel"
        }
        Screen::Running(job, reviewing) => {
            running(frame, main, job, *reviewing);
            "Esc stop command"
        }
        Screen::Report(report) => {
            result(frame, main, report);
            if report.review {
                if report.raw {
                    "j return to permission review  n / Esc decline"
                } else if report.bottom {
                    "y approve this digest  n / Enter / Esc decline  ↑ ↓ scroll  j JSON"
                } else {
                    "Review to the end  ↑ ↓ / PgUp PgDn scroll  n / Enter / Esc decline  j JSON"
                }
            } else {
                "↑ ↓ / PgUp PgDn scroll  Home / End jump  j toggle JSON  Esc back"
            }
        }
        Screen::Editor(_) => unreachable!(),
    };
    let footer_text = if app.notice.is_empty() {
        help.cyan()
    } else {
        clean(&app.notice).light_red()
    };
    frame.render_widget(
        Paragraph::new(footer_text).wrap(Wrap { trim: true }),
        footer,
    );
}

fn menu(frame: &mut Frame<'_>, area: Rect, app: &App) {
    let [left, right] = Layout::horizontal([Length(22), Min(0)]).areas(area);
    let [nav, summary] = Layout::vertical([Length(9), Min(0)]).areas(left);
    let items = GROUPS
        .iter()
        .enumerate()
        .map(|(i, s)| format!("{}  {s}", i + 1))
        .collect();
    list(frame, nav, " Workspace ", items, app.section);
    let dashboard = &app.dashboard;
    let stats = &dashboard.status;
    let mut lines = Vec::new();
    if stats.is_object() {
        lines.push(Line::from(format!(" {} files", stats["files"])));
        lines.push(Line::from(format!(" {} chunks", stats["chunks"])));
        lines.push(Line::from(if !stats["checkpoint"].is_null() {
            " Checkpoint saved".light_yellow()
        } else if stats["indexed"] == false {
            " Not indexed".light_yellow()
        } else if stats["settings_match"] == false {
            " Settings changed".light_yellow()
        } else {
            " Index ready".light_green()
        }));
    }
    if dashboard.job.is_some() {
        lines.push(Line::from(" Refreshing…".gray()));
    } else {
        lines.push(Line::from(format!(" {} plugins", dashboard.plugins.len())));
        if dashboard.pending > 0 {
            lines.push(Line::from(
                format!(" {} need approval", dashboard.pending).light_yellow(),
            ));
        }
    }
    frame.render_widget(Paragraph::new(lines).block(panel(" Project ")), summary);
    let [actions, detail] = Layout::vertical([Min(0), Length(7)]).areas(right);
    let menu = app.menu();
    list(
        frame,
        actions,
        " Actions ",
        menu.iter().map(|a| a.name.to_owned()).collect(),
        app.selected,
    );
    let mut lines = vec![Line::from(menu[app.selected].help.as_str())];
    if !dashboard.issue.is_empty() {
        lines.push(Line::from(clean(&dashboard.issue).light_red()));
    } else if !dashboard.path.is_empty() && stats["database"].is_string() {
        lines.push(Line::from(""));
        lines.push(Line::from(clean(label(&stats["database"])).gray()));
    }
    frame.render_widget(
        Paragraph::new(lines)
            .block(panel(" Details "))
            .wrap(Wrap { trim: true }),
        detail,
    );
}

fn fields(frame: &mut Frame<'_>, area: Rect, form: &Form, dashboard: &Dashboard) {
    let [inputs, detail] = Layout::vertical([Min(0), Length(7)]).areas(area);
    let items = form
        .fields
        .iter()
        .enumerate()
        .map(|(i, f)| {
            let value = (i == form.focus)
                .then(|| f.editing(inputs.width.saturating_sub(26) as usize))
                .flatten()
                .unwrap_or_else(|| f.display());
            format!("{:<18}{}", f.name, clean(&value))
        })
        .collect();
    let action = if form.name == "plugins approve" {
        "Review plugin permissions"
    } else {
        &form.name
    };
    list(frame, inputs, &format!(" {action} "), items, form.focus);
    let Some(focused) = form.fields.get(form.focus) else {
        return;
    };
    let mut lines = vec![
        Line::from(form.help.as_str()),
        Line::from(focused.help.as_str().light_yellow()),
    ];
    let suggestions = dashboard.suggestions(&focused.name);
    if !suggestions.is_empty() {
        lines.push(Line::from(clean(&suggestions.join("  ·  ")).gray()));
    }
    frame.render_widget(
        Paragraph::new(lines)
            .block(panel(" Field help "))
            .wrap(Wrap { trim: true }),
        detail,
    );
}

fn running(frame: &mut Frame<'_>, area: Rect, job: &Job, reviewing: bool) {
    let elapsed = job.started.elapsed();
    let action = if reviewing {
        "Inspecting permissions"
    } else {
        &job.name
    };
    let spinner = ["◐", "◓", "◑", "◒"][(elapsed.as_millis() / 120 % 4) as usize];
    let title = format!(" {spinner} {action}  ·  {}s ", elapsed.as_secs());
    let [progress, log] = Layout::vertical([Length(5), Min(0)]).areas(area);
    let event = &job.output.progress;
    let p = event.get("progress").unwrap_or(event);
    if p.is_object() {
        let [stats, gauge] = Layout::vertical([Length(3), Length(2)]).areas(progress);
        let eta = p["eta_seconds"]
            .as_u64()
            .map(|t| format!("{}m {:02}s", t / 60, t % 60))
            .unwrap_or_else(|| "estimating".into());
        let info = format!(
            "{} {} · {}/{} files · {} chunks · {} errors · ETA {eta}",
            clean(label(&event["source"])),
            clean(label(&p["stage"])),
            p["completed"],
            p["total"],
            p["chunks"],
            p["errors"]
        );
        frame.render_widget(Paragraph::new(info).block(panel(&title)), stats);
        let percent = p["percent"].as_u64().unwrap_or_default().min(100) as u16;
        frame.render_widget(
            Gauge::default()
                .percent(percent)
                .gauge_style(Style::new().cyan().on_dark_gray()),
            gauge,
        );
    } else {
        let message = if action == "watch" {
            "Watching configured sources. Waiting for the next refresh."
        } else {
            "Waiting for the command to finish…"
        };
        frame.render_widget(Paragraph::new(message).block(panel(&title)), progress);
    }
    let count = job
        .output
        .log
        .len()
        .saturating_sub(log.height.saturating_sub(2) as usize);
    let logs = job
        .output
        .log
        .iter()
        .skip(count)
        .map(|s| clean(&activity(s)))
        .collect::<Vec<_>>();
    frame.render_widget(List::new(logs).block(panel(" Activity ")), log);
}

fn activity(line: &str) -> String {
    let Ok(data) = serde_json::from_str::<Value>(line) else {
        return line.to_owned();
    };
    let scope = label(&data["source"]);
    match label(&data["event"]) {
        "watch_refresh" => format!(
            "[{scope}] {} updated · {} unchanged · {} removed · {} skipped",
            data["updated"], data["unchanged"], data["removed"], data["skipped"]
        ),
        "watch_paused" => "Paused. Check project trust, paths and settings.".into(),
        "watch_error" => format!(
            "[{scope}] {} · retry at {} (Unix seconds)",
            label(&data["message"]),
            data["next_refresh"]
        ),
        "index_error" => {
            let hint = if data["checkpoint_saved"] == true {
                " Choose resume to continue."
            } else {
                ""
            };
            format!("{}{hint}", label(&data["message"]))
        }
        _ => line.to_owned(),
    }
}

fn inventory(name: &str, data: &Value) -> String {
    use std::fmt::Write;
    let mut text = String::new();
    if name == "plugins list" {
        let _ = writeln!(text, "Installed packages · {}", label(&data["directory"]));
        if data["runtime"] == false {
            let _ = writeln!(
                text,
                "Plugin execution requires a build with --features plugins."
            );
        }
        for pkg in data["available"].as_array().into_iter().flatten() {
            let slots = pkg["credentials"]
                .as_object()
                .into_iter()
                .flat_map(|m| m.keys())
                .cloned()
                .collect::<Vec<_>>()
                .join(", ");
            let _ = writeln!(
                text,
                "  {:<20} {}   {}",
                label(&pkg["id"]),
                label(&pkg["version"]),
                slots
            );
        }
        let _ = writeln!(text, "\nConfigured instances");
        if data["plugins"].as_array().is_none_or(Vec::is_empty) {
            let _ = writeln!(
                text,
                "  None. Add a plugin instance in the configuration editor."
            );
        }
        for plugin in data["plugins"].as_array().into_iter().flatten() {
            let state = if plugin["enabled"] == false {
                "disabled"
            } else if plugin.get("error").is_some() {
                "unavailable"
            } else if plugin["approved"] == true {
                "approved"
            } else {
                "needs approval"
            };
            let _ = writeln!(
                text,
                "  {:<20} {:<18} {state}",
                label(&plugin["name"]),
                label(&plugin["plugin"])
            );
        }
    } else {
        let _ = writeln!(text, "{:<28} {:<12} Action", "Credential target", "Source");
        for target in data["credentials"].as_array().into_iter().flatten() {
            let source = label(&target["source"]);
            let action = if target["settable"] == true {
                "credential set"
            } else if source == "env" {
                "set in environment"
            } else {
                "check configuration"
            };
            let required = if target["required"] == true {
                " · required"
            } else {
                ""
            };
            let _ = writeln!(
                text,
                "{:<28} {source:<12} {action}{required}",
                label(&target["target"])
            );
        }
    }
    for error in data["errors"].as_array().into_iter().flatten() {
        let _ = writeln!(text, "\nWarning · {}", label(error));
    }
    text
}

// Keep the full machine response available alongside the human-readable view.
fn readable(name: &str, data: &Value) -> String {
    use std::fmt::Write;
    let mut text = String::new();
    match name {
        "ask" | "search" => {
            let hits = if name == "ask" {
                let _ = writeln!(text, "{}\n", label(&data["answer"]));
                if !data["verification"].is_null() {
                    let _ = writeln!(text, "Verification  {}\n", data["verification"]);
                }
                &data["sources"]
            } else {
                &data["hits"]
            };
            if name == "search" && hits.as_array().is_none_or(Vec::is_empty) {
                return "No matching passages.".into();
            }
            for hit in hits.as_array().into_iter().flatten() {
                if name == "ask"
                    && !data["citations"]
                        .as_array()
                        .is_some_and(|ids| ids.contains(&hit["id"]))
                {
                    continue;
                }
                let _ = writeln!(
                    text,
                    "[{}] {} {} · lines {}–{}",
                    hit["id"],
                    label(&hit["path"]),
                    label(&hit["location"]),
                    hit["start_line"],
                    hit["end_line"]
                );
                if name == "search" {
                    let _ = writeln!(
                        text,
                        "Score {:.5}\n{}\n",
                        hit["score"].as_f64().unwrap_or_default(),
                        label(&hit["text"])
                    );
                }
            }
        }
        "config generate" if data["toml"].is_string() => return label(&data["toml"]).into(),
        "context" => {
            let context = label(&data["context"]);
            return if context.is_empty() {
                "No context injected.".to_owned()
            } else {
                context.to_owned()
            };
        }
        "doctor" => {
            for item in data["checks"].as_array().into_iter().flatten() {
                let _ = writeln!(
                    text,
                    "{:<7} {}   {}",
                    label(&item["status"]).to_uppercase(),
                    label(&item["name"]),
                    label(&item["message"])
                );
            }
        }
        "plugins list" | "credential list" => return inventory(name, data),
        "plugins approve" => {
            let _ = writeln!(text, "Approved {} for this user and project.", data["name"]);
            let _ = writeln!(text, "Review digest   {}", label(&data["digest"]));
        }
        "plugins inspect" if data["review"].is_string() => {
            let _ = writeln!(text, "{}", label(&data["review"]));
            if data["settings_keys"]
                .as_array()
                .is_some_and(|a| !a.is_empty())
            {
                let _ = writeln!(text, "Settings keys   {}", data["settings_keys"]);
            }
            let _ = writeln!(text, "Review digest   {}", label(&data["digest"]));
        }
        _ => {
            if let Some(fields) = data.as_object() {
                for (field, value) in fields {
                    if let Some(items) = value.as_array() {
                        let _ = writeln!(text, "{} ({})", field.replace('_', " "), items.len());
                        for item in items {
                            let _ = writeln!(text, "  • {item}");
                        }
                    } else {
                        let v = value
                            .as_str()
                            .map(str::to_owned)
                            .unwrap_or_else(|| value.to_string());
                        let _ = writeln!(text, "{:<20} {}", field.replace('_', " "), v);
                    }
                }
            } else {
                return data.to_string();
            }
        }
    }
    text
}

fn result(frame: &mut Frame<'_>, area: Rect, report: &mut Report) {
    let (status, color) = if report.review {
        ("Permission review", LightYellow)
    } else if report.success {
        ("Complete", LightGreen)
    } else {
        ("Failed", LightRed)
    };
    let mut lines = Vec::new();
    let width = area.width.saturating_sub(2) as usize;
    if !report.output.data.is_null() {
        let body = if report.raw {
            serde_json::to_string_pretty(&report.output.data).unwrap_or_default()
        } else {
            readable(&report.name, &report.output.data)
        };
        wrap(&mut lines, &body, width, Reset);
    }
    // The approval command repeats the terminal prompt on stderr. Do not
    // show it as another request after the reviewed grant has been saved.
    let approved = report.name == "plugins approve" && report.success;
    if !report.output.log.is_empty() && (!approved || report.raw) {
        lines.push(Line::from("Activity".cyan()));
        for line in &report.output.log {
            let line = if report.raw {
                line.clone()
            } else {
                activity(line)
            };
            wrap(
                &mut lines,
                &line,
                width,
                if report.success { Gray } else { LightRed },
            );
        }
    }
    let visible = area.height.saturating_sub(2) as usize;
    let last = lines.len().saturating_sub(visible);
    report.scroll = report.scroll.min(last);
    report.bottom = report.scroll == last;
    let title = format!(
        " {status} · {}  {}/{} ",
        report.name,
        (report.scroll + visible).min(lines.len()),
        lines.len()
    );
    let block = Block::bordered()
        .title(title.fg(color).bold())
        .border_style(DarkGray);
    let body = lines
        .into_iter()
        .skip(report.scroll)
        .take(visible)
        .collect::<Vec<_>>();
    frame.render_widget(Paragraph::new(body).block(block), area);
}

// Exact scroll bounds even for long, unbroken URLs or hashes. Avoid u16
// paragraph scroll offsets, which would truncate large --files reports.
fn wrap(lines: &mut Vec<Line<'static>>, text: &str, width: usize, color: Color) {
    for line in text.lines() {
        let line = clean(&line.replace('\t', "    "));
        let (mut start, mut n) = (0, 0);
        for (i, c) in line.char_indices() {
            let w = c.width().unwrap_or(1);
            if n + w > width {
                lines.push(Line::from(line[start..i].to_owned()).fg(color));
                start = i;
                n = 0;
            }
            n += w;
        }
        lines.push(Line::from(line[start..].to_owned()).fg(color));
    }
}
