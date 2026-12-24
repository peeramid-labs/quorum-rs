//! Read-only access to the directories the operator chose to share, offered to
//! a deliberation's agents as user tools and answered by this client.
//!
//! A remote deliberation cannot see the operator's checkout. Without these
//! tools an agent asked about "this codebase" spends its moves asking the
//! operator for files; with them it lists, greps and reads the shared tree
//! itself. The tools ride `POST /deliberation` as `user_tools`; each call lands
//! in the job's pending tool calls, and [`spawn_responder`] answers the ones
//! named here from disk while the job runs. Nothing is written, and nothing
//! outside a shared directory (after resolving symlinks) is read.
//!
//! What is shared is an allow-list kept in `.quorum/workspace.yml` under the
//! workspace directory (the working directory, or `QUORUM_LOCAL_TOOLS_ROOT`),
//! chosen in the TUI's Workspace tab. With no directory chosen the tools are
//! not offered. `QUORUM_LOCAL_TOOLS=0` turns them off regardless.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::agents::UserToolDefinition;
use crate::cli::pending_files::{WRITE_FILE, WriteGrant, WriteReport};
use crate::cli::remote::RemoteOrchestrator;
use crate::request::DeliberationRequest;
use crate::tools::{ScopedGrepTool, Tool};

#[path = "local_ast.rs"]
mod ast;
pub use ast::AST;

#[path = "local_git.rs"]
mod git;
pub use git::GIT;

/// List the shared tree.
pub const LIST_FILES: &str = "workspace_list_files";
pub const READ_FILE: &str = "workspace_read_file";
/// Regex search across the shared tree.
pub const GREP: &str = "workspace_grep";
/// fzf-style fuzzy lookup of file paths in the shared tree.
pub const FIND_FILES: &str = "workspace_find_files";

/// Directory holding this client's per-workspace settings.
pub const SETTINGS_DIR: &str = ".quorum";
/// The share settings file inside [`SETTINGS_DIR`].
pub const SHARE_FILE: &str = "workspace.yml";

/// The orchestrator refuses an answer over 32 KiB
/// (`user_tool_max_response_bytes`); stay under it with room for the markers.
const MAX_ANSWER_BYTES: usize = 30_000;
/// Lines a read returns when the agent names no range.
const DEFAULT_READ_LINES: usize = 400;
/// A file larger than this is not read at all.
const MAX_FILE_BYTES: u64 = 8 * 1024 * 1024;
/// Entries a listing returns at most.
const MAX_LIST_ENTRIES: usize = 800;
const DEFAULT_LIST_DEPTH: usize = 2;
const MAX_LIST_DEPTH: usize = 6;
/// Matches a fuzzy lookup returns by default, and at most.
const DEFAULT_FIND_LIMIT: usize = 30;
const MAX_FIND_LIMIT: usize = 200;
/// Files a fuzzy lookup scans at most.
const MAX_FIND_SCANNED: usize = 200_000;
/// How often a running job is asked for calls waiting on these tools.
const POLL_INTERVAL: Duration = Duration::from_millis(1000);

/// Directories never listed or searched: build output and VCS internals,
/// large and of no use to a reader of the code.
pub const SKIPPED_DIRS: &[&str] = &[
    ".git",
    "target",
    "node_modules",
    ".venv",
    "venv",
    "__pycache__",
    ".next",
    ".turbo",
    ".cache",
    SETTINGS_DIR,
];

/// File names never read, listed or searched, even inside a shared directory:
/// credentials a checkout tends to hold, which must not leave the machine
/// inside an answer.
const SECRET_FILES: &[&str] = &[
    ".env",
    ".env.*",
    "*.pem",
    "*.key",
    "*.p12",
    "*.pfx",
    "id_rsa*",
    "id_ed25519*",
    "id_ecdsa*",
    "*.creds",
    "*.seed",
    "*.token",
    ".netrc",
    ".npmrc",
    ".pypirc",
];

/// The directories a workspace shares with agents, as saved in
/// `.quorum/workspace.yml`. Paths are relative to the workspace directory;
/// `.` shares all of it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShareSettings {
    #[serde(default)]
    pub shared: Vec<String>,
}

impl ShareSettings {
    /// Where the settings of the workspace at `base` live.
    pub fn path(base: &Path) -> PathBuf {
        base.join(SETTINGS_DIR).join(SHARE_FILE)
    }

    /// The saved settings, `None` when the operator has never chosen.
    pub fn load(base: &Path) -> Option<Self> {
        let raw = std::fs::read_to_string(Self::path(base)).ok()?;
        match serde_yaml::from_str(&raw) {
            Ok(s) => Some(s),
            Err(e) => {
                tracing::warn!(error = %e, "unreadable {SETTINGS_DIR}/{SHARE_FILE}; nothing shared");
                Some(Self::default())
            }
        }
    }

    pub fn save(&self, base: &Path) -> Result<(), String> {
        let path = Self::path(base);
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        }
        let mut body = String::from(
            "# Directories agents may read during a deliberation, relative to this\n\
             # workspace. Chosen in `quorum tui` → Workspace. `.` shares all of it.\n",
        );
        body.push_str(&serde_yaml::to_string(self).map_err(|e| e.to_string())?);
        std::fs::write(&path, body).map_err(|e| format!("{}: {e}", path.display()))
    }
}

/// The workspace directory: `QUORUM_LOCAL_TOOLS_ROOT`, else the working directory.
pub fn workspace_base() -> Option<PathBuf> {
    match std::env::var_os("QUORUM_LOCAL_TOOLS_ROOT") {
        Some(r) if !r.is_empty() => Some(PathBuf::from(r)),
        _ => std::env::current_dir().ok(),
    }
}

