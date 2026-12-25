//! Runs the installed `mir` program in a folder and reads its `--json` output
//! and exit code.
//!
//! Every argument passed is one the mir specification names: the commands of
//! its Workspace Sync table (`mir link <address> [--force]`,
//! `mir push [--dry-run]`, `mir pull`), `mir status [--json]`, and `--json`,
//! which its Exit Codes section says all commands support. [`ARGUMENTS`]
//! lists them.

use std::path::{Path, PathBuf};
use std::process::Command;

use serde::Deserialize;
use serde::de::DeserializeOwned;

/// Every argument this module passes to `mir`, besides a workspace address.
pub const ARGUMENTS: &[&str] = &["status", "link", "push", "pull", "--dry-run", "--json"];

/// Why a `mir` call failed, by the exit codes of the mir specification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MirExit {
    /// `1`: a runtime, git or incomplete-transaction error.
    Runtime,
    /// `2`: invalid arguments or a manifest that does not parse.
    InvalidArguments,
    /// `3`: a policy or gate refused it, such as a file named like a
    /// credential in the commits to push.
    Refused,
    /// `4`: access or signature verification denied.
    AccessDenied,
    /// `5`: uncommitted changes, or histories that have diverged.
    Conflict,
    /// Any other exit code.
    Other(i32),
    /// Ended by a signal, with no exit code.
    Killed,
}

impl MirExit {
    fn from_code(code: Option<i32>) -> Self {
        match code {
            Some(1) => Self::Runtime,
            Some(2) => Self::InvalidArguments,
            Some(3) => Self::Refused,
            Some(4) => Self::AccessDenied,
            Some(5) => Self::Conflict,
            Some(other) => Self::Other(other),
            None => Self::Killed,
        }
    }
}

/// A `mir` call that did not give its answer.
#[derive(Debug, thiserror::Error)]
pub enum MirError {
    /// No `mir` program was found to run.
    #[error("mir is not installed")]
    NotInstalled,
    /// The address would read as an option.
    #[error("not a workspace address: {0}")]
    InvalidAddress(String),
    /// `mir` could not be started.
    #[error("could not run mir: {0}")]
    Spawn(String),
    /// `mir` ended with a failure exit code.
    #[error("mir failed ({exit:?}): {message}")]
    Failed {
        /// The exit code, by meaning.
        exit: MirExit,
        /// What `mir` said about it.
        message: String,
    },
    /// `mir` succeeded but its JSON did not read as expected.
    #[error("mir gave unreadable JSON: {0}")]
    Unreadable(String),
}

/// What `mir status --json` reports about the folder's git repository.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct GitStatus {
    /// The linked workspace's address, `None` before `mir link`.
    #[serde(default)]
    pub remote: Option<String>,
    /// Files changed in the folder.
    #[serde(default)]
    pub changed: Vec<ChangedFile>,
    /// Commits here and not in the workspace, `None` before the first push or pull.
    #[serde(default)]
    pub ahead: Option<usize>,
    /// Commits in the workspace and not here.
    #[serde(default)]
    pub behind: Option<usize>,
}

/// One changed file in [`GitStatus::changed`].
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct ChangedFile {
    /// The file's path in the folder.
    pub path: String,
    /// How it changed, in mir's words.
    pub state: String,
}

/// What `mir status --json` reports.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct MirStatus {
    /// The folder's git repository, `None` when it is not one.
    #[serde(default)]
    pub git: Option<GitStatus>,
}

/// What `mir link <address> --json` reports.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct MirLink {
    /// The git remote the address was recorded as.
    pub remote: String,
    /// The recorded address.
    pub url: String,
}

/// What `mir push [--dry-run] --json` reports.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct MirPush {
    /// Whether this was `--dry-run`.
    #[serde(default)]
    pub dry_run: bool,
    /// The files that leave, or would leave, the machine.
    #[serde(default)]
    pub files: Vec<String>,
    /// The files held back.
    #[serde(default)]
    pub held_back: Vec<String>,
    /// Whether anything was pushed.
    #[serde(default)]
    pub pushed: bool,
}

/// What `mir pull --json` reports.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct MirPull {
    /// Whether the folder moved.
    #[serde(default)]
    pub updated: bool,
    /// The commit the folder is at.
    #[serde(default)]
    pub head: String,
}

/// The `mir` program, run in one folder at a time.
#[derive(Debug, Clone)]
pub struct Mir {
    program: PathBuf,
}

impl Default for Mir {
    /// `mir` as found on `PATH`.
    fn default() -> Self {
        Self::with_program("mir")
    }
}

impl Mir {
    /// The given program in place of `mir` on `PATH`.
    pub fn with_program(program: impl Into<PathBuf>) -> Self {
        Self {
            program: program.into(),
        }
    }

    /// `mir status --json` in `folder`.
    pub fn status(&self, folder: &Path) -> Result<MirStatus, MirError> {
        self.json_answer(folder, &["status", "--json"])
    }

