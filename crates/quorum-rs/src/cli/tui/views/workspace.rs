//! Workspace tab: choose which directories of the working directory agents may
//! read during a deliberation, and queue new files for a council to write.
//!
//! A directory tree (expand/collapse) with an fzf-style filter over every
//! directory path. Each toggle is saved at once to `.quorum/workspace.yml`
//! (see [`crate::cli::local_tools`]), so the next deliberation offers exactly
//! what is ticked here.
//!
//! `+` queues a pending file (name and spec) under the selected directory, as
//! often as wanted; `t` assigns the pending files to a thread, new or existing,
//! and opens it to write the prompt (see [`crate::cli::pending_files`]).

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
use super::pending_editor::{EditorOutcome, PendingEditor, PickerOutcome, ThreadPicker};
use super::{StatusLevel, View, ViewAction};
use crate::cli::local_tools::{SKIPPED_DIRS, ShareSettings};
use crate::cli::pending_files::{Draft, PendingFiles, PendingItem};
use crate::cli::thread::{Thread, ThreadStore};
use crate::cli::tui::app::ViewId;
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
    /// A queued file or directory, not on disk yet.
    pending: bool,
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
    /// Files and directories queued for a council to write.
    pending: PendingFiles,
    editor: Option<PendingEditor>,
    picker: Option<ThreadPicker>,
    store: ThreadStore,
    /// `X` was pressed once: a second `X` clears every planned file.
    confirm_reset: bool,
}

impl WorkspaceView {
    pub fn new(base: PathBuf) -> Self {
        Self::with_store(base, ThreadStore::new())
    }

    /// The tab over the workspace at `base`, keeping threads it makes in `store`.
    pub fn with_store(base: PathBuf, store: ThreadStore) -> Self {
        let saved = ShareSettings::load(&base);
        let mut pending = PendingFiles::load(&base);
        // Files handed to a thread that was left without sending come back.
        let sent = |t: &str| store.load(t).is_some_and(|th| !th.messages.is_empty());
        if pending.release_unsent(sent)
            && let Err(e) = pending.save(&base)
        {
            tracing::warn!(error = %e, "pending queue not saved");
        }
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
            pending,
            editor: None,
            picker: None,
            store,
            confirm_reset: false,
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
        let queued: Vec<&PendingItem> = self
            .pending
            .items
            .iter()
            .filter(|i| self.anchor(&i.path) == rel)
            .collect();
        rows.push(Row {
            rel: rel.to_string(),
            depth,
            has_children: !children.is_empty() || !queued.is_empty(),
            pending: false,
        });
        if self.expanded.contains(rel) {
            for name in children {
                self.push_tree(&Self::join(rel, &name), depth + 1, rows);
            }
            rows.extend(queued.into_iter().map(|i| Row {
                rel: i.path.clone(),
                depth: depth + 1,
                has_children: false,
                pending: true,
            }));
        }
    }

