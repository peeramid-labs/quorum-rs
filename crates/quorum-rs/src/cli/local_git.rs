//! `workspace_git`: read-only git over the shared repositories.
//!
//! Offered when a shared directory is, or holds, a git repository whose root is
//! itself shared, so history never shows the unshared part of a repository.
//! Only reading subcommands run; flags that write, run a program or reach
//! outside the repository are refused, credential files are kept out of the
//! pathspec, and the output can be narrowed with a regex and a line limit, as
//! `| grep -E … | head` would.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::AsyncReadExt;

use super::{LocalTools, SECRET_FILES, SKIPPED_DIRS, is_secret};
use crate::agents::UserToolDefinition;

/// The tool's name, as offered (agents see it `user_`-prefixed).
pub const GIT: &str = "workspace_git";

/// Subcommands that only read.
const READ_COMMANDS: &[&str] = &[
    "grep",
    "log",
    "show",
    "diff",
    "blame",
    "ls-files",
    "ls-tree",
    "shortlog",
    "status",
    "branch",
    "tag",
    "rev-parse",
    "describe",
];

/// Flags that write, run a program, read outside the repository or change
/// where git looks; refused in any position, also as `--flag=value`.
const REFUSED_FLAGS: &[&str] = &[
    "--output",
    "-o",
    "-O",
    "--open-files-in-pager",
    "--ext-diff",
    "--textconv",
    "--exec",
    "--upload-pack",
    "--no-index",
    "--contents",
    "--git-dir",
    "--work-tree",
    "--namespace",
    "-C",
    "-c",
    "--config-env",
    "--output-directory",
];

/// Flags `branch` and `tag` may take: listing only.
const LISTING_FLAGS: &[&str] = &[
    "-a",
    "--all",
    "-r",
    "--remotes",
    "-v",
    "-vv",
    "--verbose",
    "-n",
    "--contains",
    "--no-contains",
    "--merged",
    "--no-merged",
    "--points-at",
    "--sort",
    "--format",
    "--column",
    "--no-column",
    "--list",
    "-l",
];

const DEFAULT_MAX_LINES: usize = 200;
const MAX_LINES: usize = 2_000;
const TIMEOUT: Duration = Duration::from_secs(20);
/// Output read from git at most, before filtering.
const MAX_READ_BYTES: usize = 4 * 1024 * 1024;
/// Repositories looked for under each shared directory, and how deep.
const MAX_REPOS: usize = 50;
const REPO_SCAN_DEPTH: usize = 3;

#[derive(Deserialize)]
struct Args {
    command: String,
    #[serde(default)]
    repo: Option<String>,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    filter: Option<String>,
    #[serde(default)]
    invert: bool,
    #[serde(default)]
    max_lines: Option<usize>,
}

/// How a git answer is narrowed, as `| grep -E … | head -n …` would.
struct Narrow {
    filter: Option<regex::Regex>,
    invert: bool,
    max_lines: usize,
}

/// A parsed, validated git call ready to run.
struct GitCall {
    command: String,
    args: Vec<String>,
    repo: PathBuf,
    narrow: Narrow,
}

/// The git repositories under `roots` whose top level is inside one of them.
pub(super) fn find_repos(roots: &[PathBuf]) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = Vec::new();
    for root in roots {
        // The shared directory itself, or the repository it sits in.
        if let Some(top) = toplevel(root)
            && roots.iter().any(|r| top.starts_with(r))
        {
            push_unique(&mut found, top);
        }
        scan(root, REPO_SCAN_DEPTH, &mut found);
        if found.len() >= MAX_REPOS {
            break;
        }
    }
    found.truncate(MAX_REPOS);
    found
}

fn push_unique(found: &mut Vec<PathBuf>, repo: PathBuf) {
    if !found.contains(&repo) {
        found.push(repo);
    }
}

fn scan(dir: &Path, depth: usize, found: &mut Vec<PathBuf>) {
    if depth == 0 || found.len() >= MAX_REPOS {
        return;
    }
    let Ok(read) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in read.filter_map(Result::ok) {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !entry.file_type().is_ok_and(|t| t.is_dir()) || SKIPPED_DIRS.contains(&name.as_str()) {
            continue;
        }
        let path = entry.path();
        if path.join(".git").exists()
            && let Ok(canonical) = path.canonicalize()
        {
            push_unique(found, canonical);
        }
        scan(&path, depth - 1, found);
    }
}

