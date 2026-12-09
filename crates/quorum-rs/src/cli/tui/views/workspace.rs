//! Workspace tab: choose which directories of the working directory agents may
//! read during a deliberation.
//!
//! A directory tree (expand/collapse) with an fzf-style filter over every
//! directory path. Each toggle is saved at once to `.quorum/workspace.yml`
//! (see [`crate::cli::local_tools`]), so the next deliberation offers exactly
//! what is ticked here.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers};
use fuzzy_matcher::FuzzyMatcher;
use fuzzy_matcher::skim::SkimMatcherV2;
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, List, ListItem, Paragraph, Wrap};

use super::common::{ListState, render_key_hints};
use super::{StatusLevel, View, ViewAction};
use crate::cli::local_tools::{SKIPPED_DIRS, ShareSettings};
use crate::cli::tui::event::{self, AppEvent};

/// The workspace itself, as a shared entry and the tree's root row.
const WHOLE: &str = ".";
/// Directories indexed for the filter at most, and how deep.
const MAX_INDEXED: usize = 50_000;
const MAX_INDEX_DEPTH: usize = 12;
/// Filter matches shown at most.
const MAX_MATCHES: usize = 500;

#[derive(Debug, Clone, PartialEq)]
struct Row {
    /// Path relative to the workspace (`.` for the workspace itself).
    rel: String,
    depth: usize,
    has_children: bool,
}

/// How a directory stands against the share.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mark {
    Shared,
    /// Inside a shared directory.
    Covered,
    /// Holds a shared directory.
    Partial,
    None,
}

pub struct WorkspaceView {
    base: PathBuf,
    shared: BTreeSet<String>,
    expanded: BTreeSet<String>,
    rows: Vec<Row>,
    list: ListState,
    /// The filter text; `Some` while a filter is shown.
    filter: Option<String>,
    /// Keystrokes go to the filter.
    typing: bool,
    /// Every directory path, built on the first filter.
    index: Option<Vec<String>>,
    /// The operator has never chosen for this workspace.
    first_run: bool,
}

impl WorkspaceView {
    pub fn new(base: PathBuf) -> Self {
        let saved = ShareSettings::load(&base);
        let first_run = saved.is_none();
        let shared: BTreeSet<String> = saved.unwrap_or_default().shared.into_iter().collect();
        let mut expanded = BTreeSet::new();
        expanded.insert(WHOLE.to_string());
        let mut view = Self {
            base,
            shared,
            expanded,
            rows: Vec::new(),
            list: ListState::new(0),
            filter: None,
            typing: false,
            index: None,
            first_run,
        };
        view.rebuild();
        view
    }

    fn abs(&self, rel: &str) -> PathBuf {
        if rel == WHOLE {
            self.base.clone()
        } else {
            self.base.join(rel)
        }
    }

    fn join(parent: &str, name: &str) -> String {
        if parent == WHOLE {
            name.to_string()
        } else {
            format!("{parent}/{name}")
        }
    }