fn disabled_by_env() -> bool {
    std::env::var("QUORUM_LOCAL_TOOLS")
        .map(|v| matches!(v.trim(), "0" | "false" | "off" | "no"))
        .unwrap_or(false)
}

/// Whether the operator should be asked what to share: tools are on and this
/// workspace has no saved choice yet.
pub fn share_unchosen() -> bool {
    !disabled_by_env() && workspace_base().is_some_and(|b| ShareSettings::load(&b).is_none())
}

/// The tools over a workspace's shared directories.
pub struct LocalTools {
    /// The workspace directory; answers show paths relative to it.
    base: PathBuf,
    /// The shared directories, canonical. Never empty.
    roots: Vec<PathBuf>,
    grep: ScopedGrepTool,
    /// Git repositories shared from their root, canonical.
    repos: Vec<PathBuf>,
}

impl LocalTools {
    /// Tools over `shared` (relative to `base`). Shared entries that do not
    /// resolve to a directory inside `base` are dropped; fails when none is left.
    pub fn new(base: &Path, shared: &[String]) -> Result<Self, String> {
        let base = base
            .canonicalize()
            .map_err(|e| format!("{}: {e}", base.display()))?;
        let mut roots: Vec<PathBuf> = Vec::new();
        for s in shared {
            match base.join(s).canonicalize() {
                Ok(p) if p.is_dir() && p.starts_with(&base) => {
                    if !roots.contains(&p) {
                        roots.push(p);
                    }
                }
                Ok(p) => {
                    tracing::warn!(dir = %p.display(), "shared entry is not a directory inside the workspace; skipped")
                }
                Err(e) => {
                    tracing::warn!(dir = %s, error = %e, "shared entry unresolvable; skipped")
                }
            }
        }
        // A directory already inside another shared one adds nothing.
        let all = roots.clone();
        roots.retain(|r| !all.iter().any(|o| o != r && r.starts_with(o)));
        if roots.is_empty() {
            return Err("no shared directory".to_string());
        }
        let grep = ScopedGrepTool::new(
            "quorum-local".to_string(),
            &roots
                .iter()
                .map(|r| r.display().to_string())
                .collect::<Vec<_>>(),
            64 * 1024,
            200,
            20,
        )?
        .with_excludes(SKIPPED_DIRS, SECRET_FILES);
        let repos = git::find_repos(&roots);
        Ok(Self {
            base,
            roots,
            grep,
            repos,
        })
    }

    /// Tools over the workspace's saved share; `None` when nothing is shared,
    /// or `QUORUM_LOCAL_TOOLS` turns them off.
    pub fn from_env() -> Option<Self> {
        if disabled_by_env() {
            return None;
        }
        let base = workspace_base()?;
        let settings = ShareSettings::load(&base)?;
        Self::new(&base, &settings.shared).ok()
    }

    /// The shared directories, relative to the workspace.
    pub fn shared(&self) -> Vec<String> {
        self.roots
            .iter()
            .map(|r| self.relative(r).into_owned())
            .collect()
    }

    /// The definitions sent as `user_tools`.
    pub fn definitions(&self) -> Vec<UserToolDefinition> {
        let shared = self
            .shared()
            .iter()
            .map(|s| {
                if s == "." {
                    "./".to_string()
                } else {
                    format!("{s}/")
                }
            })
            .collect::<Vec<_>>()
            .join(", ");
        let where_ = format!(
            "the operator's local checkout of the code under discussion (shared \
             directories: {shared})"
        );
        let mut grep_params = self.grep.schema().function.parameters;
        if let Some(desc) = grep_params
            .as_mut()
            .and_then(|p| p.pointer_mut("/properties/path/description"))
        {
            *desc = json!(
                "File or directory to search, relative to the workspace; omit for every shared directory."
            );
        }
        let mut defs = vec![
            UserToolDefinition {
                name: LIST_FILES.to_string(),
                description: format!(
                    "List files and directories in {where_}. Read-only, answered \
                     directly from disk — use it instead of asking the operator what \
                     files exist. Paths are relative to the workspace. Directories \
                     end in '/'; files show their size. Build output and VCS \
                     directories (.git, target, node_modules, …) are skipped."
                ),
                parameters: Some(json!({
                    "type": "object",
                    "properties": {
                        "path": {
                            "type": "string",
                            "description": "Directory relative to the workspace; omit \
                                            for every shared directory."
                        },
                        "depth": {
                            "type": "integer",
                            "description": format!(
                                "How many levels to descend (default \
                                 {DEFAULT_LIST_DEPTH}, max {MAX_LIST_DEPTH})."
                            )
                        }
                    }
                })),
                strict: Some(false),
                ..Default::default()
            },
            UserToolDefinition {
                name: READ_FILE.to_string(),
                description: format!(
                    "Read a file from {where_}. Read-only, answered directly from \
                     disk — use it to ground claims in the actual code instead of \
                     asking the operator to paste it. Lines come numbered; a read \
                     returns {DEFAULT_READ_LINES} lines unless you pass a range, and \
                     says where to continue when the file goes on."
                ),
                parameters: Some(json!({
                    "type": "object",
                    "properties": {
                        "path": {
                            "type": "string",
                            "description": "File path relative to the workspace."
                        },
                        "start_line": {
                            "type": "integer",
                            "description": "First line to return, 1-based (default 1)."
                        },
                        "max_lines": {
                            "type": "integer",
                            "description": format!(
                                "Lines to return (default {DEFAULT_READ_LINES})."
                            )
                        }
                    },
                    "required": ["path"]
                })),
                strict: Some(false),
                ..Default::default()
            },
            UserToolDefinition {
                name: FIND_FILES.to_string(),
                description: format!(
                    "Find files in {where_} by a fuzzy match on their path, as fzf \
                     does: the query's characters must appear in order, not \
                     together (\"clitui\" finds src/cli/tui/mod.rs). Read-only, \
                     answered directly from disk. Best matches first, paths relative \
                     to the workspace — use it to locate a file before reading it."
                ),
                parameters: Some(json!({
                    "type": "object",
                    "properties": {
                        "query": {
                            "type": "string",
                            "description": "Fuzzy query over file paths, e.g. \"authmw\" \
                                            or \"tui client\" (space-separated parts \
                                            must all match)."
                        },
                        "limit": {
                            "type": "integer",
                            "description": format!(
                                "Matches to return (default {DEFAULT_FIND_LIMIT}, \
                                 max {MAX_FIND_LIMIT})."
                            )
                        }
                    },
                    "required": ["query"]
                })),
                strict: Some(false),
                ..Default::default()
            },
            UserToolDefinition {
                name: GREP.to_string(),
                description: format!(
                    "Search {where_} with an extended regex (grep -rEn). Read-only, \
                     answered directly from disk. Returns 'path:line:text' matches, \
                     paths relative to the workspace, paginated with `offset`/`limit` \
                     (`next_offset`, `has_more` in the answer). Use `include` (e.g. \
                     \"*.rs\") to narrow by file name."
                ),
                parameters: grep_params,
                strict: Some(false),
                ..Default::default()
            },
        ];
        defs.extend(self.git_definition());
        defs.extend(self.ast_definition());
        defs
    }