/// The top level of the repository `dir` is in, if any.
fn toplevel(dir: &Path) -> Option<PathBuf> {
    let mut cmd = std::process::Command::new("git");
    cmd.args(GUARDS).arg("-C").arg(dir);
    for (k, v) in GUARD_ENV {
        cmd.env(k, v);
    }
    for k in CLEARED_ENV {
        cmd.env_remove(k);
    }
    let out = cmd
        .args(["rev-parse", "--show-toplevel"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    PathBuf::from(String::from_utf8_lossy(&out.stdout).trim())
        .canonicalize()
        .ok()
}

/// Options before the subcommand: no pager, no index lock, no fsmonitor or
/// external diff program, no colour.
const GUARDS: &[&str] = &[
    "--no-pager",
    "--no-optional-locks",
    "-c",
    "core.pager=cat",
    "-c",
    "core.fsmonitor=false",
    "-c",
    "diff.external=",
    "-c",
    "color.ui=never",
];
const GUARD_ENV: &[(&str, &str)] = &[
    ("GIT_PAGER", "cat"),
    ("PAGER", "cat"),
    ("GIT_TERMINAL_PROMPT", "0"),
];
/// Inherited variables that would point git elsewhere or run a program.
const CLEARED_ENV: &[&str] = &[
    "GIT_EXTERNAL_DIFF",
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
];

/// `git -C dir` with nothing from the environment able to page, run a
/// program, lock the index or point git elsewhere.
fn git_command(dir: &Path) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new("git");
    cmd.args(GUARDS).arg("-C").arg(dir);
    for (k, v) in GUARD_ENV {
        cmd.env(k, v);
    }
    for k in CLEARED_ENV {
        cmd.env_remove(k);
    }
    cmd.stdin(Stdio::null()).kill_on_drop(true);
    cmd
}

/// Pathspecs keeping credential files out of what git reads.
fn secret_excludes() -> Vec<String> {
    SECRET_FILES
        .iter()
        .map(|glob| format!(":(exclude,glob)**/{glob}"))
        .collect()
}

/// Why `args` cannot be passed to `command`, if they cannot.
fn refusal(command: &str, args: &[String]) -> Option<String> {
    if !READ_COMMANDS.contains(&command) {
        return Some(format!(
            "`{command}` is not a read-only command here; use one of: {}",
            READ_COMMANDS.join(", ")
        ));
    }
    for arg in args {
        let flag = arg.split('=').next().unwrap_or(arg);
        if REFUSED_FLAGS.contains(&flag) {
            return Some(format!("`{flag}` is not allowed"));
        }
        if matches!(command, "branch" | "tag")
            && arg.starts_with('-')
            && !LISTING_FLAGS.contains(&flag)
        {
            return Some(format!(
                "`{command}` only lists here; `{flag}` is not allowed"
            ));
        }
        // `rev:path`, a path, or a pathspec naming a credential file.
        let named = arg.rsplit([':', '/']).next().unwrap_or(arg);
        if !arg.starts_with('-') && is_secret(named) {
            return Some(format!("{arg} may hold credentials and is not shared"));
        }
    }
    None
}

/// The arguments git gets: the agent's, made read-only and kept off
/// credential files.
fn command_line(command: &str, args: &[String]) -> Vec<String> {
    let mut line = vec![command.to_string()];
    match command {
        "branch" | "tag" => line.push("--list".into()),
        "diff" | "log" | "show" => line.extend(["--no-ext-diff".into(), "--no-textconv".into()]),
        "grep" => line.push("--no-textconv".into()),
        _ => {}
    }
    line.extend(args.iter().cloned());
    if matches!(
        command,
        "grep" | "log" | "diff" | "show" | "ls-files" | "shortlog"
    ) {
        if !args.iter().any(|a| a == "--") {
            line.push("--".into());
            // An exclude alone matches nothing: keep the whole tree in.
            if command != "show" {
                line.push(".".into());
            }
        }
        line.extend(secret_excludes());
    }
    line
}

impl LocalTools {
    /// The definition, when there is a shared repository to offer it over.
    pub(super) fn git_definition(&self) -> Option<UserToolDefinition> {
        if self.repos.is_empty() {
            return None;
        }
        let repos = self
            .repos
            .iter()
            .map(|r| format!("`{}`", self.relative(r)))
            .collect::<Vec<_>>()
            .join(", ");
        Some(UserToolDefinition {
            name: GIT.to_string(),
            description: format!(
                "Run a read-only git command in one of the operator's shared repositories \
                 ({repos}), answered directly from their checkout: `grep` to search tracked \
                 files, `log`/`show`/`diff`/`blame` for history, `ls-files`/`ls-tree`, \
                 `status`, `branch`/`tag` to list. Narrow long output as a pipe would: \
                 `filter` keeps lines matching a regex (`invert` drops them instead) and \
                 `max_lines` keeps the first lines (default {DEFAULT_MAX_LINES}). Example: \
                 command `log`, args [\"--oneline\", \"-n\", \"50\"], filter \"auth\"."
            ),
            parameters: Some(json!({
                "type": "object",
                "properties": {
                    "command": {
                        "type": "string",
                        "enum": READ_COMMANDS,
                        "description": "The git subcommand."
                    },
                    "repo": {
                        "type": "string",
                        "description": "Repository (or a directory in it), relative to the \
                                        workspace; may be omitted when only one is shared."
                    },
                    "args": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Arguments after the subcommand, e.g. [\"-n\", \"-e\", \"fn main\"] \
                                        for grep or [\"--stat\", \"HEAD~3..HEAD\"] for log."
                    },
                    "filter": {
                        "type": "string",
                        "description": "Regex a line must match to be kept, like `| grep -E`."
                    },
                    "invert": {
                        "type": "boolean",
                        "description": "Keep the lines that do NOT match `filter`, like `| grep -v`."
                    },
                    "max_lines": {
                        "type": "integer",
                        "description": format!("Lines to return at most (default {DEFAULT_MAX_LINES}, max {MAX_LINES}).")
                    }
                },
                "required": ["command"]
            })),
            strict: Some(false),
            ..Default::default()
        })
    }

    /// Which shared repository the call names.
    fn repo_for(&self, requested: Option<&str>) -> Result<PathBuf, String> {
        let listed = || {
            self.repos
                .iter()
                .map(|r| self.relative(r).into_owned())
                .collect::<Vec<_>>()
                .join(", ")
        };
        let Some(requested) = requested.map(str::trim).filter(|r| !r.is_empty()) else {
            return match self.repos.as_slice() {
                [only] => Ok(only.clone()),
                _ => Err(format!("name the repository: one of {}", listed())),
            };
        };
        let dir = self.resolve(requested)?;
        self.repos
            .iter()
            .filter(|r| dir.starts_with(r))
            .max_by_key(|r| r.components().count())
            .cloned()
            .ok_or_else(|| {
                format!(
                    "{requested:?} is not in a shared repository; shared ones: {}",
                    listed()
                )
            })
    }

    pub(super) async fn git(&self, arguments: &Value) -> Result<String, String> {
        let call = self.parse_git_call(arguments)?;
        let (text, err, status) = run_git(&call.repo, &call.command, &call.args).await?;
        // `grep` finding nothing exits 1: an empty answer, not a failure.
        let empty_grep = call.command == "grep" && status.code() == Some(1) && text.is_empty();
        if !status.success() && !empty_grep {
            return Err(format!("git {} failed: {}", call.command, err.trim()));
        }
        Ok(render(
            &self.relative(&call.repo),
            &call.command,
            &text,
            &call.narrow,
        ))
    }

    fn parse_git_call(&self, arguments: &Value) -> Result<GitCall, String> {
        let args: Args =
            serde_json::from_value(arguments.clone()).map_err(|e| format!("arguments: {e}"))?;
        let command = args.command.trim().to_string();
        if let Some(why) = refusal(&command, &args.args) {
            return Err(why);
        }
        let repo = self.repo_for(args.repo.as_deref())?;
        let filter = match args.filter.as_deref().filter(|f| !f.is_empty()) {
            Some(f) => Some(regex::Regex::new(f).map_err(|e| format!("filter: {e}"))?),
            None => None,
        };
        let max_lines = args
            .max_lines
            .unwrap_or(DEFAULT_MAX_LINES)
            .clamp(1, MAX_LINES);
        Ok(GitCall {
            command,
            args: args.args,
            repo,
            narrow: Narrow {
                filter,
                invert: args.invert,
                max_lines,
            },
        })
    }
}

/// Spawn `git` in `repo`, read its output within [`TIMEOUT`], and return the
/// stdout, stderr and exit status.
async fn run_git(
    repo: &Path,
    command: &str,
    args: &[String],
) -> Result<(String, String, std::process::ExitStatus), String> {
    let mut child = git_command(repo)
        .args(command_line(command, args))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("git: {e}"))?;
    let mut stdout = child.stdout.take().ok_or("git: no output")?;
    let mut stderr = child.stderr.take().ok_or("git: no output")?;
    let read = async {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let mut out_reader = (&mut stdout).take(MAX_READ_BYTES as u64);
        let mut err_reader = (&mut stderr).take(64 * 1024);
        let (o, e) = tokio::join!(
            out_reader.read_to_end(&mut out),
            err_reader.read_to_end(&mut err),
        );
        o.and(e).map(|_| (out, err))
    };
    let (out, err) = match tokio::time::timeout(TIMEOUT, read).await {
        Ok(Ok(pair)) => pair,
        Ok(Err(e)) => return Err(format!("git: {e}")),
        Err(_) => {
            let _ = child.kill().await;
            return Err(format!(
                "git took over {}s — narrow the command",
                TIMEOUT.as_secs()
            ));
        }
    };
    let status = child.wait().await.map_err(|e| format!("git: {e}"))?;
    Ok((
        String::from_utf8_lossy(&out).into_owned(),
        String::from_utf8_lossy(&err).into_owned(),
        status,
    ))
}