    /// Subdirectory names of `dir`, sorted, skipping build output and links.
    fn subdirs(dir: &Path) -> Vec<String> {
        let Ok(read) = std::fs::read_dir(dir) else {
            return Vec::new();
        };
        let mut names: Vec<String> = read
            .filter_map(Result::ok)
            .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| !SKIPPED_DIRS.contains(&n.as_str()))
            .collect();
        names.sort();
        names
    }

    fn rebuild(&mut self) {
        let keep = self.rows.get(self.list.selected).map(|r| r.rel.clone());
        self.rows = match self.filter.clone() {
            Some(q) if !q.is_empty() => self.matches(&q),
            _ => {
                let mut rows = Vec::new();
                self.push_tree(WHOLE, 0, &mut rows);
                rows
            }
        };
        self.list.set_count(self.rows.len());
        if let Some(rel) = keep
            && let Some(i) = self.rows.iter().position(|r| r.rel == rel)
        {
            self.list.selected = i;
        }
    }

    fn push_tree(&self, rel: &str, depth: usize, rows: &mut Vec<Row>) {
        let children = Self::subdirs(&self.abs(rel));
        rows.push(Row {
            rel: rel.to_string(),
            depth,
            has_children: !children.is_empty(),
        });
        if self.expanded.contains(rel) {
            for name in children {
                self.push_tree(&Self::join(rel, &name), depth + 1, rows);
            }
        }
    }

    fn build_index(&self) -> Vec<String> {
        let mut out = Vec::new();
        let mut stack = vec![(WHOLE.to_string(), 0usize)];
        while let Some((rel, depth)) = stack.pop() {
            if out.len() >= MAX_INDEXED {
                break;
            }
            if depth >= MAX_INDEX_DEPTH {
                continue;
            }
            for name in Self::subdirs(&self.abs(&rel)).into_iter().rev() {
                let child = Self::join(&rel, &name);
                out.push(child.clone());
                stack.push((child, depth + 1));
            }
        }
        out
    }

    fn matches(&mut self, query: &str) -> Vec<Row> {
        if self.index.is_none() {
            self.index = Some(self.build_index());
        }
        let matcher = SkimMatcherV2::default();
        let mut scored: Vec<(i64, &String)> = self
            .index
            .as_deref()
            .unwrap_or_default()
            .iter()
            .filter_map(|p| matcher.fuzzy_match(p, query).map(|s| (s, p)))
            .collect();
        scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.len().cmp(&b.1.len())));
        scored
            .into_iter()
            .take(MAX_MATCHES)
            .map(|(_, p)| Row {
                rel: p.clone(),
                depth: 0,
                has_children: false,
            })
            .collect()
    }

    fn is_within(rel: &str, ancestor: &str) -> bool {
        ancestor == WHOLE || rel.starts_with(&format!("{ancestor}/"))
    }

    fn mark(&self, rel: &str) -> Mark {
        if self.shared.contains(rel) {
            Mark::Shared
        } else if self.shared.iter().any(|s| Self::is_within(rel, s)) {
            Mark::Covered
        } else if self.shared.iter().any(|s| Self::is_within(s, rel)) {
            Mark::Partial
        } else {
            Mark::None
        }
    }

    fn save(&mut self) -> ViewAction {
        let settings = ShareSettings {
            shared: self.shared.iter().cloned().collect(),
        };
        match settings.save(&self.base) {
            Ok(()) => {
                self.first_run = false;
                let msg = if self.shared.is_empty() {
                    "Nothing shared — agents get no workspace access".to_string()
                } else {
                    format!(
                        "Agents may read: {}",
                        self.shared.iter().cloned().collect::<Vec<_>>().join(", ")
                    )
                };
                ViewAction::SetStatus(msg, StatusLevel::Success)
            }
            Err(e) => ViewAction::SetStatus(format!("Not saved: {e}"), StatusLevel::Error),
        }
    }

    fn toggle(&mut self) -> Option<ViewAction> {
        let rel = self.rows.get(self.list.selected)?.rel.clone();
        match self.mark(&rel) {
            Mark::Shared => {
                self.shared.remove(&rel);
            }
            Mark::Covered => {
                let by = self
                    .shared
                    .iter()
                    .find(|s| Self::is_within(&rel, s))
                    .cloned()
                    .unwrap_or_default();
                return Some(ViewAction::SetStatus(
                    format!("{rel} is already shared through {by}"),
                    StatusLevel::Info,
                ));
            }
            Mark::Partial | Mark::None => {
                // Sharing a directory takes in the ones it holds.
                self.shared.retain(|s| !Self::is_within(s, &rel));
                self.shared.insert(rel);
            }
        }
        Some(self.save())
    }

    fn expand(&mut self) {
        if let Some(row) = self.rows.get(self.list.selected)
            && row.has_children
        {
            self.expanded.insert(row.rel.clone());
            self.rebuild();
        }
    }

    fn collapse(&mut self) {
        let Some(row) = self.rows.get(self.list.selected).cloned() else {
            return;
        };
        if self.expanded.contains(&row.rel) && row.depth > 0 {
            self.expanded.remove(&row.rel);
            self.rebuild();
        } else if let Some(parent) = self.rows[..self.list.selected]
            .iter()
            .rposition(|r| r.depth + 1 == row.depth)
        {
            self.list.selected = parent;
            self.list.set_count(self.rows.len());
        }
    }

    /// Show the filtered directory in the tree, its ancestors expanded.
    fn reveal(&mut self) {
        let Some(rel) = self.rows.get(self.list.selected).map(|r| r.rel.clone()) else {
            return;
        };
        let mut acc = String::new();
        for part in rel.split('/') {
            self.expanded.insert(if acc.is_empty() {
                WHOLE.to_string()
            } else {
                acc.clone()
            });
            acc = Self::join(if acc.is_empty() { WHOLE } else { &acc }, part);
        }
        self.filter = None;
        self.typing = false;
        self.rebuild();
        if let Some(i) = self.rows.iter().position(|r| r.rel == rel) {
            self.list.selected = i;
            self.list.set_count(self.rows.len());
        }
    }

    fn update_typing(&mut self, event: &Event) -> Option<ViewAction> {
        let Event::Key(key) = event else {
            if let Event::Paste(text) = event {
                self.filter
                    .get_or_insert_with(String::new)
                    .push_str(text.trim());
                self.rebuild();
            }
            return None;
        };
        if key.kind != KeyEventKind::Press {
            return None;
        }
        match key.code {
            KeyCode::Esc => {
                self.filter = None;
                self.typing = false;
                self.rebuild();
            }
            KeyCode::Enter => self.typing = false,
            KeyCode::Up => self.list.up(),
            KeyCode::Down => self.list.down(),
            KeyCode::Char(' ') => return self.toggle(),
            KeyCode::Backspace => {
                if let Some(q) = self.filter.as_mut() {
                    q.pop();
                }
                self.rebuild();
            }
            KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.filter.get_or_insert_with(String::new).push(c);
                self.list.selected = 0;
                self.rebuild();
            }
            _ => {}
        }
        None
    }
}

