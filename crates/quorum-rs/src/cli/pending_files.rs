//! Files the operator asks a deliberation to write.
//!
//! In the TUI's Workspace tab the operator queues *pending* files (a path and
//! a spec of what goes in it) and directories, then assigns them to a thread.
//! The thread's next deliberation is told what to write and offered
//! `workspace_write_file`. Every agent's writes are staged here, per agent;
//! when the job completes, the winning proposal's author's staged files are
//! created on disk. Only the queued paths can be written, and only when nothing
//! exists there yet: writing creates files, it never edits one.
//!
//! The queue is kept in `.quorum/pending.yml` under the workspace directory, so
//! it survives a restart of the TUI.

use std::collections::{BTreeMap, HashMap};
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::agents::UserToolDefinition;
use crate::cli::local_tools::SETTINGS_DIR;

/// The queue file inside [`SETTINGS_DIR`].
pub const PENDING_FILE: &str = "pending.yml";
/// The write tool's name, as offered (agents see it `user_`-prefixed).
pub const WRITE_FILE: &str = "workspace_write_file";
/// The largest file an agent may write.
const MAX_WRITE_BYTES: usize = 1024 * 1024;

/// One queued file or directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingItem {
    /// Path relative to the workspace, `/`-separated, no trailing slash.
    pub path: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub dir: bool,
    /// What the file should hold, in the operator's words.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub spec: String,
    /// The thread it is assigned to; `None` until assigned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread: Option<String>,
}

/// The workspace's queue, as saved in `.quorum/pending.yml`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingFiles {
    #[serde(default)]
    pub items: Vec<PendingItem>,
    /// A file being written in the editor and not saved yet; kept so neither
    /// Esc nor a restart loses it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub draft: Option<Draft>,
}

/// The editor's unsaved name and spec.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Draft {
    /// The directory the name is relative to (`.` for the workspace).
    pub dir: String,
    /// The queued path being edited, `None` for a new file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub editing: Option<String>,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub spec: String,
}

impl PendingFiles {
    pub fn path(base: &Path) -> PathBuf {
        base.join(SETTINGS_DIR).join(PENDING_FILE)
    }

    /// The saved queue; empty when there is none or it cannot be read.
    pub fn load(base: &Path) -> Self {
        std::fs::read_to_string(Self::path(base))
            .ok()
            .and_then(|raw| serde_yaml::from_str(&raw).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, base: &Path) -> Result<(), String> {
        let path = Self::path(base);
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        }
        let body = serde_yaml::to_string(self).map_err(|e| e.to_string())?;
        std::fs::write(&path, body).map_err(|e| format!("{}: {e}", path.display()))
    }

    /// Queue a file (or, with a trailing `/`, a directory) at `raw`, relative to
    /// the workspace. Refused when the path is malformed, already exists on
    /// disk (a queued file is never overwritten), or is already queued.
    pub fn add(&mut self, base: &Path, raw: &str, spec: &str) -> Result<String, String> {
        let dir = raw.trim().ends_with('/');
        let path = normalize(raw)?;
        if base.join(&path).exists() {
            return Err(format!(
                "{path} already exists — only new files can be written"
            ));
        }
        if self.items.iter().any(|i| i.path == path) {
            return Err(format!("{path} is already pending"));
        }
        self.items.push(PendingItem {
            path: path.clone(),
            dir,
            spec: spec.trim().to_string(),
            thread: None,
        });
        Ok(path)
    }

    /// Change a queued item's spec.
    pub fn set_spec(&mut self, path: &str, spec: &str) {
        if let Some(i) = self.items.iter_mut().find(|i| i.path == path) {
            i.spec = spec.trim().to_string();
        }
    }

    pub fn remove(&mut self, path: &str) {
        self.items.retain(|i| i.path != path);
    }

    pub fn unassigned(&self) -> impl Iterator<Item = &PendingItem> {
        self.items.iter().filter(|i| i.thread.is_none())
    }