    /// `mir link <address> --json` in `folder`: records the workspace's git
    /// repository. Linking a folder already linked elsewhere is a
    /// [`MirExit::Conflict`].
    pub fn link(&self, folder: &Path, address: &str) -> Result<MirLink, MirError> {
        if address.is_empty() || address.starts_with('-') {
            return Err(MirError::InvalidAddress(address.to_string()));
        }
        self.json_answer(folder, &["link", address, "--json"])
    }

    /// `mir push --dry-run --json` in `folder`: the files that would leave
    /// and those held back, with nothing sent.
    pub fn push_dry_run(&self, folder: &Path) -> Result<MirPush, MirError> {
        self.json_answer(folder, &["push", "--dry-run", "--json"])
    }

    /// `mir push --json` in `folder`.
    pub fn push(&self, folder: &Path) -> Result<MirPush, MirError> {
        self.json_answer(folder, &["push", "--json"])
    }

    /// `mir pull --json` in `folder`: fast-forwards; never merges.
    pub fn pull(&self, folder: &Path) -> Result<MirPull, MirError> {
        self.json_answer(folder, &["pull", "--json"])
    }

    fn json_answer<T: DeserializeOwned>(
        &self,
        folder: &Path,
        args: &[&str],
    ) -> Result<T, MirError> {
        let finished = Command::new(&self.program)
            .args(args)
            .current_dir(folder)
            .output()
            .map_err(|e| match e.kind() {
                std::io::ErrorKind::NotFound => MirError::NotInstalled,
                _ => MirError::Spawn(e.to_string()),
            })?;
        if !finished.status.success() {
            return Err(MirError::Failed {
                exit: MirExit::from_code(finished.status.code()),
                message: failure_message(&finished.stdout, &finished.stderr),
            });
        }
        serde_json::from_slice(&finished.stdout).map_err(|e| MirError::Unreadable(e.to_string()))
    }
}