impl WorkspaceView {
    /// Share keys: `Space` toggles, `a` shares all, `n` none.
    fn update_share(&mut self, event: &Event) -> Option<Option<ViewAction>> {
        if event::is_key(event, ' ') {
            return Some(self.toggle());
        }
        let all = event::is_key(event, 'a');
        if !all && !event::is_key(event, 'n') {
            return None;
        }
        self.shared.clear();
        if all {
            self.shared.insert(WHOLE.to_string());
        }
        Some(Some(self.save()))
    }

    /// Tree keys: move, open, close; `Enter` on a filtered pick shows it in the tree.
    fn update_tree(&mut self, event: &Event) {
        let open = event::is_right(event) || event::is_key(event, 'l') || event::is_enter(event);
        if event::is_up(event) {
            self.list.up();
        } else if event::is_down(event) {
            self.list.down();
        } else if open && self.filter.is_some() {
            self.reveal();
        } else if open {
            self.expand();
        } else if event::is_left(event) || event::is_key(event, 'h') {
            self.collapse();
        }
    }

    fn draw_header(&self, frame: &mut Frame, area: Rect) {
        let shared = if self.shared.is_empty() {
            "nothing".to_string()
        } else {
            self.shared.iter().cloned().collect::<Vec<_>>().join(", ")
        };
        let lead = if self.first_run {
            Span::styled(
                "Choose what agents may read. ",
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            )
        } else {
            Span::raw("")
        };
        let header = Paragraph::new(vec![
            Line::from(vec![
                lead,
                Span::raw(
                    "Agents in your deliberations can list, find, grep and read the \
                     ticked directories (read-only; keys and .env files never leave).",
                ),
            ]),
            Line::from(vec![
                Span::styled("Shared: ", Style::default().fg(Color::Cyan)),
                Span::raw(shared),
                Span::styled(
                    format!(
                        "   saved in {}",
                        ShareSettings::path(Path::new(".")).display()
                    ),
                    Style::default().fg(Color::DarkGray),
                ),
            ]),
        ])
        .wrap(Wrap { trim: true })
        .block(Block::default().borders(Borders::BOTTOM));
        frame.render_widget(header, area);
    }