    pub fn for_thread<'a>(&'a self, thread: &'a str) -> impl Iterator<Item = &'a PendingItem> {
        self.items
            .iter()
            .filter(move |i| i.thread.as_deref() == Some(thread))
    }

    /// Forget everything planned: every queued item and the draft.
    pub fn clear(&mut self) {
        self.items.clear();
        self.draft = None;
    }

    /// Hand back to the queue the items of threads that never sent a turn
    /// (the thread was opened, then left without sending, or is gone);
    /// whether any were.
    pub fn release_unsent(&mut self, sent: impl Fn(&str) -> bool) -> bool {
        let mut released = false;
        for i in self.items.iter_mut() {
            if i.thread.as_deref().is_some_and(|t| !sent(t)) {
                i.thread = None;
                released = true;
            }
        }
        released
    }

    /// Assign every unassigned item to `thread`; how many were.
    pub fn assign_unassigned(&mut self, thread: &str) -> usize {
        let mut n = 0;
        for i in self.items.iter_mut().filter(|i| i.thread.is_none()) {
            i.thread = Some(thread.to_string());
            n += 1;
        }
        n
    }
}

/// A workspace-relative path in canonical `a/b/c` form, refusing absolute
/// paths, `..`, and anything that would leave the workspace or name the
/// settings directory.
pub fn normalize(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return Err("give a name".to_string());
    }
    let mut parts = Vec::new();
    for c in Path::new(trimmed).components() {
        match c {
            Component::Normal(p) => parts.push(p.to_string_lossy().into_owned()),
            Component::CurDir => {}
            _ => return Err(format!("{trimmed:?} must stay inside the workspace")),
        }
    }
    if parts.is_empty() {
        return Err("give a name".to_string());
    }
    if parts[0] == SETTINGS_DIR || parts.iter().any(|p| p == ".git") {
        return Err(format!("{trimmed:?} is not a place to write"));
    }
    Ok(parts.join("/"))
}

/// The instructions a thread's turn carries for its queued items.
pub fn manifest(items: &[PendingItem]) -> String {
    let mut out = String::from(
        "## Files to write\n\
         Create each file below by calling the `workspace_write_file` tool with its \
         exact path and its full content; directories are created for you. Only \
         these paths can be written, and only new files. What you write is staged: \
         the files are created from the winning proposal's writes once the \
         deliberation settles, so write your complete version of every file, and \
         say in your proposal what each one holds.\n",
    );
    for i in items {
        if i.dir {
            out.push_str(&format!("\n- `{}/` (directory)", i.path));
        } else if i.spec.is_empty() {
            out.push_str(&format!("\n- `{}`", i.path));
        } else {
            out.push_str(&format!(
                "\n- `{}`: {}",
                i.path,
                i.spec.replace('\n', "\n  ")
            ));
        }
    }
    out
}

/// What a job's write grant did when the job ended.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WriteReport {
    pub job_id: String,
    /// The agent whose writes were used.
    pub winner: Option<String>,
    pub written: Vec<String>,
    /// Paths not written, each with why.
    pub skipped: Vec<(String, String)>,
}

/// One job's permission to create its thread's queued items, and the writes
/// each agent has staged so far.
pub struct WriteGrant {
    base: PathBuf,
    files: Vec<String>,
    dirs: Vec<String>,
    /// agent id → path → content.
    staged: Mutex<HashMap<String, BTreeMap<String, String>>>,
}

impl WriteGrant {
    /// The grant for `thread`'s queued items; `None` when it has none.
    pub fn for_thread(base: &Path, thread: &str) -> Option<Self> {
        let queue = PendingFiles::load(base);
        let (dirs, files): (Vec<_>, Vec<_>) = queue.for_thread(thread).partition(|i| i.dir);
        if files.is_empty() && dirs.is_empty() {
            return None;
        }
        Some(Self {
            base: base.to_path_buf(),
            files: files.into_iter().map(|i| i.path.clone()).collect(),
            dirs: dirs.into_iter().map(|i| i.path.clone()).collect(),
            staged: Mutex::new(HashMap::new()),
        })
    }

