//! Overlays the Workspace tab opens for pending files: the editor for a file's
//! name and spec, and the picker that assigns pending files to a thread.

use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, List, ListItem, Paragraph, Wrap};

use super::common::{ListState, centered_rect, render_key_hints};
use crate::cli::pending_files::Draft;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Field {
    Name,
    Spec,
}

/// What the editor wants after a key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EditorOutcome {
    Continue,
    Cancel,
    /// Save `name` (relative to the editor's directory) with `spec`.
    Save {
        name: String,
        spec: String,
    },
}

/// The name + spec editor for one pending file.
#[derive(Debug, Clone)]
pub struct PendingEditor {
    /// The directory the name is relative to (`.` for the workspace).
    pub dir: String,
    /// The pending path being edited, `None` for a new one.
    pub editing: Option<String>,
    name: String,
    spec: String,
    field: Field,
}

impl PendingEditor {
    pub fn new(dir: String) -> Self {
        Self {
            dir,
            editing: None,
            name: String::new(),
            spec: String::new(),
            field: Field::Name,
        }
    }

    /// Edit a queued item: its name relative to `dir`, and its spec.
    pub fn edit(dir: String, path: String, name: String, spec: String) -> Self {
        Self {
            dir,
            editing: Some(path),
            name,
            spec,
            field: Field::Spec,
        }
    }

    /// Pick up an unsaved draft where it was left.
    pub fn from_draft(d: Draft) -> Self {
        let field = if d.name.trim().is_empty() {
            Field::Name
        } else {
            Field::Spec
        };
        Self {
            dir: d.dir,
            editing: d.editing,
            name: d.name,
            spec: d.spec,
            field,
        }
    }

    /// What is typed so far, to keep across Esc and restarts.
    pub fn to_draft(&self) -> Draft {
        Draft {
            dir: self.dir.clone(),
            editing: self.editing.clone(),
            name: self.name.clone(),
            spec: self.spec.clone(),
        }
    }

    /// Nothing typed: no draft worth keeping.
    pub fn is_blank(&self) -> bool {
        self.name.trim().is_empty() && self.spec.trim().is_empty()
    }

    fn buf(&mut self) -> &mut String {
        match self.field {
            Field::Name => &mut self.name,
            Field::Spec => &mut self.spec,
        }
    }

    fn save(&self) -> EditorOutcome {
        EditorOutcome::Save {
            name: self.name.trim().to_string(),
            spec: self.spec.clone(),
        }
    }

    pub fn update(&mut self, event: &Event) -> EditorOutcome {
        match event {
            Event::Paste(text) => {
                self.paste(text);
                EditorOutcome::Continue
            }
            Event::Key(key) if key.kind == KeyEventKind::Press => self.key(key),
            _ => EditorOutcome::Continue,
        }
    }

    /// A paste into the name keeps its first line; the spec takes it whole.
    fn paste(&mut self, text: &str) {
        let text = match self.field {
            Field::Name => text.lines().next().unwrap_or_default().to_string(),
            Field::Spec => text.to_string(),
        };
        self.buf().push_str(&text);
    }