/// The `error` of mir's JSON failure answer, else what it wrote to stderr.
fn failure_message(stdout: &[u8], stderr: &[u8]) -> String {
    #[derive(Deserialize)]
    struct Failure {
        error: String,
    }
    serde_json::from_slice::<Failure>(stdout)
        .map(|f| f.error)
        .unwrap_or_else(|_| String::from_utf8_lossy(stderr).trim().to_string())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// A fake `mir` in its own folder: records its arguments and working folder,
    /// prints `stdout`, writes `stderr` and exits with `code`.
    struct FakeMir {
        dir: tempfile::TempDir,
    }

    impl FakeMir {
        fn new(stdout: &str, stderr: &str, code: i32) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let script = format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"{log}/args\"\npwd -P > \"{log}/cwd\"\ncat <<'OUT'\n{stdout}\nOUT\nprintf '%s' '{stderr}' >&2\nexit {code}\n",
                log = dir.path().display()
            );
            let path = dir.path().join("mir");
            std::fs::write(&path, script).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            Self { dir }
        }

        fn mir(&self) -> Mir {
            Mir::with_program(self.dir.path().join("mir"))
        }

        fn args(&self) -> Vec<String> {
            std::fs::read_to_string(self.dir.path().join("args"))
                .unwrap()
                .lines()
                .map(String::from)
                .collect()
        }

        fn cwd(&self) -> PathBuf {
            PathBuf::from(
                std::fs::read_to_string(self.dir.path().join("cwd"))
                    .unwrap()
                    .trim(),
            )
        }
    }

    fn folder() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    #[test]
    fn each_call_passes_only_arguments_the_specification_names_in_the_folder() {
        // From the mir specification: `mir status [--json]`, `mir link <address> [--force]`,
        // `mir push [--dry-run]`, `mir pull`, and "All commands MUST support `--json`".
        assert_eq!(
            ARGUMENTS,
            &["status", "link", "push", "pull", "--dry-run", "--json"]
        );
        let work = folder();
        /// The arguments a call must pass, and the call, which says whether it succeeded.
        type Case = (&'static [&'static str], fn(&Mir, &Path) -> bool);
        let cases: [Case; 5] = [
            (&["status", "--json"], |m, f| m.status(f).is_ok()),
            (&["link", "https://h/w.git", "--json"], |m, f| {
                m.link(f, "https://h/w.git").is_ok()
            }),
            (&["push", "--dry-run", "--json"], |m, f| {
                m.push_dry_run(f).is_ok()
            }),
            (&["push", "--json"], |m, f| m.push(f).is_ok()),
            (&["pull", "--json"], |m, f| m.pull(f).is_ok()),
        ];
        for (expected, call) in cases {
            let fake = FakeMir::new(r#"{"remote":"mir","url":"https://h/w.git"}"#, "", 0);
            assert!(call(&fake.mir(), work.path()), "{expected:?}");
            assert_eq!(fake.args(), expected);
            for arg in fake.args() {
                assert!(
                    ARGUMENTS.contains(&arg.as_str()) || arg == "https://h/w.git",
                    "{arg} is not in the specification"
                );
            }
            assert_eq!(fake.cwd(), work.path().canonicalize().unwrap());
        }
    }

    #[test]
    fn the_json_answers_read_as_typed_values() {
        let work = folder();
        let fake = FakeMir::new(
            r#"{"node":"top","git":{"remote":"https://h/w.git","changed":[{"path":"a.md","state":"modified"}],"ahead":1,"behind":0}}"#,
            "",
            0,
        );
        assert_eq!(
            fake.mir().status(work.path()).unwrap(),
            MirStatus {
                git: Some(GitStatus {
                    remote: Some("https://h/w.git".into()),
                    changed: vec![ChangedFile {
                        path: "a.md".into(),
                        state: "modified".into()
                    }],
                    ahead: Some(1),
                    behind: Some(0),
                })
            }
        );

        let fake = FakeMir::new(
            r#"{"dry_run":true,"files":["a.md"],"held_back":[".env"],"pushed":false}"#,
            "",
            0,
        );
        assert_eq!(
            fake.mir().push_dry_run(work.path()).unwrap(),
            MirPush {
                dry_run: true,
                files: vec!["a.md".into()],
                held_back: vec![".env".into()],
                pushed: false,
            }
        );

        let fake = FakeMir::new(r#"{"updated":true,"head":"abc"}"#, "", 0);
        assert_eq!(
            fake.mir().pull(work.path()).unwrap(),
            MirPull {
                updated: true,
                head: "abc".into()
            }
        );

        let fake = FakeMir::new(r#"{"remote":"mir","url":"https://h/w.git"}"#, "", 0);
        assert_eq!(
            fake.mir().link(work.path(), "https://h/w.git").unwrap(),
            MirLink {
                remote: "mir".into(),
                url: "https://h/w.git".into()
            }
        );
    }

    #[test]
    fn each_exit_code_gives_its_typed_failure() {
        let work = folder();
        for (code, exit) in [
            (1, MirExit::Runtime),
            (2, MirExit::InvalidArguments),
            (3, MirExit::Refused),
            (4, MirExit::AccessDenied),
            (5, MirExit::Conflict),
            (9, MirExit::Other(9)),
        ] {
            let fake = FakeMir::new(
                &format!(r#"{{"error":"why {code}","exit_code":{code}}}"#),
                "mir: why",
                code,
            );
            match fake.mir().push(work.path()) {
                Err(MirError::Failed { exit: got, message }) => {
                    assert_eq!(got, exit);
                    assert_eq!(message, format!("why {code}"));
                }
                other => panic!("exit {code}: {other:?}"),
            }
        }
    }

    #[test]
    fn a_failure_without_json_reads_stderr() {
        let work = folder();
        let fake = FakeMir::new("", "mir: diverged", 5);
        match fake.mir().pull(work.path()) {
            Err(MirError::Failed { exit, message }) => {
                assert_eq!(exit, MirExit::Conflict);
                assert_eq!(message, "mir: diverged");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn exit_zero_with_unreadable_output_is_unreadable() {
        let work = folder();
        let fake = FakeMir::new("not json", "", 0);
        assert!(matches!(
            fake.mir().status(work.path()),
            Err(MirError::Unreadable(_))
        ));
    }

    #[test]
    fn a_missing_program_is_not_installed() {
        let work = folder();
        let mir = Mir::with_program(work.path().join("no-such-mir"));
        assert!(matches!(
            mir.status(work.path()),
            Err(MirError::NotInstalled)
        ));
    }

    #[test]
    fn an_address_that_reads_as_an_option_is_refused_before_running() {
        let work = folder();
        let fake = FakeMir::new("{}", "", 0);
        for address in ["", "--force", "-x"] {
            assert!(matches!(
                fake.mir().link(work.path(), address),
                Err(MirError::InvalidAddress(_))
            ));
        }
        assert!(!fake.dir.path().join("args").exists(), "mir was not run");
    }

    #[test]
    fn a_signal_has_no_exit_code() {
        assert_eq!(MirExit::from_code(None), MirExit::Killed);
    }

    /// The installed `mir`, when there is one: `status` in a fresh git
    /// repository answers with JSON or a typed failure, and `pull` before any
    /// link fails with a typed exit.
    #[test]
    fn the_installed_mir_answers_in_a_git_folder() {
        let mir = Mir::default();
        let work = folder();
        let git = |args: &[&str]| {
            Command::new("git")
                .args(args)
                .current_dir(work.path())
                .output()
                .is_ok_and(|o| o.status.success())
        };
        assert!(git(&["init", "-q"]));
        match mir.status(work.path()) {
            Err(MirError::NotInstalled) => return,
            Ok(_) | Err(MirError::Failed { .. }) => {}
            Err(e) => panic!("mir status: {e}"),
        }
        assert!(matches!(
            mir.pull(work.path()),
            Err(MirError::Failed { .. })
        ));
    }
}