/// The answer: a header, then the kept lines and how many there were.
fn render(repo: &str, command: &str, text: &str, narrow: &Narrow) -> String {
    let kept: Vec<&str> = text
        .lines()
        .filter(|l| {
            narrow
                .filter
                .as_ref()
                .is_none_or(|f| f.is_match(l) != narrow.invert)
        })
        .collect();
    let total = kept.len();
    let mut out = format!("git {command} in {repo}: {total} line(s)");
    if total > narrow.max_lines {
        out.push_str(&format!(", first {} shown", narrow.max_lines));
    }
    out.push('\n');
    for line in kept.iter().take(narrow.max_lines) {
        out.push_str(line);
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(dir: &Path, args: &[&str]) {
        let ok = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args([
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "user.name=T",
                "-c",
                "user.email=t@x",
            ])
            .args(args)
            .env_remove("GIT_DIR")
            .env_remove("GIT_INDEX_FILE")
            .env_remove("GIT_AUTHOR_NAME")
            .env_remove("GIT_AUTHOR_EMAIL")
            .env_remove("GIT_COMMITTER_NAME")
            .env_remove("GIT_COMMITTER_EMAIL")
            .status()
            .unwrap()
            .success();
        assert!(ok, "git {args:?}");
    }

    /// A workspace with a repository `app/` (two commits, a tracked `.env`)
    /// and a plain directory `notes/`.
    fn workspace() -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        let app = d.path().join("app");
        std::fs::create_dir_all(app.join("src")).unwrap();
        std::fs::create_dir_all(d.path().join("notes")).unwrap();
        run(&app, &["init", "-q", "-b", "main"]);
        std::fs::write(app.join("src/auth.rs"), "fn login() {}\n").unwrap();
        std::fs::write(app.join(".env"), "TOKEN=secret-value\n").unwrap();
        run(&app, &["add", "-A"]);
        run(&app, &["commit", "-qm", "add auth"]);
        std::fs::write(app.join("src/db.rs"), "fn connect() {}\n").unwrap();
        run(&app, &["add", "-A"]);
        run(&app, &["commit", "-qm", "add db"]);
        d
    }

    fn tools(d: &tempfile::TempDir, shared: &[&str]) -> LocalTools {
        let shared: Vec<String> = shared.iter().map(|s| s.to_string()).collect();
        LocalTools::new(d.path(), &shared).unwrap()
    }

    #[test]
    fn offered_only_over_repositories_shared_from_their_root() {
        let d = workspace();
        let whole = tools(&d, &["."]);
        let def = whole.git_definition().expect("app/ is a shared repository");
        assert!(def.description.contains("`app`"), "{}", def.description);
        assert!(tools(&d, &["app"]).git_definition().is_some());
        // Only part of the repository shared: its history would show the rest.
        assert!(tools(&d, &["app/src"]).git_definition().is_none());
        assert!(tools(&d, &["notes"]).git_definition().is_none());
    }

    #[tokio::test]
    async fn greps_and_logs_with_a_pipe_style_filter() {
        let d = workspace();
        let t = tools(&d, &["."]);
        let grep = t
            .answer(
                GIT,
                &json!({"command": "grep", "repo": "app", "args": ["-n", "fn "]}),
            )
            .await;
        assert!(grep.contains("src/auth.rs:1:fn login"), "{grep}");
        assert!(grep.contains("src/db.rs:1:fn connect"), "{grep}");
        let log = t
            .answer(GIT, &json!({"command": "log", "repo": "app/src", "args": ["--oneline"], "filter": "auth"}))
            .await;
        assert!(
            log.contains("1 line(s)") && log.contains("add auth"),
            "{log}"
        );
        assert!(!log.contains("add db"), "{log}");
        let inverted = t
            .answer(GIT, &json!({"command": "log", "repo": "app", "args": ["--oneline"], "filter": "auth", "invert": true, "max_lines": 5}))
            .await;
        assert!(
            inverted.contains("add db") && !inverted.contains("add auth"),
            "{inverted}"
        );
        let nothing = t
            .answer(
                GIT,
                &json!({"command": "grep", "repo": "app", "args": ["-e", "no_such_thing"]}),
            )
            .await;
        assert!(
            nothing.starts_with("git grep in app: 0 line(s)"),
            "{nothing}"
        );
    }

    #[tokio::test]
    async fn credential_files_stay_out() {
        let d = workspace();
        let t = tools(&d, &["app"]);
        let grep = t
            .answer(GIT, &json!({"command": "grep", "args": ["-e", "secret"]}))
            .await;
        assert!(!grep.contains("secret-value"), "{grep}");
        let files = t.answer(GIT, &json!({"command": "ls-files"})).await;
        assert!(
            files.contains("src/auth.rs") && !files.contains(".env"),
            "{files}"
        );
        let shown = t
            .answer(GIT, &json!({"command": "show", "args": ["HEAD~1:.env"]}))
            .await;
        assert!(
            shown.contains("credentials") && !shown.contains("secret-value"),
            "{shown}"
        );
        let patch = t
            .answer(GIT, &json!({"command": "show", "args": ["HEAD~1"]}))
            .await;
        assert!(
            patch.contains("fn login") && !patch.contains("secret-value"),
            "{patch}"
        );
    }

    #[tokio::test]
    async fn writing_and_escaping_are_refused() {
        let d = workspace();
        let t = tools(&d, &["app"]);
        for (command, args) in [
            ("commit", json!(["-m", "x"])),
            ("checkout", json!(["main"])),
            ("branch", json!(["-D", "main"])),
            ("tag", json!(["-a", "v1", "-m", "x"])),
            ("diff", json!(["--no-index", "/etc/hosts", "x"])),
            ("log", json!(["--output=/tmp/x"])),
            ("grep", json!(["-O", "-e", "x"])),
            ("log", json!(["-c", "core.pager=sh"])),
        ] {
            let out = t
                .answer(GIT, &json!({"command": command, "args": args}))
                .await;
            assert!(out.contains("error"), "{command} {args}: {out}");
        }
        // Listing branches is fine.
        let branches = t.answer(GIT, &json!({"command": "branch"})).await;
        assert!(branches.contains("main"), "{branches}");
        // A repository outside the share is refused.
        let outside = t
            .answer(GIT, &json!({"command": "log", "repo": "notes"}))
            .await;
        assert!(outside.contains("error"), "{outside}");
    }
}