    /// Whether a pending call's tool (as the agent named it, `user_`-prefixed
    /// or not) is one of these.
    pub fn handles(tool_name: &str) -> bool {
        matches!(
            tool_name.strip_prefix("user_").unwrap_or(tool_name),
            LIST_FILES | READ_FILE | GREP | FIND_FILES | GIT | AST
        )
    }

    /// Answer one call. Never fails: a bad argument or a refused path comes
    /// back as an `error` the agent can read and correct.
    pub async fn answer(&self, tool_name: &str, arguments: &Value) -> String {
        let answer = match tool_name.strip_prefix("user_").unwrap_or(tool_name) {
            LIST_FILES => self.list(arguments),
            READ_FILE => self.read(arguments),
            GREP => self.grep(arguments).await,
            FIND_FILES => self.find(arguments),
            GIT => self.git(arguments).await,
            AST => self.ast(arguments),
            other => Err(format!("unknown tool {other:?}")),
        };
        let text = answer.unwrap_or_else(|e| json!({ "error": e }).to_string());
        clip(text, MAX_ANSWER_BYTES)
    }

    /// Resolve an agent-given path (relative to the workspace), refusing
    /// anything outside every shared directory once symlinks are followed.
    fn resolve(&self, requested: &str) -> Result<PathBuf, String> {
        let requested = requested.trim();
        let rel = Path::new(requested);
        let joined = if rel.is_absolute() {
            rel.to_path_buf()
        } else {
            self.base.join(rel)
        };
        let canonical = joined
            .canonicalize()
            .map_err(|e| format!("{requested:?}: {e}"))?;
        if !self.roots.iter().any(|r| canonical.starts_with(r)) {
            return Err(format!(
                "{requested:?} is not in a shared directory ({})",
                self.shared().join(", ")
            ));
        }
        Ok(canonical)
    }