    /// The deepest directory on disk that a queued path sits under.
    fn anchor(&self, path: &str) -> String {
        let mut p = Path::new(path).parent();
        while let Some(dir) = p.filter(|d| !d.as_os_str().is_empty()) {
            if self.base.join(dir).is_dir() {
                return dir.to_string_lossy().into_owned();
            }
            p = dir.parent();
        }
        WHOLE.to_string()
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
                pending: false,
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
        let row = self.rows.get(self.list.selected)?;
        if row.pending {
            return Some(ViewAction::SetStatus(
                "A pending file is written by a council, not shared — e to edit, d to drop".into(),
                StatusLevel::Info,
            ));
        }
        let rel = row.rel.clone();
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
    /// The directory a new pending file goes in: the selected directory, or
    /// the one a selected pending file sits under.
    fn target_dir(&self) -> String {
        match self.rows.get(self.list.selected) {
            Some(r) if r.pending => self.anchor(&r.rel),
            Some(r) => r.rel.clone(),
            None => WHOLE.to_string(),
        }
    }

    fn selected_pending(&self) -> Option<PendingItem> {
        let row = self.rows.get(self.list.selected).filter(|r| r.pending)?;
        self.pending
            .items
            .iter()
            .find(|i| i.path == row.rel)
            .cloned()
    }

    fn save_pending(&mut self, done: String) -> ViewAction {
        match self.pending.save(&self.base) {
            Ok(()) => ViewAction::SetStatus(done, StatusLevel::Success),
            Err(e) => ViewAction::SetStatus(format!("Not saved: {e}"), StatusLevel::Error),
        }
    }

    fn open_editor(&mut self) {
        let selected = self.selected_pending().map(|i| i.path);
        if let Some(d) = self.pending.draft.clone()
            && d.editing.is_some()
            && d.editing == selected
        {
            self.editor = Some(PendingEditor::from_draft(d));
            return;
        }
        self.editor = Some(match self.selected_pending() {
            Some(item) => {
                let dir = self.anchor(&item.path);
                let name = match item.path.strip_prefix(&format!("{dir}/")) {
                    Some(n) if dir != WHOLE => n.to_string(),
                    _ => item.path.clone(),
                };
                let name = if item.dir { format!("{name}/") } else { name };
                PendingEditor::edit(dir, item.path, name, item.spec)
            }
            None => PendingEditor::new(self.target_dir()),
        });
    }

    /// Queue (or re-queue, when editing) what the editor holds. The editor
    /// stays open on a refused name, so it can be fixed.
    fn finish_editor(&mut self, name: &str, spec: &str) -> ViewAction {
        let Some(editor) = self.editor.clone() else {
            return ViewAction::SetStatus(String::new(), StatusLevel::Info);
        };
        let full = if editor.dir == WHOLE {
            name.to_string()
        } else {
            format!("{}/{name}", editor.dir)
        };
        let before = self.pending.clone();
        let thread = editor.editing.as_deref().and_then(|old| {
            let t = self
                .pending
                .items
                .iter()
                .find(|i| i.path == old)?
                .thread
                .clone();
            self.pending.remove(old);
            t
        });
        match self.pending.add(&self.base, &full, spec) {
            Ok(path) => {
                if let Some(item) = self.pending.items.iter_mut().find(|i| i.path == path) {
                    item.thread = thread;
                }
                self.editor = None;
                self.pending.draft = None;
                self.expanded.insert(self.anchor(&path));
                self.rebuild();
                if let Some(i) = self.rows.iter().position(|r| r.pending && r.rel == path) {
                    self.list.selected = i;
                }
                self.save_pending(format!(
                    "{path} pending — + for another, t to hand them to a thread"
                ))
            }
            Err(e) => {
                self.pending = before;
                ViewAction::SetStatus(e, StatusLevel::Error)
            }
        }
    }

    /// Save what the editor holds, so neither Esc nor a restart loses it.
    fn keep_draft(&mut self) {
        let draft = self
            .editor
            .as_ref()
            .filter(|e| !e.is_blank())
            .map(PendingEditor::to_draft);
        if draft != self.pending.draft {
            self.pending.draft = draft;
            if let Err(e) = self.pending.save(&self.base) {
                tracing::warn!(error = %e, "draft not saved");
            }
        }
    }

    /// Close the editor; what was typed stays as the draft for the next `+`.
    fn close_editor(&mut self) -> Option<ViewAction> {
        self.keep_draft();
        self.editor = None;
        self.pending.draft.as_ref().map(|d| {
            let what = if d.name.trim().is_empty() {
                "the spec"
            } else {
                d.name.trim()
            };
            ViewAction::SetStatus(
                format!("Draft of {what} kept — + picks it up again"),
                StatusLevel::Info,
            )
        })
    }

    /// `X` twice clears every planned file and the draft.
    fn update_reset(&mut self, event: &Event) -> Option<Option<ViewAction>> {
        let is_reset = matches!(
            event,
            Event::Key(k) if k.kind == KeyEventKind::Press
                && k.code == KeyCode::Char('X')
                && (k.modifiers - KeyModifiers::SHIFT).is_empty()
        );
        let armed = std::mem::take(&mut self.confirm_reset);
        if !is_reset {
            return None;
        }
        let planned = self.pending.items.len() + usize::from(self.pending.draft.is_some());
        if planned == 0 {
            return Some(Some(ViewAction::SetStatus(
                "Nothing planned to clear".into(),
                StatusLevel::Info,
            )));
        }
        if !armed {
            self.confirm_reset = true;
            return Some(Some(ViewAction::SetStatus(
                format!("Press X again to clear {planned} planned item(s)"),
                StatusLevel::Info,
            )));
        }
        self.pending.clear();
        self.rebuild();
        Some(Some(self.save_pending("Planned files cleared".into())))
    }

    fn drop_pending(&mut self) -> Option<ViewAction> {
        let dropped = self.selected_pending()?;
        self.pending.remove(&dropped.path);
        self.rebuild();
        Some(self.save_pending(format!("{} dropped", dropped.path)))
    }

    fn open_picker(&mut self) -> ViewAction {
        let count = self.pending.unassigned().count();
        if count == 0 {
            return ViewAction::SetStatus(
                "Nothing pending to assign — + adds a file".into(),
                StatusLevel::Info,
            );
        }
        let threads = self
            .store
            .list()
            .into_iter()
            .map(|t| (t.id, t.subject))
            .collect();
        self.picker = Some(ThreadPicker::new(threads, count));
        ViewAction::SetStatus(String::new(), StatusLevel::Info)
    }

    /// Assign the unassigned pending files to `thread` (a new one when `None`)
    /// and open it, to write the prompt.
    fn assign(&mut self, thread: Option<String>) -> ViewAction {
        self.picker = None;
        let id = match thread {
            Some(id) => id,
            None => {
                let names: Vec<String> = self
                    .pending
                    .unassigned()
                    .map(|i| i.path.rsplit('/').next().unwrap_or(&i.path).to_string())
                    .collect();
                let subject = format!("Write {}", names.join(", "));
                let t = Thread::new(super::common::truncate(&subject, 60));
                if let Err(e) = self.store.save(&t) {
                    return ViewAction::SetStatus(
                        format!("No thread made: {e}"),
                        StatusLevel::Error,
                    );
                }
                t.id
            }
        };
        self.pending.assign_unassigned(&id);
        if let Err(e) = self.pending.save(&self.base) {
            return ViewAction::SetStatus(format!("Not saved: {e}"), StatusLevel::Error);
        }
        ViewAction::Push(ViewId::Thread { id: Some(id) })
    }

    /// The overlays, when one is open: it takes every key.
    fn update_overlay(&mut self, event: &Event) -> Option<Option<ViewAction>> {
        if let Some(editor) = self.editor.as_mut() {
            return Some(match editor.update(event) {
                EditorOutcome::Continue => {
                    self.keep_draft();
                    None
                }
                EditorOutcome::Cancel => self.close_editor(),
                EditorOutcome::Save { name, spec } => Some(self.finish_editor(&name, &spec)),
            });
        }
        let picker = self.picker.as_mut()?;
        Some(match picker.update(event) {
            PickerOutcome::Continue => None,
            PickerOutcome::Cancel => {
                self.picker = None;
                None
            }
            PickerOutcome::Pick(t) => Some(self.assign(t)),
        })
    }

    /// Pending keys: `+` queues a file, `e` edits one, `d` drops it, `t`
    /// assigns them to a thread.
    fn update_pending(&mut self, event: &Event) -> Option<Option<ViewAction>> {
        let on_pending = self.selected_pending().is_some();
        if event::is_key(event, 't') {
            return Some(Some(self.open_picker()));
        }
        if on_pending && event::is_key(event, 'd') {
            return Some(self.drop_pending());
        }
        if event::is_key(event, '+') {
            // A new file goes where the cursor is; a draft brings back only
            // what was typed, not the directory it was started in.
            let dir = self.target_dir();
            self.editor = Some(match self.pending.draft.clone() {
                Some(d) if d.editing.is_none() => PendingEditor::from_draft(Draft { dir, ..d }),
                _ => PendingEditor::new(dir),
            });
            return Some(None);
        }
        if on_pending && (event::is_key(event, 'e') || event::is_enter(event)) {
            self.open_editor();
            return Some(None);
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
            self.pending_line(),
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

    fn pending_line(&self) -> Line<'static> {
        let unassigned = self.pending.unassigned().count();
        let assigned = self.pending.items.len() - unassigned;
        let mut spans = vec![Span::styled(
            "Pending: ",
            Style::default().fg(Color::Yellow),
        )];
        if unassigned > 0 {
            spans.push(Span::styled(
                format!("{unassigned} to assign — t: hand them to a thread"),
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            ));
        } else {
            spans.push(Span::raw(
                "+ on a directory queues a new file for a council to write",
            ));
        }
        if assigned > 0 {
            spans.push(Span::styled(
                format!("   ({assigned} assigned: {})", self.threads_summary()),
                Style::default().fg(Color::DarkGray),
            ));
        }
        if let Some(d) = &self.pending.draft {
            let what = if d.name.trim().is_empty() {
                "untitled"
            } else {
                d.name.trim()
            };
            spans.push(Span::styled(
                format!("   draft: {what} (+ resumes)"),
                Style::default().fg(Color::DarkGray),
            ));
        }
        Line::from(spans)
    }

    /// The subjects of the threads the queued files are assigned to, unique and
    /// comma-joined, so the header shows where the plans landed.
    fn threads_summary(&self) -> String {
        let mut subjects: Vec<String> = self
            .pending
            .items
            .iter()
            .filter_map(|i| i.thread.as_ref())
            .map(|tid| {
                self.store
                    .load(tid)
                    .map(|t| t.subject.clone())
                    .unwrap_or_else(|| tid.to_string())
            })
            .collect();
        subjects.sort();
        subjects.dedup();
        subjects.join(", ")
    }

    fn pending_item(&self, row: &Row, selected: bool) -> ListItem<'static> {
        let queued = self.pending.items.iter().find(|i| i.path == row.rel);
        let anchor = self.anchor(&row.rel);
        let name = match row.rel.strip_prefix(&format!("{anchor}/")) {
            Some(n) if anchor != WHOLE => n.to_string(),
            _ => row.rel.clone(),
        };
        let (name, thread) = match queued {
            Some(i) if i.dir => (format!("{name}/"), i.thread.as_ref()),
            Some(i) => (name, i.thread.as_ref()),
            None => (name, None),
        };
        let state = match thread {
            Some(tid) => {
                let subject = self
                    .store
                    .load(tid)
                    .map(|t| t.subject.clone())
                    .unwrap_or_else(|| tid.to_string());
                format!("→ {subject}")
            }
            None => "pending".to_string(),
        };
        let spec = queued
            .map(|i| i.spec.lines().next().unwrap_or_default().to_string())
            .unwrap_or_default();
        let style = Style::default()
            .fg(Color::Yellow)
            .add_modifier(if selected {
                Modifier::BOLD
            } else {
                Modifier::empty()
            });
        ListItem::new(Line::from(vec![
            Span::raw(if selected { "▸" } else { " " }),
            Span::raw("  ".repeat(row.depth)),
            Span::styled("✚   ", Style::default().fg(Color::Yellow)),
            Span::styled(name, style),
            Span::styled(
                format!("  {state}  {}", super::common::truncate(&spec, 50)),
                Style::default().fg(Color::DarkGray),
            ),
        ]))
    }

    fn row_item(&self, row: &Row, selected: bool) -> ListItem<'static> {
        if row.pending {
            return self.pending_item(row, selected);
        }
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
                ("+", "New file"),
                ("e/d", "Edit/drop"),
                ("t", "To thread"),
                ("X", "Clear plan"),
                ("a/n", "Share all/none"),
            ]
        };
        render_key_hints(frame, area, hints);
    }
}