    pub fn definition(&self) -> UserToolDefinition {
        let allowed = self
            .files
            .iter()
            .map(|f| format!("`{f}`"))
            .collect::<Vec<_>>()
            .join(", ");
        UserToolDefinition {
            name: WRITE_FILE.to_string(),
            description: format!(
                "Write a new file in the operator's workspace. Allowed paths: {allowed}. \
                 Pass the full content; calling again for the same path replaces your \
                 earlier version. Writes are staged and the winning proposal's are \
                 created when the deliberation settles; existing files are never \
                 overwritten."
            ),
            parameters: Some(json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "One of the allowed paths, exactly."
                    },
                    "content": {
                        "type": "string",
                        "description": "The file's complete content."
                    }
                },
                "required": ["path", "content"]
            })),
            strict: Some(false),
            ..Default::default()
        }
    }

    pub fn handles(tool_name: &str) -> bool {
        tool_name.strip_prefix("user_").unwrap_or(tool_name) == WRITE_FILE
    }

    /// Stage `agent`'s write; the answer the agent reads.
    pub fn stage(&self, agent: &str, arguments: &Value) -> String {
        let path = arguments.get("path").and_then(Value::as_str).map(normalize);
        let content = arguments.get("content").and_then(Value::as_str);
        let (path, content) = match (path, content) {
            (Some(Ok(p)), Some(c)) => (p, c),
            (Some(Err(e)), _) => return json!({ "error": e }).to_string(),
            _ => return json!({"error": "pass `path` and `content`"}).to_string(),
        };
        if !self.files.contains(&path) {
            return json!({
                "error": format!("{path} is not one of the files to write"),
                "allowed": self.files,
            })
            .to_string();
        }
        if content.len() > MAX_WRITE_BYTES {
            return json!({"error": format!("over the {MAX_WRITE_BYTES}-byte limit")}).to_string();
        }
        let Ok(mut staged) = self.staged.lock() else {
            return json!({"error": "staging unavailable"}).to_string();
        };
        let mine = staged.entry(agent.to_string()).or_default();
        mine.insert(path.clone(), content.to_string());
        let missing: Vec<&String> = self
            .files
            .iter()
            .filter(|f| !mine.contains_key(*f))
            .collect();
        json!({
            "staged": path,
            "bytes": content.len(),
            "still_to_write": missing,
        })
        .to_string()
    }

    /// Write the queued directories and `winner`'s staged files. A file that is
    /// created leaves the queue; the rest stay cached for the next job.
    pub fn materialize(&self, job_id: &str, winner: Option<&str>) -> WriteReport {
        let mut report = WriteReport {
            job_id: job_id.to_string(),
            winner: winner.map(str::to_string),
            ..Default::default()
        };
        let staged = self
            .staged
            .lock()
            .ok()
            .and_then(|s| winner.and_then(|w| find_agent(&s, w).cloned()))
            .unwrap_or_default();
        for d in &self.dirs {
            match std::fs::create_dir_all(self.base.join(d)) {
                Ok(()) => report.written.push(format!("{d}/")),
                Err(e) => report.skipped.push((d.clone(), e.to_string())),
            }
        }
        let mut created: Vec<String> = Vec::new();
        for f in &self.files {
            match staged.get(f) {
                Some(content) => match create_new(&self.base.join(f), content) {
                    Ok(()) => {
                        report.written.push(f.clone());
                        created.push(f.clone());
                    }
                    Err(e) => report.skipped.push((f.clone(), e)),
                },
                None => report
                    .skipped
                    .push((f.clone(), "the winning proposal did not write it".into())),
            }
        }
        // A created file's plan is done with; the rest stay assigned so a
        // direct reply to the thread re-attempts them.
        self.forget_written(&created);
        report
    }

    /// Drop the created files from the queue, leaving the uncreated plans
    /// assigned to their thread.
    fn forget_written(&self, created: &[String]) {
        if created.is_empty() {
            return;
        }
        let mut queue = PendingFiles::load(&self.base);
        let before = queue.items.len();
        queue.items.retain(|i| !created.contains(&i.path));
        if queue.items.len() != before
            && let Err(e) = queue.save(&self.base)
        {
            tracing::warn!(error = %e, "pending queue not updated");
        }
    }
}