    fn relative<'a>(&self, path: &'a Path) -> std::borrow::Cow<'a, str> {
        match path.strip_prefix(&self.base) {
            Ok(p) if p.as_os_str().is_empty() => ".".into(),
            Ok(p) => p.to_string_lossy(),
            Err(_) => path.to_string_lossy(),
        }
    }

    fn list(&self, arguments: &Value) -> Result<String, String> {
        #[derive(Deserialize)]
        struct Args {
            #[serde(default)]
            path: Option<String>,
            #[serde(default)]
            depth: Option<usize>,
        }
        let args: Args =
            serde_json::from_value(arguments.clone()).map_err(|e| format!("arguments: {e}"))?;
        let dirs = match args
            .path
            .as_deref()
            .map(str::trim)
            .filter(|p| !p.is_empty())
        {
            Some(p) => vec![self.resolve(p)?],
            None => self.roots.clone(),
        };
        let depth = args
            .depth
            .unwrap_or(DEFAULT_LIST_DEPTH)
            .clamp(1, MAX_LIST_DEPTH);
        let mut text = String::new();
        let mut clipped = false;
        for dir in dirs {
            if !dir.is_dir() {
                return Err(format!("{} is not a directory", self.relative(&dir)));
            }
            let mut out = Vec::new();
            self.walk(&dir, depth, &mut out, &mut clipped);
            text.push_str(&format!(
                "{}/ ({} entries)\n",
                self.relative(&dir),
                out.len()
            ));
            text.push_str(&out.join("\n"));
            text.push('\n');
        }
        if clipped {
            text.push_str(&format!(
                "[stopped at {MAX_LIST_ENTRIES} entries — list a subdirectory or lower `depth`]"
            ));
        }
        Ok(text)
    }

    fn walk(&self, dir: &Path, depth: usize, out: &mut Vec<String>, clipped: &mut bool) {
        let Ok(read) = std::fs::read_dir(dir) else {
            return;
        };
        let mut entries: Vec<_> = read.filter_map(Result::ok).collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            if out.len() >= MAX_LIST_ENTRIES {
                *clipped = true;
                return;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            // `file_type` does not follow symlinks: a link is shown, never walked.
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let path = entry.path();
            if kind.is_dir() {
                if SKIPPED_DIRS.contains(&name.as_str()) {
                    continue;
                }
                out.push(format!("{}/", self.relative(&path)));
                if depth > 1 {
                    self.walk(&path, depth - 1, out, clipped);
                }
            } else if !is_secret(&name) {
                let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
                let link = if kind.is_symlink() { " (link)" } else { "" };
                out.push(format!("{}  {size}B{link}", self.relative(&path)));
            }
        }
    }

    fn read(&self, arguments: &Value) -> Result<String, String> {
        #[derive(Deserialize)]
        struct Args {
            path: String,
            #[serde(default)]
            start_line: Option<usize>,
            #[serde(default)]
            max_lines: Option<usize>,
        }
        let args: Args =
            serde_json::from_value(arguments.clone()).map_err(|e| format!("arguments: {e}"))?;
        let (rel, text) = self.load_text(&args.path)?;
        let start = args.start_line.unwrap_or(1).max(1);
        let want = args.max_lines.unwrap_or(DEFAULT_READ_LINES).max(1);
        numbered_lines(&rel, &text, start, want)
    }

    /// A shared, non-secret text file's workspace-relative path and contents.
    fn load_text(&self, requested: &str) -> Result<(String, String), String> {
        let path = self.resolve(requested)?;
        let rel = self.relative(&path).into_owned();
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if is_secret(&name) {
            return Err(format!("{rel} may hold credentials and is not shared"));
        }
        let meta = std::fs::metadata(&path).map_err(|e| format!("{rel}: {e}"))?;
        if !meta.is_file() {
            return Err(format!("{rel} is not a regular file"));
        }
        if meta.len() > MAX_FILE_BYTES {
            return Err(format!(
                "{rel} is {} bytes, over the {MAX_FILE_BYTES}-byte limit — grep it instead",
                meta.len()
            ));
        }
        let bytes = std::fs::read(&path).map_err(|e| format!("{rel}: {e}"))?;
        if bytes.iter().take(8192).any(|b| *b == 0) {
            return Err(format!("{rel} is binary ({} bytes)", bytes.len()));
        }
        Ok((rel, String::from_utf8_lossy(&bytes).into_owned()))
    }

    fn find(&self, arguments: &Value) -> Result<String, String> {
        use fuzzy_matcher::FuzzyMatcher;
        #[derive(Deserialize)]
        struct Args {
            query: String,
            #[serde(default)]
            limit: Option<usize>,
        }
        let args: Args =
            serde_json::from_value(arguments.clone()).map_err(|e| format!("arguments: {e}"))?;
        let parts: Vec<&str> = args.query.split_whitespace().collect();
        if parts.is_empty() {
            return Err("query is empty".to_string());
        }
        let limit = args
            .limit
            .unwrap_or(DEFAULT_FIND_LIMIT)
            .clamp(1, MAX_FIND_LIMIT);
        let matcher = fuzzy_matcher::skim::SkimMatcherV2::default();
        let (files, capped) = self.shared_files();
        // Every space-separated part must match; the scores add up.
        let mut scored: Vec<(i64, String)> = files
            .into_iter()
            .filter_map(|rel| {
                parts
                    .iter()
                    .map(|p| matcher.fuzzy_match(&rel, p))
                    .sum::<Option<i64>>()
                    .map(|score| (score, rel))
            })
            .collect();
        scored.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then(a.1.len().cmp(&b.1.len()))
                .then(a.1.cmp(&b.1))
        });
        let shown = if scored.len() > limit {
            format!(", best {limit} shown")
        } else {
            String::new()
        };
        let mut out = format!("{} file(s) match {:?}{shown}\n", scored.len(), args.query);
        for (_, rel) in scored.into_iter().take(limit) {
            out.push_str(&rel);
            out.push('\n');
        }
        if capped {
            out.push_str(&format!(
                "[scanned the first {MAX_FIND_SCANNED} files only — narrow with a path-like query]"
            ));
        }
        Ok(out)
    }

    /// Every file under the shared directories, relative to the workspace,
    /// up to [`MAX_FIND_SCANNED`]; `true` when the cap cut the walk short.
    fn shared_files(&self) -> (Vec<String>, bool) {
        let mut files = Vec::new();
        let mut stack: Vec<PathBuf> = self.roots.clone();
        while let Some(dir) = stack.pop() {
            let Ok(read) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in read.filter_map(Result::ok) {
                let name = entry.file_name().to_string_lossy().into_owned();
                match entry.file_type() {
                    Ok(t) if t.is_dir() => {
                        if !SKIPPED_DIRS.contains(&name.as_str()) {
                            stack.push(entry.path());
                        }
                    }
                    Ok(_) if !is_secret(&name) => {
                        if files.len() >= MAX_FIND_SCANNED {
                            return (files, true);
                        }
                        files.push(self.relative(&entry.path()).into_owned());
                    }
                    _ => {}
                }
            }
        }
        (files, false)
    }

    async fn grep(&self, arguments: &Value) -> Result<String, String> {
        let mut args = arguments.clone();
        // Agents name paths relative to the workspace, the grep tool relative
        // to each of its roots: hand it the resolved absolute path.
        if let Some(p) = args
            .get("path")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|p| !p.is_empty())
        {
            let resolved = self.resolve(p)?;
            args["path"] = json!(resolved.display().to_string());
        }
        let raw = self.grep.call(args).await.map_err(|e| e.to_string())?;
        // grep prints canonical paths; agents see them relative to the workspace.
        let mut prefix = self.base.display().to_string();
        prefix.push('/');
        Ok(raw.replace(&prefix, ""))
    }
}

