//! AGENTS pane rendering. Pure: no herdr or SQLite access.

use crate::herdr::Agent;
use crate::store::Task;
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::Line;
use ratatui::widgets::{Block, Paragraph};

const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

pub struct Row {
    pub status: String,
    pub name: String,
    pub harness: String,
    pub age: i64,
    pub note: String,
    pub pane: Option<String>,
}

impl Row {
    /// `note` is the last report message. A working task that herdr shows blocked reads blocked.
    pub fn new(t: &Task, agents: &[Agent], note: String, now: i64) -> Self {
        let herdr = agents
            .iter()
            .find(|a| Some(&a.pane_id) == t.pane_id.as_ref());
        let blocked = herdr.is_some_and(|a| a.agent_status == "blocked");
        let status = if blocked && t.status == "working" {
            "blocked".to_string()
        } else {
            t.status.clone()
        };
        let harness = serde_json::from_str::<serde_json::Value>(&t.profile_json)
            .ok()
            .and_then(|v| v["harness"].as_str().map(String::from))
            .unwrap_or_default();
        Self {
            status,
            name: t.name.clone(),
            harness,
            age: now - t.created_at,
            note,
            pane: t.pane_id.clone(),
        }
    }
}

fn icon(status: &str, frame: usize) -> &'static str {
    match status {
        "working" | "starting" | "validating" => SPINNER[frame % SPINNER.len()],
        "blocked" | "needs-decision" => "!",
        "done" | "shipped" | "merged" => "✓",
        "failed" => "x",
        "paused" => "-",
        _ => "?",
    }
}

fn age(s: i64) -> String {
    if s < 60 {
        format!("{s}s")
    } else if s < 3600 {
        format!("{}m", s / 60)
    } else {
        format!("{}h", s / 3600)
    }
}

/// `sel` 0 is the manager row, task rows follow.
pub fn render(
    f: &mut Frame,
    area: Rect,
    manager: &str,
    rows: &[Row],
    ticker: &[String],
    sel: usize,
    frame: usize,
) {
    let block = Block::bordered().title(" AGENTS ");
    let inner = block.inner(area);
    f.render_widget(block, area);
    let [body, hint] = Layout::vertical([Constraint::Min(0), Constraint::Length(1)]).areas(inner);
    let width = |get: fn(&Row) -> &str| rows.iter().map(|r| get(r).chars().count()).max();
    let (name_w, harness_w) = (
        width(|r| &r.name).unwrap_or(0),
        width(|r| &r.harness).unwrap_or(0),
    );
    let mut lines = vec![Line::from(format!("v manager  {manager}"))];
    for r in rows {
        let head = format!(
            "{} {:name_w$} {:harness_w$} {:>4} ",
            icon(&r.status, frame),
            r.name,
            r.harness,
            age(r.age),
        );
        let room = (body.width as usize).saturating_sub(head.chars().count());
        lines.push(Line::from(
            head + &r.note.chars().take(room).collect::<String>(),
        ));
    }
    if let Some(l) = lines.get_mut(sel) {
        *l = l
            .clone()
            .style(Style::new().add_modifier(Modifier::REVERSED));
    }
    lines.extend(ticker.iter().map(|t| Line::from(t.as_str())));
    f.render_widget(Paragraph::new(lines), body);
    f.render_widget(
        Paragraph::new("j/k move  enter focus  a blocked  s settings  d rules  q quit"),
        hint,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    fn row(status: &str, name: &str) -> Row {
        Row {
            status: status.into(),
            name: name.into(),
            harness: "claude".into(),
            age: 750,
            note: "going".into(),
            pane: None,
        }
    }

    #[test]
    fn renders_tree() {
        let rows = [
            row("working", "alpha"),
            row("blocked", "beta"),
            row("done", "gamma"),
        ];
        let mut t = Terminal::new(TestBackend::new(60, 12)).unwrap();
        let ticker = ["12:00:01 beta: blocked".to_string()];
        t.draw(|f| render(f, f.area(), "idle", &rows, &ticker, 1, 0))
            .unwrap();
        let text = t.backend().to_string();
        let wants = ["v manager  idle", "alpha", "beta", "gamma", "!", "✓", "12m"];
        for want in wants.iter().chain(&["12:00:01 beta: blocked"]) {
            assert!(text.contains(want), "missing {want:?} in\n{text}");
        }
    }
}