    fn draw_filter(&self, frame: &mut Frame, area: Rect) {
        let Some(q) = &self.filter else {
            return;
        };
        let cursor = if self.typing { "▏" } else { "" };
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled("/", Style::default().fg(Color::Yellow)),
                Span::raw(format!("{q}{cursor}")),
                Span::styled(
                    format!("  {} match(es)", self.rows.len()),
                    Style::default().fg(Color::DarkGray),
                ),
            ])),
            area,
        );
    }

    fn row_item(&self, row: &Row, selected: bool) -> ListItem<'static> {
        let (box_, color) = match self.mark(&row.rel) {
            Mark::Shared => ("[x]", Color::Green),
            Mark::Covered => ("[+]", Color::Green),
            Mark::Partial => ("[-]", Color::Yellow),
            Mark::None => ("[ ]", Color::DarkGray),
        };
        let arrow = match (row.has_children, self.expanded.contains(&row.rel)) {
            (false, _) => "  ",
            (true, true) => "▾ ",
            (true, false) => "▸ ",
        };
        let name = if row.rel == WHOLE {
            format!("{WHOLE} (whole workspace)")
        } else if self.filter.is_some() {
            format!("{}/", row.rel)
        } else {
            format!("{}/", row.rel.rsplit('/').next().unwrap_or(&row.rel))
        };
        let style = if selected {
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default()
        };
        ListItem::new(Line::from(vec![
            Span::raw(if selected { "▸" } else { " " }),
            Span::raw("  ".repeat(row.depth)),
            Span::styled(format!("{box_} "), Style::default().fg(color)),
            Span::styled(arrow, Style::default().fg(Color::DarkGray)),
            Span::styled(name, style),
        ]))
    }

    fn draw_hints(&self, frame: &mut Frame, area: Rect) {
        let hints: &[(&str, &str)] = if self.typing {
            &[
                ("type", "Filter"),
                ("↑↓", "Move"),
                ("Space", "Share"),
                ("Enter", "Done"),
                ("Esc", "Clear"),
            ]
        } else {
            &[
                ("↑↓", "Move"),
                ("→←", "Open/close"),
                ("Space", "Share"),
                ("/", "Filter"),
                ("a", "Share all"),
                ("n", "Share none"),
            ]
        };
        render_key_hints(frame, area, hints);
    }
}

impl View for WorkspaceView {
    fn captures_input(&self) -> bool {
        self.typing
    }

    fn update(&mut self, app_event: &AppEvent) -> Option<ViewAction> {
        let AppEvent::Terminal(event) = app_event else {
            return None;
        };
        if self.typing {
            return self.update_typing(event);
        }
        if event::is_escape(event) {
            if self.filter.take().is_some() {
                self.rebuild();
            }
            return None;
        }
        if event::is_key(event, 'q') {
            return Some(ViewAction::Pop);
        }
        if event::is_key(event, '/') {
            self.typing = true;
            self.filter.get_or_insert_with(String::new);
            return None;
        }
        if let Some(action) = self.update_share(event) {
            return action;
        }
        self.update_tree(event);
        None
    }

    fn draw(&mut self, frame: &mut Frame, area: Rect) {
        let filter_h = if self.filter.is_some() { 1 } else { 0 };
        let chunks = Layout::vertical([
            Constraint::Length(4),
            Constraint::Length(filter_h),
            Constraint::Min(0),
            Constraint::Length(1),
        ])
        .split(area);
        self.draw_header(frame, chunks[0]);
        self.draw_filter(frame, chunks[1]);

        let visible = chunks[2].height.saturating_sub(2) as usize;
        self.list.set_visible_height(visible);
        let items: Vec<ListItem> = self
            .rows
            .iter()
            .enumerate()
            .skip(self.list.scroll_offset)
            .take(visible.max(1))
            .map(|(i, row)| self.row_item(row, i == self.list.selected))
            .collect();
        let title = format!(" Workspace — {} ", self.base.display());
        frame.render_widget(
            List::new(items).block(Block::default().borders(Borders::ALL).title(title)),
            chunks[2],
        );
        self.draw_hints(frame, chunks[3]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyEvent, KeyEventState};

    fn key(code: KeyCode) -> AppEvent {
        AppEvent::Terminal(Event::Key(KeyEvent {
            code,
            modifiers: KeyModifiers::NONE,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        }))
    }

    fn tree() -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        for dir in [
            "src/cli/tui",
            "src/tools",
            "docs",
            "target/debug",
            ".git/objects",
        ] {
            std::fs::create_dir_all(d.path().join(dir)).unwrap();
        }
        d
    }

    fn rels(v: &WorkspaceView) -> Vec<&str> {
        v.rows.iter().map(|r| r.rel.as_str()).collect()
    }

    fn select(v: &mut WorkspaceView, rel: &str) {
        v.list.selected = v.rows.iter().position(|r| r.rel == rel).unwrap();
    }

    fn saved(d: &tempfile::TempDir) -> Option<Vec<String>> {
        ShareSettings::load(d.path()).map(|s| s.shared)
    }

    #[test]
    fn opens_on_the_top_level_skipping_build_output() {
        let d = tree();
        let v = WorkspaceView::new(d.path().to_path_buf());
        assert!(v.first_run);
        assert_eq!(rels(&v), [".", "docs", "src"]);
    }