/// `want` lines of `text` from `start` (1-based), numbered, filled up to the
/// answer budget line by line so long lines stop at a line boundary with a
/// continuation marker.
fn numbered_lines(rel: &str, text: &str, start: usize, want: usize) -> Result<String, String> {
    let lines: Vec<&str> = text.lines().collect();
    let total = lines.len();
    if start > total.max(1) {
        return Err(format!(
            "{rel} has {total} lines; start_line {start} is past the end"
        ));
    }
    let budget = MAX_ANSWER_BYTES - 400;
    let mut body = String::new();
    let mut end = start - 1;
    for (i, line) in lines.iter().enumerate().skip(start - 1).take(want) {
        let numbered = format!("{:>6}\t{line}\n", i + 1);
        if body.len() + numbered.len() > budget && end >= start {
            break;
        }
        body.push_str(&numbered);
        end = i + 1;
    }
    let mut out = format!("{rel} (lines {start}-{end} of {total})\n{body}");
    if end < total {
        out.push_str(&format!(
            "[{} more lines — continue with start_line {}]",
            total - end,
            end + 1
        ));
    }
    Ok(out)
}

fn is_secret(name: &str) -> bool {
    SECRET_FILES.iter().any(|pat| glob_match(pat, name))
}

/// `*` globs over a file name, enough for [`SECRET_FILES`].
fn glob_match(pattern: &str, name: &str) -> bool {
    let parts: Vec<&str> = pattern.split('*').collect();
    if parts.len() == 1 {
        return pattern == name;
    }
    let (first, last) = (parts[0], parts[parts.len() - 1]);
    if !name.starts_with(first) || name.len() < first.len() + last.len() {
        return false;
    }
    let mut rest = &name[first.len()..];
    for mid in &parts[1..parts.len() - 1] {
        match rest.find(mid) {
            Some(i) => rest = &rest[i + mid.len()..],
            None => return false,
        }
    }
    rest.ends_with(last)
}

/// Cut `text` to at most `max` bytes on a char boundary, saying so.
fn clip(mut text: String, max: usize) -> String {
    if text.len() <= max {
        return text;
    }
    let marker = "\n[answer cut at the 32 KiB tool-answer limit — narrow the request]";
    let mut cut = max - marker.len();
    while !text.is_char_boundary(cut) {
        cut -= 1;
    }
    text.truncate(cut);
    text.push_str(marker);
    text
}

/// Offer the tools on a request, beside whatever it already offers.
pub fn offer(req: &mut DeliberationRequest, tools: &LocalTools) {
    let defs = req.user_tools.get_or_insert_with(Vec::new);
    for def in tools.definitions() {
        if !defs.iter().any(|d| d.name == def.name) {
            defs.push(def);
        }
    }
}

/// Offer the workspace's shared directories on `req` when there are any
/// (see [`LocalTools::from_env`]); the tools to answer with, for [`answer_job`].
pub fn offer_from_env(req: &mut DeliberationRequest) -> Option<Arc<LocalTools>> {
    let tools = Arc::new(LocalTools::from_env()?);
    offer(req, &tools);
    Some(tools)
}

/// Answer `job_id`'s workspace calls with `tools`, when a request offered them.
pub fn answer_job(remote: &RemoteOrchestrator, job_id: &str, tools: Option<&Arc<LocalTools>>) {
    let tools = JobTools {
        read: tools.cloned(),
        write: None,
    };
    spawn_responder(remote.clone(), job_id.to_string(), tools, None);
}

/// The client-answered tools one job was offered.
#[derive(Clone, Default)]
pub struct JobTools {
    pub read: Option<Arc<LocalTools>>,
    pub write: Option<Arc<WriteGrant>>,
}

impl JobTools {
    /// Nothing for the client to answer: no responder is needed.
    pub fn is_empty(&self) -> bool {
        self.read.is_none() && self.write.is_none()
    }

    /// Offer them on `req`, beside whatever it already offers.
    pub fn offer(&self, req: &mut DeliberationRequest) {
        if let Some(r) = &self.read {
            offer(req, r);
        }
        if let Some(w) = &self.write {
            let defs = req.user_tools.get_or_insert_with(Vec::new);
            if !defs.iter().any(|d| d.name == WRITE_FILE) {
                defs.push(w.definition());
            }
        }
    }

    fn handles(&self, tool_name: &str) -> bool {
        (self.read.is_some() && LocalTools::handles(tool_name))
            || (self.write.is_some() && WriteGrant::handles(tool_name))
    }

    async fn answer(&self, call: &crate::agents::PendingToolCall) -> String {
        match (&self.write, &self.read) {
            (Some(w), _) if WriteGrant::handles(&call.tool_name) => {
                w.stage(&call.agent_id, &call.arguments)
            }
            (_, Some(r)) => r.answer(&call.tool_name, &call.arguments).await,
            _ => json!({"error": "tool not offered"}).to_string(),
        }
    }
}

/// Called once with what a job's write grant created.
pub type OnWritten = Box<dyn FnOnce(WriteReport) + Send>;

/// Jobs a responder is answering for, so re-attaching (a TUI reopened on a
/// running job) never starts a second one.
static ANSWERING: std::sync::LazyLock<std::sync::Mutex<HashSet<String>>> =
    std::sync::LazyLock::new(Default::default);