    fn key(&mut self, key: &crossterm::event::KeyEvent) -> EditorOutcome {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc => EditorOutcome::Cancel,
            KeyCode::Char('s') if ctrl => self.save(),
            KeyCode::Enter => self.enter(),
            KeyCode::Tab | KeyCode::BackTab => {
                self.field = match self.field {
                    Field::Name => Field::Spec,
                    Field::Spec => Field::Name,
                };
                EditorOutcome::Continue
            }
            KeyCode::Backspace => {
                self.buf().pop();
                EditorOutcome::Continue
            }
            KeyCode::Char(typed) if !ctrl => {
                self.buf().push(typed);
                EditorOutcome::Continue
            }
            _ => EditorOutcome::Continue,
        }
    }

    /// Enter moves from the name to the spec, breaks a line in the spec, and
    /// saves a directory (it has no spec) straight from its name.
    fn enter(&mut self) -> EditorOutcome {
        match self.field {
            Field::Name if self.name.trim().ends_with('/') => return self.save(),
            Field::Name => self.field = Field::Spec,
            Field::Spec => self.spec.push('\n'),
        }
        EditorOutcome::Continue
    }

    pub fn draw(&self, frame: &mut Frame, area: Rect) {
        let area = centered_rect(70, 60, area);
        frame.render_widget(Clear, area);
        let where_ = if self.dir == "." {
            "the workspace".to_string()
        } else {
            format!("{}/", self.dir)
        };
        let title = match &self.editing {
            Some(p) => format!(" Pending: {p} "),
            None => format!(" New file in {where_} "),
        };
        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::Yellow))
            .title(title);
        let inner = block.inner(area);
        frame.render_widget(block, area);
        let rows = Layout::vertical([
            Constraint::Length(3),
            Constraint::Min(3),
            Constraint::Length(1),
        ])
        .split(inner);
        let focus = |f: Field| {
            if self.field == f {
                Style::default().fg(Color::Cyan)
            } else {
                Style::default().fg(Color::DarkGray)
            }
        };
        let caret = |f: Field| if self.field == f { "▏" } else { "" };
        frame.render_widget(
            Paragraph::new(format!("{}{}", self.name, caret(Field::Name))).block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_style(focus(Field::Name))
                    .title(" File name (end with / for a directory) "),
            ),
            rows[0],
        );
        frame.render_widget(
            Paragraph::new(format!("{}{}", self.spec, caret(Field::Spec)))
                .wrap(Wrap { trim: false })
                .block(
                    Block::default()
                        .borders(Borders::ALL)
                        .border_style(focus(Field::Spec))
                        .title(" What goes in it — the council writes it from this "),
                ),
            rows[1],
        );
        render_key_hints(
            frame,
            rows[2],
            &[
                ("Tab", "Field"),
                ("^S", "Save"),
                ("Esc", "Close, draft kept"),
            ],
        );
    }
}

/// What the thread picker wants after a key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PickerOutcome {
    Continue,
    Cancel,
    /// A thread id, or `None` for a new thread.
    Pick(Option<String>),
}

/// Picks the thread pending files are assigned to: a new one, or an existing one.
#[derive(Debug, Clone)]
pub struct ThreadPicker {
    /// `(id, subject)`, newest first.
    threads: Vec<(String, String)>,
    /// Pending files being assigned.
    count: usize,
    list: ListState,
}

impl ThreadPicker {
    pub fn new(threads: Vec<(String, String)>, count: usize) -> Self {
        let list = ListState::new(threads.len() + 1);
        Self {
            threads,
            count,
            list,
        }
    }