    #[test]
    fn expands_and_collapses() {
        let d = tree();
        let mut v = WorkspaceView::new(d.path().to_path_buf());
        select(&mut v, "src");
        v.update(&key(KeyCode::Right));
        assert_eq!(rels(&v), [".", "docs", "src", "src/cli", "src/tools"]);
        select(&mut v, "src/cli");
        v.update(&key(KeyCode::Left)); // not expanded → jump to parent
        assert_eq!(v.rows[v.list.selected].rel, "src");
        v.update(&key(KeyCode::Left));
        assert_eq!(rels(&v), [".", "docs", "src"]);
    }

    #[test]
    fn space_shares_and_saves_at_once() {
        let d = tree();
        let mut v = WorkspaceView::new(d.path().to_path_buf());
        select(&mut v, "docs");
        let action = v.update(&key(KeyCode::Char(' ')));
        assert!(matches!(
            action,
            Some(ViewAction::SetStatus(_, StatusLevel::Success))
        ));
        assert_eq!(saved(&d), Some(vec!["docs".to_string()]));
        assert!(!v.first_run);
        v.update(&key(KeyCode::Char(' ')));
        assert_eq!(saved(&d), Some(vec![]));
    }

    #[test]
    fn sharing_a_parent_takes_in_its_children() {
        let d = tree();
        let mut v = WorkspaceView::new(d.path().to_path_buf());
        select(&mut v, "src");
        v.update(&key(KeyCode::Right));
        select(&mut v, "src/tools");
        v.update(&key(KeyCode::Char(' ')));
        assert_eq!(v.mark("src"), Mark::Partial);
        select(&mut v, "src");
        v.update(&key(KeyCode::Char(' ')));
        assert_eq!(saved(&d), Some(vec!["src".to_string()]));
        assert_eq!(v.mark("src/tools"), Mark::Covered);
        // A covered directory cannot be toggled on its own.
        select(&mut v, "src/tools");
        let a = v.update(&key(KeyCode::Char(' ')));
        assert!(matches!(
            a,
            Some(ViewAction::SetStatus(_, StatusLevel::Info))
        ));
        assert_eq!(saved(&d), Some(vec!["src".to_string()]));
    }

    #[test]
    fn share_all_and_none() {
        let d = tree();
        let mut v = WorkspaceView::new(d.path().to_path_buf());
        v.update(&key(KeyCode::Char('a')));
        assert_eq!(saved(&d), Some(vec![".".to_string()]));
        v.update(&key(KeyCode::Char('n')));
        assert_eq!(saved(&d), Some(vec![]));
    }

    #[test]
    fn filter_finds_deep_directories_fuzzily_and_reveals_them() {
        let d = tree();
        let mut v = WorkspaceView::new(d.path().to_path_buf());
        v.update(&key(KeyCode::Char('/')));
        assert!(v.captures_input());
        for c in "clitui".chars() {
            v.update(&key(KeyCode::Char(c)));
        }
        assert_eq!(rels(&v).first(), Some(&"src/cli/tui"));
        assert!(
            !rels(&v)
                .iter()
                .any(|r| r.contains("target") || r.contains(".git"))
        );
        v.update(&key(KeyCode::Enter)); // stop typing
        assert!(!v.captures_input());
        v.update(&key(KeyCode::Enter)); // reveal in the tree
        assert!(v.filter.is_none());
        assert_eq!(v.rows[v.list.selected].rel, "src/cli/tui");
        assert_eq!(v.rows[v.list.selected].depth, 3);
    }

    #[test]
    fn esc_while_typing_clears_the_filter() {
        let d = tree();
        let mut v = WorkspaceView::new(d.path().to_path_buf());
        v.update(&key(KeyCode::Char('/')));
        v.update(&key(KeyCode::Char('d')));
        v.update(&key(KeyCode::Esc));
        assert!(v.filter.is_none());
        assert!(!v.captures_input());
        assert_eq!(rels(&v), [".", "docs", "src"]);
    }

    #[test]
    fn reopening_shows_the_saved_share() {
        let d = tree();
        ShareSettings {
            shared: vec!["src".into()],
        }
        .save(d.path())
        .unwrap();
        let v = WorkspaceView::new(d.path().to_path_buf());
        assert!(!v.first_run);
        assert_eq!(v.mark("src"), Mark::Shared);
        assert_eq!(v.mark("."), Mark::Partial);
    }
}