/// Answer the job's calls to `tools` until it ends; calls to other tools
/// (`ask_user`) are left for the operator. When the job had a write grant, its
/// winner's files are created at the end and `on_written` hears what happened.
/// `None` when a responder already answers this job.
pub fn spawn_responder(
    remote: RemoteOrchestrator,
    job_id: String,
    tools: JobTools,
    on_written: Option<OnWritten>,
) -> Option<tokio::task::JoinHandle<()>> {
    if tools.is_empty()
        || !ANSWERING
            .lock()
            .map(|mut set| set.insert(job_id.clone()))
            .unwrap_or(false)
    {
        return None;
    }
    Some(tokio::spawn(async move {
        let mut answered: HashSet<String> = HashSet::new();
        let mut tick: u32 = 0;
        let status = loop {
            tokio::time::sleep(POLL_INTERVAL).await;
            tick = tick.wrapping_add(1);
            answer_pending(&remote, &job_id, &tools, &mut answered).await;
            // Every few seconds, stop once the job has ended (or is gone).
            if tick % 5 == 0
                && let Some(status) = ended_status(&remote, &job_id).await
            {
                break status;
            }
        };
        // Calls made just before the end still get their answer.
        answer_pending(&remote, &job_id, &tools, &mut answered).await;
        if let Ok(mut set) = ANSWERING.lock() {
            set.remove(&job_id);
        }
        if let Some(grant) = tools.write {
            let report = finish_writes(&remote, &job_id, &status, &grant).await;
            if let Some(cb) = on_written {
                cb(report);
            }
        }
    }))
}

async fn answer_pending(
    remote: &RemoteOrchestrator,
    job_id: &str,
    tools: &JobTools,
    answered: &mut HashSet<String>,
) {
    let Ok(calls) = remote.pending_tool_calls(job_id).await else {
        return;
    };
    let fresh: Vec<_> = calls
        .into_iter()
        .filter(|c| tools.handles(&c.tool_name) && !answered.contains(&c.call_id))
        .collect();
    let replies = fresh.iter().map(|call| async move {
        let answer = tools.answer(call).await;
        if let Err(e) = remote
            .respond_to_tool_call(job_id, &call.call_id, &answer)
            .await
        {
            tracing::warn!(job_id, call_id = %call.call_id, error = %e, "local tool answer not delivered");
        }
        call.call_id.clone()
    });
    // A refused answer (already answered, expired) is not retried.
    answered.extend(futures_util::future::join_all(replies).await);
}

/// The job's status once it has ended (`gone` when the orchestrator no longer
/// knows it); `None` while it runs.
async fn ended_status(remote: &RemoteOrchestrator, job_id: &str) -> Option<String> {
    match remote.result(job_id).await {
        Ok(r) if job_ended(&r.status) => Some(r.status),
        Err(crate::cli::remote::RemoteError::ApiError { status: 404, .. }) => Some("gone".into()),
        _ => None,
    }
}

/// Create the winning proposal's files, when the job completed.
async fn finish_writes(
    remote: &RemoteOrchestrator,
    job_id: &str,
    status: &str,
    grant: &WriteGrant,
) -> WriteReport {
    if !status.trim().to_ascii_lowercase().starts_with("completed") {
        return WriteReport {
            job_id: job_id.to_string(),
            skipped: vec![(
                "*".into(),
                format!("the job ended {status}; nothing written"),
            )],
            ..Default::default()
        };
    }
    let winner = remote
        .details(job_id)
        .await
        .ok()
        .and_then(|d| d.final_result)
        .map(|r| r.author_agent_id);
    grant.materialize(job_id, winner.as_deref())
}