    pub fn update(&mut self, event: &Event) -> PickerOutcome {
        let Event::Key(key) = event else {
            return PickerOutcome::Continue;
        };
        if key.kind != KeyEventKind::Press {
            return PickerOutcome::Continue;
        }
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => PickerOutcome::Cancel,
            KeyCode::Up | KeyCode::Char('k') => {
                self.list.up();
                PickerOutcome::Continue
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.list.down();
                PickerOutcome::Continue
            }
            KeyCode::Enter => PickerOutcome::Pick(match self.list.selected {
                0 => None,
                i => self.threads.get(i - 1).map(|(id, _)| id.clone()),
            }),
            _ => PickerOutcome::Continue,
        }
    }

    pub fn draw(&mut self, frame: &mut Frame, area: Rect) {
        let area = centered_rect(60, 60, area);
        frame.render_widget(Clear, area);
        let visible = area.height.saturating_sub(3) as usize;
        self.list.set_visible_height(visible);
        let new_row = ("".to_string(), "＋ New thread".to_string());
        let items: Vec<ListItem> = std::iter::once(&new_row)
            .chain(self.threads.iter())
            .enumerate()
            .skip(self.list.scroll_offset)
            .take(visible.max(1))
            .map(|(i, (_, subject))| {
                let selected = i == self.list.selected;
                let style = if selected {
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default()
                };
                let subject = if subject.trim().is_empty() {
                    "(no subject)"
                } else {
                    subject
                };
                ListItem::new(Line::from(vec![
                    Span::raw(if selected { "▸ " } else { "  " }),
                    Span::styled(subject.to_string(), style),
                ]))
            })
            .collect();
        let rows = Layout::vertical([Constraint::Min(0), Constraint::Length(1)]).split(area);
        frame.render_widget(
            List::new(items).block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(Color::Yellow))
                    .title(format!(
                        " Assign {} pending item(s) to a thread ",
                        self.count
                    )),
            ),
            rows[0],
        );
        render_key_hints(
            frame,
            rows[1],
            &[("↑↓", "Move"), ("Enter", "Assign"), ("Esc", "Cancel")],
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyEvent, KeyEventState};

    fn key(code: KeyCode) -> Event {
        Event::Key(KeyEvent {
            code,
            modifiers: KeyModifiers::NONE,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        })
    }

    fn ctrl(c: char) -> Event {
        Event::Key(KeyEvent {
            code: KeyCode::Char(c),
            modifiers: KeyModifiers::CONTROL,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        })
    }

    fn type_(e: &mut PendingEditor, s: &str) {
        for c in s.chars() {
            e.update(&key(KeyCode::Char(c)));
        }
    }

    #[test]
    fn name_then_multiline_spec_then_save() {
        let mut e = PendingEditor::new("src".into());
        type_(&mut e, "lib2.rs");
        assert_eq!(e.update(&key(KeyCode::Enter)), EditorOutcome::Continue);
        type_(&mut e, "a lib");
        e.update(&key(KeyCode::Enter));
        type_(&mut e, "two lines");
        e.update(&key(KeyCode::Backspace));
        assert_eq!(
            e.update(&ctrl('s')),
            EditorOutcome::Save {
                name: "lib2.rs".into(),
                spec: "a lib\ntwo line".into()
            }
        );
    }

    #[test]
    fn a_directory_saves_on_enter_and_esc_cancels() {
        let mut e = PendingEditor::new(".".into());
        type_(&mut e, "docs/new/");
        assert!(
            matches!(e.update(&key(KeyCode::Enter)), EditorOutcome::Save { name, .. } if name == "docs/new/")
        );
        assert_eq!(e.update(&key(KeyCode::Esc)), EditorOutcome::Cancel);
    }

    #[test]
    fn paste_into_the_name_keeps_one_line() {
        let mut e = PendingEditor::new(".".into());
        e.update(&Event::Paste("a.rs\nrest".into()));
        e.update(&key(KeyCode::Tab));
        e.update(&Event::Paste("x\ny".into()));
        assert_eq!(
            e.update(&ctrl('s')),
            EditorOutcome::Save {
                name: "a.rs".into(),
                spec: "x\ny".into()
            }
        );
    }

    #[test]
    fn a_draft_resumes_on_the_field_left_off() {
        let named = PendingEditor::from_draft(Draft {
            dir: ".".into(),
            name: "a.rs".into(),
            spec: "half".into(),
            ..Default::default()
        });
        assert_eq!(named.field, Field::Spec);
        assert_eq!(named.to_draft().spec, "half");
        let unnamed = PendingEditor::from_draft(Draft {
            dir: ".".into(),
            ..Default::default()
        });
        assert_eq!(unnamed.field, Field::Name);
        assert!(unnamed.is_blank());
    }

    #[test]
    fn picker_offers_a_new_thread_first() {
        let mut p = ThreadPicker::new(vec![("t1".into(), "One".into())], 2);
        assert_eq!(p.update(&key(KeyCode::Enter)), PickerOutcome::Pick(None));
        p.update(&key(KeyCode::Down));
        assert_eq!(
            p.update(&key(KeyCode::Enter)),
            PickerOutcome::Pick(Some("t1".into()))
        );
        assert_eq!(p.update(&key(KeyCode::Esc)), PickerOutcome::Cancel);
    }
}