impl View for WorkspaceView {
    fn captures_input(&self) -> bool {
        self.typing || self.editor.is_some() || self.picker.is_some()
    }

    fn update(&mut self, app_event: &AppEvent) -> Option<ViewAction> {
        let AppEvent::Terminal(event) = app_event else {
            return None;
        };
        if let Some(action) = self.update_overlay(event) {
            return action;
        }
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
        if let Some(action) = self.update_reset(event) {
            return action;
        }
        if let Some(action) = self.update_pending(event) {
            return action;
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
            Constraint::Length(5),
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
        if let Some(editor) = &self.editor {
            editor.draw(frame, area);
        }
        if let Some(picker) = self.picker.as_mut() {
            picker.draw(frame, area);
        }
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

    fn view_with_threads(d: &tempfile::TempDir, threads: &tempfile::TempDir) -> WorkspaceView {
        WorkspaceView::with_store(
            d.path().to_path_buf(),
            ThreadStore::with_dir(threads.path().to_path_buf()),
        )
    }

    fn type_(v: &mut WorkspaceView, s: &str) {
        for c in s.chars() {
            v.update(&key(KeyCode::Char(c)));
        }
    }

    fn ctrl_s() -> AppEvent {
        AppEvent::Terminal(Event::Key(KeyEvent {
            code: KeyCode::Char('s'),
            modifiers: KeyModifiers::CONTROL,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        }))
    }

    #[test]
    fn plus_queues_files_under_the_selected_directory_repeatedly() {
        let d = tree();
        let th = tempfile::tempdir().unwrap();
        let mut v = view_with_threads(&d, &th);
        select(&mut v, "src");
        v.update(&key(KeyCode::Char('+')));
        assert!(v.captures_input());
        type_(&mut v, "new/mod.rs");
        v.update(&key(KeyCode::Enter));
        type_(&mut v, "the module");
        let a = v.update(&ctrl_s());
        assert!(
            matches!(a, Some(ViewAction::SetStatus(_, StatusLevel::Success))),
            "{a:?}"
        );
        assert!(!v.captures_input());
        // Shown under src/, selected, and saved.
        assert_eq!(v.rows[v.list.selected].rel, "src/new/mod.rs");
        assert!(v.rows[v.list.selected].pending);
        // Again, a directory this time.
        v.update(&key(KeyCode::Char('+')));
        type_(&mut v, "fixtures/");
        v.update(&key(KeyCode::Enter));
        let saved = PendingFiles::load(d.path());
        let paths: Vec<_> = saved
            .items
            .iter()
            .map(|i| (i.path.as_str(), i.dir))
            .collect();
        assert_eq!(paths, [("src/new/mod.rs", false), ("src/fixtures", true)]);
        assert_eq!(saved.items[0].spec, "the module");
    }

    #[test]
    fn a_refused_name_keeps_the_editor_open() {
        let d = tree();
        let th = tempfile::tempdir().unwrap();
        let mut v = view_with_threads(&d, &th);
        v.update(&key(KeyCode::Char('+')));
        type_(&mut v, "../escape.rs");
        let a = v.update(&ctrl_s());
        assert!(matches!(
            a,
            Some(ViewAction::SetStatus(_, StatusLevel::Error))
        ));
        assert!(v.editor.is_some());
        assert!(PendingFiles::load(d.path()).items.is_empty());
    }

    #[test]
    fn pending_files_are_edited_and_dropped() {
        let d = tree();
        let th = tempfile::tempdir().unwrap();
        let mut v = view_with_threads(&d, &th);
        select(&mut v, "docs");
        v.update(&key(KeyCode::Char('+')));
        type_(&mut v, "a.md");
        v.update(&ctrl_s());
        v.update(&key(KeyCode::Char('e')));
        type_(&mut v, "more");
        v.update(&ctrl_s());
        assert_eq!(PendingFiles::load(d.path()).items[0].spec, "more");
        assert_eq!(PendingFiles::load(d.path()).items[0].path, "docs/a.md");
        v.update(&key(KeyCode::Char('d')));
        assert!(PendingFiles::load(d.path()).items.is_empty());
        assert!(!v.rows.iter().any(|r| r.pending));
    }

    #[test]
    fn t_assigns_pending_files_to_a_new_thread_and_opens_it() {
        let d = tree();
        let th = tempfile::tempdir().unwrap();
        let mut v = view_with_threads(&d, &th);
        let a = v.update(&key(KeyCode::Char('t')));
        assert!(matches!(a, Some(ViewAction::SetStatus(m, _)) if m.contains("Nothing pending")));
        v.update(&key(KeyCode::Char('+')));
        type_(&mut v, "notes.md");
        v.update(&ctrl_s());
        v.update(&key(KeyCode::Char('t')));
        assert!(v.picker.is_some());
        let a = v.update(&key(KeyCode::Enter)); // ＋ New thread
        let Some(ViewAction::Push(ViewId::Thread { id: Some(id) })) = a else {
            panic!("expected the thread to open, got {a:?}");
        };
        let store = ThreadStore::with_dir(th.path().to_path_buf());
        assert_eq!(store.load(&id).unwrap().subject, "Write notes.md");
        assert_eq!(PendingFiles::load(d.path()).for_thread(&id).count(), 1);
    }

    #[test]
    fn t_assigns_to_an_existing_thread() {
        let d = tree();
        let th = tempfile::tempdir().unwrap();
        let store = ThreadStore::with_dir(th.path().to_path_buf());
        let existing = Thread::new("Old talk");
        store.save(&existing).unwrap();
        let mut v = view_with_threads(&d, &th);
        v.update(&key(KeyCode::Char('+')));
        type_(&mut v, "x.rs");
        v.update(&ctrl_s());
        v.update(&key(KeyCode::Char('t')));
        v.update(&key(KeyCode::Down));
        let a = v.update(&key(KeyCode::Enter));
        assert_eq!(
            a,
            Some(ViewAction::Push(ViewId::Thread {
                id: Some(existing.id.clone())
            }))
        );
        assert_eq!(
            PendingFiles::load(d.path())
                .for_thread(&existing.id)
                .count(),
            1
        );
    }

    #[test]
    fn assigned_plans_show_their_thread_subject() {
        let d = tree();
        let th = tempfile::tempdir().unwrap();
        let store = ThreadStore::with_dir(th.path().to_path_buf());
        let mut thread = Thread::new("Audit the repos");
        thread.reply(None, "user", "audit these");
        store.save(&thread).unwrap();
        let mut queue = PendingFiles::default();
        queue.add(d.path(), "results/audit.md", "the spec").unwrap();
        queue.assign_unassigned(&thread.id);
        queue.save(d.path()).unwrap();

        let v = view_with_threads(&d, &th);
        assert_eq!(v.threads_summary(), "Audit the repos");
    }

    #[test]
    fn esc_keeps_the_draft_and_plus_resumes_it_even_after_a_restart() {
        let d = tree();
        let th = tempfile::tempdir().unwrap();
        let mut v = view_with_threads(&d, &th);
        select(&mut v, "src");
        v.update(&key(KeyCode::Char('+')));
        type_(&mut v, "half.rs");
        v.update(&key(KeyCode::Enter));
        type_(&mut v, "half a spec");
        let a = v.update(&key(KeyCode::Esc));
        assert!(
            matches!(a, Some(ViewAction::SetStatus(ref m, _)) if m.contains("half.rs")),
            "{a:?}"
        );
        assert!(v.editor.is_none());
        // A fresh view (as after a restart) resumes it on +.
        let mut v = view_with_threads(&d, &th);
        select(&mut v, "src");
        v.update(&key(KeyCode::Char('+')));
        type_(&mut v, " more");
        v.update(&ctrl_s());
        let saved = PendingFiles::load(d.path());
        assert_eq!(saved.items[0].path, "src/half.rs");
        assert_eq!(saved.items[0].spec, "half a spec more");
        assert!(saved.draft.is_none());
    }

    #[test]
    fn a_resumed_draft_goes_in_the_directory_selected_now() {
        let d = tree();
        let th = tempfile::tempdir().unwrap();
        let mut v = view_with_threads(&d, &th);
        select(&mut v, "src");
        v.update(&key(KeyCode::Char('+')));
        type_(&mut v, "moved.md");
        v.update(&key(KeyCode::Esc));
        select(&mut v, "docs");
        v.update(&key(KeyCode::Char('+')));
        assert_eq!(v.editor.as_ref().unwrap().dir, "docs");
        v.update(&ctrl_s());
        assert_eq!(PendingFiles::load(d.path()).items[0].path, "docs/moved.md");
    }

    #[test]
    fn files_of_a_thread_left_unsent_come_back_to_assign() {
        let d = tree();
        let th = tempfile::tempdir().unwrap();
        let mut v = view_with_threads(&d, &th);
        v.update(&key(KeyCode::Char('+')));
        type_(&mut v, "notes.md");
        v.update(&ctrl_s());
        v.update(&key(KeyCode::Char('t')));
        v.update(&key(KeyCode::Enter)); // new thread, then Esc out of it unsent
        let v = view_with_threads(&d, &th);
        assert_eq!(v.pending.unassigned().count(), 1);
        assert_eq!(PendingFiles::load(d.path()).unassigned().count(), 1);
    }

    #[test]
    fn x_twice_clears_the_plan() {
        let d = tree();
        let th = tempfile::tempdir().unwrap();
        let mut v = view_with_threads(&d, &th);
        v.update(&key(KeyCode::Char('+')));
        type_(&mut v, "a.md");
        v.update(&ctrl_s());
        v.update(&key(KeyCode::Char('+')));
        type_(&mut v, "draft");
        v.update(&key(KeyCode::Esc));
        let shift_x = AppEvent::Terminal(Event::Key(KeyEvent {
            code: KeyCode::Char('X'),
            modifiers: KeyModifiers::SHIFT,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        }));
        let a = v.update(&shift_x);
        assert!(
            matches!(a, Some(ViewAction::SetStatus(ref m, _)) if m.contains("2 planned")),
            "{a:?}"
        );
        // Another key disarms it.
        v.update(&key(KeyCode::Down));
        v.update(&shift_x);
        assert_eq!(PendingFiles::load(d.path()).items.len(), 1);
        v.update(&shift_x);
        let left = PendingFiles::load(d.path());
        assert!(left.items.is_empty() && left.draft.is_none());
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