/// An agent's staged writes, matching the winner's id exactly or by the part
/// before an `@` (a credential name is `{agent_id}@{display_name}`).
fn find_agent<'a>(
    staged: &'a HashMap<String, BTreeMap<String, String>>,
    winner: &str,
) -> Option<&'a BTreeMap<String, String>> {
    let bare = |s: &str| s.split('@').next().unwrap_or(s).to_string();
    staged.get(winner).or_else(|| {
        staged
            .iter()
            .find(|(k, _)| bare(k) == bare(winner))
            .map(|(_, v)| v)
    })
}

/// Write `content` to a path that must not exist yet, creating its parents.
fn create_new(path: &Path, content: &str) -> Result<(), String> {
    use std::io::Write;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::AlreadyExists => "it exists; not overwritten".to_string(),
            _ => e.to_string(),
        })?;
    f.write_all(content.as_bytes()).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn queued(base: &Path) -> PendingFiles {
        let mut q = PendingFiles::default();
        q.add(base, "src/new/mod.rs", "the module").unwrap();
        q.add(base, "docs/guide/", "").unwrap();
        q
    }

    #[test]
    fn normalizes_and_refuses_escapes() {
        assert_eq!(normalize("./src//a.rs").unwrap(), "src/a.rs");
        assert_eq!(normalize("docs/new/").unwrap(), "docs/new");
        for bad in [
            "",
            "/etc/x",
            "../x",
            "a/../../x",
            ".quorum/x",
            "a/.git/config",
        ] {
            assert!(normalize(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn queue_refuses_existing_and_duplicate_paths() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("there.rs"), "").unwrap();
        let mut q = queued(d.path());
        assert!(
            q.add(d.path(), "there.rs", "")
                .unwrap_err()
                .contains("exists")
        );
        assert!(
            q.add(d.path(), "src/new/mod.rs", "")
                .unwrap_err()
                .contains("pending")
        );
        assert!(q.items[1].dir);
    }

    #[test]
    fn queue_round_trips_and_assigns() {
        let d = tempfile::tempdir().unwrap();
        let mut q = queued(d.path());
        assert_eq!(q.assign_unassigned("thread-1"), 2);
        q.add(d.path(), "later.md", "").unwrap();
        q.save(d.path()).unwrap();
        let back = PendingFiles::load(d.path());
        assert_eq!(back, q);
        assert_eq!(back.for_thread("thread-1").count(), 2);
        assert_eq!(back.unassigned().count(), 1);
    }

    #[test]
    fn the_draft_survives_a_reload_and_clear_drops_everything() {
        let d = tempfile::tempdir().unwrap();
        let mut q = queued(d.path());
        q.draft = Some(Draft {
            dir: "src".into(),
            name: "half".into(),
            spec: "typed so far".into(),
            ..Default::default()
        });
        q.save(d.path()).unwrap();
        let mut back = PendingFiles::load(d.path());
        assert_eq!(back.draft.as_ref().unwrap().spec, "typed so far");
        back.clear();
        assert!(back.items.is_empty() && back.draft.is_none());
    }

    #[test]
    fn items_of_threads_that_never_sent_go_back_to_the_queue() {
        let d = tempfile::tempdir().unwrap();
        let mut q = queued(d.path());
        q.items[0].thread = Some("sent".into());
        q.items[1].thread = Some("left".into());
        assert!(q.release_unsent(|t| t == "sent"));
        assert_eq!(q.items[0].thread.as_deref(), Some("sent"));
        assert_eq!(q.items[1].thread, None);
        assert!(!q.release_unsent(|_| true));
    }

    #[test]
    fn manifest_lists_files_specs_and_directories() {
        let d = tempfile::tempdir().unwrap();
        let m = manifest(&queued(d.path()).items);
        assert!(m.contains("workspace_write_file"));
        assert!(m.contains("- `src/new/mod.rs`: the module"));
        assert!(m.contains("- `docs/guide/` (directory)"));
    }

    fn grant(d: &tempfile::TempDir) -> WriteGrant {
        let mut q = queued(d.path());
        q.assign_unassigned("t1");
        q.save(d.path()).unwrap();
        WriteGrant::for_thread(d.path(), "t1").unwrap()
    }

    #[test]
    fn no_grant_without_queued_items() {
        let d = tempfile::tempdir().unwrap();
        queued(d.path()).save(d.path()).unwrap(); // unassigned
        assert!(WriteGrant::for_thread(d.path(), "t1").is_none());
    }

    #[test]
    fn stages_only_queued_paths() {
        let d = tempfile::tempdir().unwrap();
        let g = grant(&d);
        let ok = g.stage("a1", &json!({"path": "src/new/mod.rs", "content": "x"}));
        assert!(ok.contains("\"staged\""), "{ok}");
        let other = g.stage("a1", &json!({"path": "src/lib.rs", "content": "x"}));
        assert!(other.contains("not one of the files"), "{other}");
        let escape = g.stage("a1", &json!({"path": "../x", "content": "x"}));
        assert!(escape.contains("error"), "{escape}");
        assert!(
            !d.path().join("src/new/mod.rs").exists(),
            "staging writes nothing"
        );
        assert!(WriteGrant::handles("user_workspace_write_file"));
    }

    #[test]
    fn materializes_the_winners_writes_and_removes_created_files() {
        let d = tempfile::tempdir().unwrap();
        let g = grant(&d);
        g.stage(
            "loser",
            &json!({"path": "src/new/mod.rs", "content": "bad"}),
        );
        g.stage(
            "winner",
            &json!({"path": "src/new/mod.rs", "content": "v1"}),
        );
        g.stage(
            "winner",
            &json!({"path": "src/new/mod.rs", "content": "v2"}),
        );
        let r = g.materialize("j", Some("winner@Display Name"));
        assert_eq!(r.written, ["docs/guide/", "src/new/mod.rs"]);
        assert!(r.skipped.is_empty(), "{:?}", r.skipped);
        assert_eq!(
            std::fs::read_to_string(d.path().join("src/new/mod.rs")).unwrap(),
            "v2"
        );
        assert!(d.path().join("docs/guide").is_dir());
        // The created file left the queue; the directory stays assigned.
        let items = PendingFiles::load(d.path()).items;
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].path, "docs/guide");
        assert_eq!(items[0].thread.as_deref(), Some("t1"));
    }

    #[test]
    fn never_overwrites_an_existing_file_and_keeps_its_plan() {
        let d = tempfile::tempdir().unwrap();
        let g = grant(&d);
        g.stage("w", &json!({"path": "src/new/mod.rs", "content": "new"}));
        std::fs::create_dir_all(d.path().join("src/new")).unwrap();
        std::fs::write(d.path().join("src/new/mod.rs"), "mine").unwrap();
        let r = g.materialize("j", Some("w"));
        assert_eq!(r.skipped[0].0, "src/new/mod.rs");
        assert!(r.skipped[0].1.contains("not overwritten"));
        assert_eq!(
            std::fs::read_to_string(d.path().join("src/new/mod.rs")).unwrap(),
            "mine"
        );
        // Not created → the plan stays cached, still assigned to its thread.
        let items = PendingFiles::load(d.path()).items;
        assert_eq!(items.len(), 2);
        assert!(items.iter().all(|i| i.thread.as_deref() == Some("t1")));

        let d2 = tempfile::tempdir().unwrap();
        let r2 = grant(&d2).materialize("j", Some("nobody"));
        assert!(r2.skipped[0].1.contains("did not write"));
    }
}