/// `completed`, or `failed: …`; anything else is still running.
fn job_ended(status: &str) -> bool {
    let s = status.trim().to_ascii_lowercase();
    s.starts_with("completed") || s.starts_with("failed") || s.starts_with("cancel")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("src/inner")).unwrap();
        std::fs::create_dir_all(root.join("private")).unwrap();
        std::fs::create_dir_all(root.join("target/debug")).unwrap();
        std::fs::write(root.join("src/lib.rs"), "fn alpha() {}\nfn beta() {}\n").unwrap();
        std::fs::write(root.join("src/inner/deep.rs"), "const GAMMA: u8 = 1;\n").unwrap();
        std::fs::write(root.join("src/.env"), "SECRET=fn alpha\n").unwrap();
        std::fs::write(root.join("private/notes.md"), "fn alpha private\n").unwrap();
        std::fs::write(root.join("target/debug/junk"), "fn alpha() {}\n").unwrap();
        dir
    }

    fn src_only(d: &tempfile::TempDir) -> LocalTools {
        LocalTools::new(d.path(), &["src".to_string()]).unwrap()
    }

    #[test]
    fn names_avoid_the_orchestrators_builtin_tools() {
        let d = tree();
        let tools = src_only(&d);
        let builtin = [
            "read_proposal",
            "read_critiques",
            "read_own_proposal",
            "list_files",
            "read_file",
            "write_file",
            "execute_command",
        ];
        for def in tools.definitions() {
            assert!(!builtin.contains(&def.name.as_str()), "{}", def.name);
            assert!(def.name.chars().all(|c| c.is_alphanumeric() || c == '_'));
            assert!(LocalTools::handles(&def.name));
            assert!(LocalTools::handles(&format!("user_{}", def.name)));
            assert!(def.description.contains("src/"), "{}", def.description);
        }
        assert!(!LocalTools::handles("user_ask_user"));
    }

    #[test]
    fn nothing_shared_is_no_tools() {
        let d = tree();
        assert!(LocalTools::new(d.path(), &[]).is_err());
        assert!(LocalTools::new(d.path(), &["missing".into(), "../".into()]).is_err());
        let nested = LocalTools::new(d.path(), &["src".into(), "src/inner".into()]).unwrap();
        assert_eq!(nested.shared(), ["src"]);
    }

    #[test]
    fn settings_round_trip_and_unchosen_is_none() {
        let d = tempfile::tempdir().unwrap();
        assert_eq!(ShareSettings::load(d.path()), None);
        let s = ShareSettings {
            shared: vec!["src".into(), "docs".into()],
        };
        s.save(d.path()).unwrap();
        assert!(d.path().join(".quorum/workspace.yml").is_file());
        assert_eq!(ShareSettings::load(d.path()), Some(s));
    }

    #[tokio::test]
    async fn reads_numbered_lines_by_range() {
        let d = tree();
        let tools = src_only(&d);
        let out = tools
            .answer(
                "user_workspace_read_file",
                &json!({"path": "src/lib.rs", "start_line": 2}),
            )
            .await;
        assert!(out.starts_with("src/lib.rs (lines 2-2 of 2)"), "{out}");
        assert!(out.contains("     2\tfn beta() {}"), "{out}");
        assert!(!out.contains("alpha"), "{out}");
    }

    #[tokio::test]
    async fn long_files_say_where_to_continue() {
        let d = tree();
        let body: String = (1..=1000).map(|i| format!("line {i}\n")).collect();
        std::fs::write(d.path().join("src/big.txt"), body).unwrap();
        let tools = src_only(&d);
        let out = tools
            .answer(READ_FILE, &json!({"path": "src/big.txt"}))
            .await;
        assert!(
            out.contains(&format!("lines 1-{DEFAULT_READ_LINES} of 1000")),
            "{out}"
        );
        assert!(out.contains(&format!(
            "continue with start_line {}",
            DEFAULT_READ_LINES + 1
        )));
        assert!(out.len() <= MAX_ANSWER_BYTES);
    }

    #[tokio::test]
    async fn refuses_unshared_paths_and_secrets() {
        let d = tree();
        let tools = src_only(&d);
        for path in ["private/notes.md", "../../etc/passwd", "/etc/hosts"] {
            let out = tools.answer(READ_FILE, &json!({ "path": path })).await;
            assert!(out.contains("error"), "{path}: {out}");
            assert!(!out.contains("private\n"), "{out}");
        }
        let out = tools.answer(READ_FILE, &json!({"path": "src/.env"})).await;
        assert!(out.contains("credentials"), "{out}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn refuses_a_symlink_out_of_the_share() {
        let d = tree();
        std::os::unix::fs::symlink(
            d.path().join("private/notes.md"),
            d.path().join("src/link.md"),
        )
        .unwrap();
        let tools = src_only(&d);
        let out = tools
            .answer(READ_FILE, &json!({"path": "src/link.md"}))
            .await;
        assert!(out.contains("not in a shared directory"), "{out}");
    }

    #[tokio::test]
    async fn lists_only_shared_directories() {
        let d = tree();
        let tools = src_only(&d);
        let out = tools.answer(LIST_FILES, &json!({"depth": 3})).await;
        assert!(out.starts_with("src/"), "{out}");
        assert!(out.contains("src/inner/deep.rs"), "{out}");
        assert!(!out.contains("private"), "{out}");
        assert!(!out.contains(".env"), "{out}");
        let shallow = tools.answer(LIST_FILES, &json!({"depth": 1})).await;
        assert!(!shallow.contains("deep.rs"), "{shallow}");
        let refused = tools.answer(LIST_FILES, &json!({"path": "private"})).await;
        assert!(refused.contains("error"), "{refused}");
    }

    #[tokio::test]
    async fn whole_workspace_share_still_skips_build_output() {
        let d = tree();
        let tools = LocalTools::new(d.path(), &[".".into()]).unwrap();
        let out = tools.answer(LIST_FILES, &json!({"depth": 3})).await;
        assert!(out.contains("private/notes.md"), "{out}");
        assert!(!out.contains("target"), "{out}");
    }

    #[tokio::test]
    async fn greps_shared_directories_with_relative_paths() {
        let d = tree();
        let tools = src_only(&d);
        let out = tools
            .answer(GREP, &json!({"pattern": "fn alpha", "limit": 50}))
            .await;
        assert!(out.contains("src/lib.rs:1:fn alpha"), "{out}");
        assert!(!out.contains("private"), "{out}");
        assert!(!out.contains("target/"), "{out}");
        assert!(!out.contains(".env"), "{out}");
        assert!(!out.contains(&d.path().display().to_string()), "{out}");
        let scoped = tools
            .answer(GREP, &json!({"pattern": "GAMMA", "path": "src/inner"}))
            .await;
        assert!(scoped.contains("src/inner/deep.rs:1:"), "{scoped}");
        let refused = tools
            .answer(GREP, &json!({"pattern": "alpha", "path": "private"}))
            .await;
        assert!(refused.contains("not in a shared directory"), "{refused}");
    }

    #[tokio::test]
    async fn finds_files_fuzzily_in_shared_directories_only() {
        let d = tree();
        let tools = src_only(&d);
        let out = tools
            .answer("user_workspace_find_files", &json!({"query": "indeep"}))
            .await;
        assert!(out.starts_with("1 file(s)"), "{out}");
        assert!(out.contains("src/inner/deep.rs"), "{out}");
        let all = tools.answer(FIND_FILES, &json!({"query": "rs"})).await;
        assert!(
            all.contains("src/lib.rs") && all.contains("src/inner/deep.rs"),
            "{all}"
        );
        // Unshared, build output and secrets never match.
        for q in ["notes", "junk", "env"] {
            let out = tools.answer(FIND_FILES, &json!({ "query": q })).await;
            assert!(out.starts_with("0 file(s)"), "{q}: {out}");
        }
        // Space-separated parts must all match.
        let both = tools.answer(FIND_FILES, &json!({"query": "src lib"})).await;
        assert!(
            both.contains("src/lib.rs") && !both.contains("deep"),
            "{both}"
        );
        let limited = tools
            .answer(FIND_FILES, &json!({"query": "s", "limit": 1}))
            .await;
        assert!(limited.contains("best 1 shown"), "{limited}");
    }

    #[tokio::test]
    async fn responder_answers_workspace_calls_and_leaves_ask_user() {
        use wiremock::matchers::{body_string_contains, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let d = tree();
        let server = MockServer::start().await;
        let call = |id: &str, tool: &str, args: Value| {
            json!({
                "call_id": id, "job_id": "job-1", "agent_id": "a", "tool_name": tool,
                "arguments": args, "round": 1, "phase": "Proposing",
                "status": "Pending", "created_at": 0
            })
        };
        Mock::given(method("GET"))
            .and(path("/deliberation/job-1/tool-calls"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "tool_calls": [
                    call("c1", "user_workspace_read_file", json!({"path": "src/lib.rs"})),
                    call("c2", "user_ask_user", json!({"question": "?"})),
                ]
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/deliberation/job-1/tool-calls/c1"))
            .and(body_string_contains("fn alpha"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"ok": true})))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/deliberation/job-1/tool-calls/c2"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&server)
            .await;

        let remote = RemoteOrchestrator::new(&server.uri(), "tok").unwrap();
        let tools = JobTools {
            read: Some(Arc::new(src_only(&d))),
            write: None,
        };
        let handle = spawn_responder(remote.clone(), "job-1".into(), tools.clone(), None).unwrap();
        // A second responder for the same job is refused.
        assert!(spawn_responder(remote, "job-1".into(), tools, None).is_none());
        tokio::time::sleep(Duration::from_millis(2500)).await;
        handle.abort();
        server.verify().await;
    }

    #[tokio::test]
    async fn the_winners_staged_writes_land_when_the_job_completes() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let d = tree();
        let mut queue = crate::cli::pending_files::PendingFiles::default();
        queue.add(d.path(), "src/gen.rs", "generated").unwrap();
        queue.assign_unassigned("t1");
        queue.save(d.path()).unwrap();
        let grant = WriteGrant::for_thread(d.path(), "t1").unwrap();

        let server = MockServer::start().await;
        let write = |id: &str, agent: &str, content: &str| {
            json!({
                "call_id": id, "job_id": "job-w", "agent_id": agent,
                "tool_name": "user_workspace_write_file",
                "arguments": {"path": "src/gen.rs", "content": content},
                "round": 1, "phase": "Proposing", "status": "Pending", "created_at": 0
            })
        };
        Mock::given(method("GET"))
            .and(path("/deliberation/job-w/tool-calls"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "tool_calls": [write("c1", "loser", "bad"), write("c2", "winner", "good")]
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/deliberation/job-w/tool-calls/c1"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/deliberation/job-w/tool-calls/c2"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/deliberation/job-w/result"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(
                    json!({"job_id": "job-w", "status": "completed", "result": "done"}),
                ),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/deliberation/job-w/details"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "job_id": "job-w", "history": [],
                "final_result": {"round": 1, "author_agent_id": "winner",
                                 "proposal": {"content": "x"}, "evaluations": []}
            })))
            .mount(&server)
            .await;

        let remote = RemoteOrchestrator::new(&server.uri(), "tok").unwrap();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let tools = JobTools {
            read: None,
            write: Some(Arc::new(grant)),
        };
        let on_written: OnWritten = Box::new(move |r| {
            let _ = tx.send(r);
        });
        spawn_responder(remote, "job-w".into(), tools, Some(on_written)).unwrap();
        let report = tokio::time::timeout(Duration::from_secs(15), rx)
            .await
            .expect("the job's end is reported")
            .unwrap();
        assert_eq!(report.winner.as_deref(), Some("winner"));
        assert_eq!(report.written, ["src/gen.rs"]);
        assert_eq!(
            std::fs::read_to_string(d.path().join("src/gen.rs")).unwrap(),
            "good"
        );
        assert!(
            crate::cli::pending_files::PendingFiles::load(d.path())
                .items
                .is_empty()
        );
    }

    #[test]
    fn offer_adds_the_tools_once_beside_ask_user() {
        let d = tree();
        let tools = src_only(&d);
        let mut req = crate::request::build_request_raw_policy_id("p", "q");
        offer(&mut req, &tools);
        offer(&mut req, &tools);
        let names: Vec<_> = req
            .user_tools
            .unwrap()
            .into_iter()
            .map(|t| t.name)
            .collect();
        assert_eq!(
            names,
            ["ask_user", LIST_FILES, READ_FILE, FIND_FILES, GREP, AST]
        );
    }

    #[test]
    fn globs_clipping_and_job_end() {
        assert!(glob_match(".env.*", ".env.local"));
        assert!(glob_match("id_rsa*", "id_rsa.pub"));
        assert!(glob_match("*.pem", "cert.pem"));
        assert!(!glob_match("*.pem", "pem"));
        assert!(!glob_match(".env", ".envrc"));
        let clipped = clip("é".repeat(20_000), MAX_ANSWER_BYTES);
        assert!(clipped.len() <= MAX_ANSWER_BYTES);
        assert!(clipped.ends_with("narrow the request]"));
        assert!(job_ended("completed"));
        assert!(job_ended("failed: budget"));
        assert!(!job_ended("running: propose"));
    }
}
