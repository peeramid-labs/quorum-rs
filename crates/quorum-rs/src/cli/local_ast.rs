//! `workspace_ast`: AST-precise search over the shared files, via ast-grep.
//!
//! Where [`super::GREP`] matches text, this matches syntax: an agent asks for
//! every `console.log($ARGS)` or `fn $NAME(&self)` and gets the nodes whose
//! shape matches, with `file:line:col` and the matched source, no matter how
//! the code is formatted. It is read-only — nothing is rewritten — and reads
//! only the workspace's shared directories, skipping build output, VCS
//! internals and credential files exactly as the other workspace tools do.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};

use ast_grep_core::{AstGrep, Pattern};
use ast_grep_language::{Language, LanguageExt, SupportLang};

use super::{LocalTools, SKIPPED_DIRS, is_secret};
use crate::agents::UserToolDefinition;

/// The tool's name, as offered (agents see it `user_`-prefixed).
pub const AST: &str = "workspace_ast";

/// Matches returned by default, and at most.
const DEFAULT_MAX_LINES: usize = 200;
const MAX_LINES: usize = 2_000;
/// Files parsed per call at most, and a file read at most.
const MAX_FILES: usize = 20_000;
const MAX_FILE_BYTES: u64 = 4 * 1024 * 1024;
/// The whole walk + parse must finish inside this.
const TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Deserialize)]
struct Args {
    pattern: String,
    #[serde(default)]
    lang: Option<String>,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    filter: Option<String>,
    #[serde(default)]
    invert: bool,
    #[serde(default)]
    max_lines: Option<usize>,
}

/// A parsed, validated ast-grep call ready to run.
struct AstCall {
    pattern_str: String,
    patterns: Vec<(SupportLang, Pattern)>,
    search_dirs: Vec<PathBuf>,
    filter: Option<regex::Regex>,
    invert: bool,
    max_lines: usize,
}

/// The languages compiled in, mirroring the `ast-grep-language` features in
/// `Cargo.toml`, for the tool's schema and the "no files matched" message.
const LANGS: &[(&str, SupportLang)] = &[
    ("rust", SupportLang::Rust),
    ("typescript", SupportLang::TypeScript),
    ("tsx", SupportLang::Tsx),
    ("javascript", SupportLang::JavaScript),
    ("python", SupportLang::Python),
    ("go", SupportLang::Go),
    ("json", SupportLang::Json),
    ("yaml", SupportLang::Yaml),
];

fn lang_names() -> Vec<&'static str> {
    LANGS.iter().map(|(name, _)| *name).collect()
}

/// The language of a file from its extension, `None` when unsupported.
fn lang_for(path: &Path) -> Option<SupportLang> {
    SupportLang::from_path(path)
}

/// Parse `lang`, accepting a name or one of its aliases.
fn parse_lang(name: &str) -> Result<SupportLang, String> {
    name.parse::<SupportLang>().map_err(|_| {
        format!(
            "unknown language {name:?}; one of {}",
            lang_names().join(", ")
        )
    })
}

/// Recursively collect files under `dir` whose language is in `wanted`,
/// skipping skipped directories and credential files, up to `budget`.
fn collect_files(dir: &Path, wanted: &[SupportLang], budget: &mut usize, out: &mut Vec<PathBuf>) {
    if *budget == 0 {
        return;
    }
    let Ok(read) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in read.filter_map(Result::ok) {
        if *budget == 0 {
            return;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_dir() {
            if !SKIPPED_DIRS.contains(&name.as_str()) {
                collect_files(&entry.path(), wanted, budget, out);
            }
            continue;
        }
        if is_secret(&name) {
            continue;
        }
        if let Some(lang) = lang_for(&entry.path())
            && wanted.contains(&lang)
        {
            *budget -= 1;
            out.push(entry.path());
        }
    }
}

/// One structural match, rendered as `path:line:col: text`.
struct Hit {
    line: usize,
    col: usize,
    text: String,
}

/// Parse `source` and collect every node matching `pattern`.
fn search_source(lang: SupportLang, source: &str, pattern: &Pattern) -> Vec<Hit> {
    let grep: AstGrep<_> = lang.ast_grep(source);
    grep.root()
        .find_all(pattern)
        .map(|node| {
            let pos = node.start_pos();
            Hit {
                line: pos.line() + 1,
                col: pos.column(&node) + 1,
                text: node.text().into_owned(),
            }
        })
        .collect()
}

/// First line of a match, clipped so one oversized node cannot flood the answer.
fn hit_text(text: &str) -> String {
    let first = text.lines().next().unwrap_or_default().trim();
    let mut clipped = first.chars().take(240).collect::<String>();
    if first.chars().count() > 240 {
        clipped.push('…');
    }
    clipped
}

/// The languages to search: the forced one, or every compiled-in language.
fn wanted_langs(lang: Option<&str>) -> Result<(Option<SupportLang>, Vec<SupportLang>), String> {
    let forced = lang
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(parse_lang)
        .transpose()?;
    let wanted = match forced {
        Some(l) => vec![l],
        None => LANGS.iter().map(|(_, l)| *l).collect(),
    };
    Ok((forced, wanted))
}

/// The regex filter, invert flag and line cap from the arguments.
fn narrow(args: &Args) -> Result<(Option<regex::Regex>, bool, usize), String> {
    let filter = match args.filter.as_deref().filter(|f| !f.is_empty()) {
        Some(f) => Some(regex::Regex::new(f).map_err(|e| format!("filter: {e}"))?),
        None => None,
    };
    let max_lines = args
        .max_lines
        .unwrap_or(DEFAULT_MAX_LINES)
        .clamp(1, MAX_LINES);
    Ok((filter, args.invert, max_lines))
}

/// Compile the pattern for each wanted language. A forced language's bad
/// pattern is fatal; in auto-detect mode it is skipped so one language's parse
/// failure never hides another's matches.
fn build_patterns(
    pattern_str: &str,
    wanted: &[SupportLang],
    forced: bool,
) -> Result<Vec<(SupportLang, Pattern)>, String> {
    let mut patterns = Vec::new();
    for lang in wanted {
        match Pattern::try_new(pattern_str, *lang) {
            Ok(pattern) => patterns.push((*lang, pattern)),
            Err(e) if forced => return Err(format!("pattern: {e}")),
            Err(_) => {}
        }
    }
    Ok(patterns)
}

impl LocalTools {
    /// The tool definition, offered whenever there is something shared.
    pub(super) fn ast_definition(&self) -> Option<UserToolDefinition> {
        if self.roots.is_empty() {
            return None;
        }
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
        Some(UserToolDefinition {
            name: AST.to_string(),
            description: format!(
                "Search the operator's shared directories ({shared}) by code structure, not \
                 text: an ast-grep pattern matches AST nodes, so `console.log($ARGS)` finds \
                 every call to console.log regardless of formatting. Write the pattern as \
                 ordinary code with wildcards: `$NAME` matches one AST node, `$$$NAME` \
                 matches a run of nodes (`fn $NAME($$$ARGS)` matches any function), and a \
                 name used twice matches the same node (`$A && $A()` finds `x && x()`, not \
                 `a && b()`). Read-only, answered directly from the checkout. `lang` \
                 restricts to one of {} (omit to auto-detect per file); `path` scopes to a \
                 subdirectory; `filter`/`invert`/`max_lines` narrow long answers. Returns \
                 `path:line:col: source` per match.",
                lang_names().join(", ")
            ),
            parameters: Some(json!({
                "type": "object",
                "properties": {
                    "pattern": {
                        "type": "string",
                        "description": "The ast-grep pattern, written as code. `$NAME` matches one AST node; `$$$NAME` matches a run of nodes; the same name used twice matches the same node (e.g. `$A && $A()`). Examples: `console.log($ARGS)`, `fn $NAME(&self) -> $RET`, `if let Some($X) = $Y`."
                    },
                    "lang": {
                        "type": "string",
                        "enum": lang_names(),
                        "description": "Language to search; omit to auto-detect from each file's extension."
                    },
                    "path": {
                        "type": "string",
                        "description": "File or directory to search, relative to the workspace; omit for every shared directory."
                    },
                    "filter": {
                        "type": "string",
                        "description": "Regex a match line must satisfy to be kept, like `| grep -E`."
                    },
                    "invert": {
                        "type": "boolean",
                        "description": "Keep the match lines that do NOT match `filter`."
                    },
                    "max_lines": {
                        "type": "integer",
                        "description": format!("Matches to return at most (default {DEFAULT_MAX_LINES}, max {MAX_LINES}).")
                    }
                },
                "required": ["pattern"]
            })),
            strict: Some(false),
            ..Default::default()
        })
    }

    pub(super) fn ast(&self, arguments: &Value) -> Result<String, String> {
        let call = self.parse_ast_call(arguments)?;
        let (lines, clipped) = self.run_ast(&call);
        let mut out = format!("ast {}: {} match(es)", call.pattern_str, lines.len());
        if clipped {
            out.push_str(&format!(", first {} shown", call.max_lines));
        }
        out.push('\n');
        out.push_str(&lines.join("\n"));
        Ok(out)
    }

    fn parse_ast_call(&self, arguments: &Value) -> Result<AstCall, String> {
        let args: Args =
            serde_json::from_value(arguments.clone()).map_err(|e| format!("arguments: {e}"))?;
        let pattern_str = args.pattern.trim().to_string();
        if pattern_str.is_empty() {
            return Err("pattern is required".to_string());
        }
        let (forced, wanted) = wanted_langs(args.lang.as_deref())?;
        let search_dirs = self.search_dirs_for_opt(args.path.as_deref())?;
        let (filter, invert, max_lines) = narrow(&args)?;
        let patterns = build_patterns(&pattern_str, &wanted, forced.is_some())?;
        Ok(AstCall {
            pattern_str,
            patterns,
            search_dirs,
            filter,
            invert,
            max_lines,
        })
    }

    /// The directory (or a file's parent) a named search path resolves to.
    fn search_dirs_for(&self, path: &str) -> Result<Vec<PathBuf>, String> {
        let resolved = self.resolve(path)?;
        if resolved.is_file() {
            Ok(vec![resolved.parent().unwrap_or(&resolved).to_path_buf()])
        } else {
            Ok(vec![resolved])
        }
    }

    /// The directories to search: the named path, or every shared directory.
    fn search_dirs_for_opt(&self, path: Option<&str>) -> Result<Vec<PathBuf>, String> {
        match path.map(str::trim).filter(|p| !p.is_empty()) {
            Some(p) => self.search_dirs_for(p),
            None => Ok(self.roots.clone()),
        }
    }

    fn run_ast(&self, call: &AstCall) -> (Vec<String>, bool) {
        let wanted: Vec<SupportLang> = call.patterns.iter().map(|(l, _)| *l).collect();
        let mut files: Vec<PathBuf> = Vec::new();
        let mut budget = MAX_FILES;
        for dir in &call.search_dirs {
            collect_files(dir, &wanted, &mut budget, &mut files);
        }
        files.sort();

        let deadline = tokio::time::Instant::now() + TIMEOUT;
        let mut lines: Vec<String> = Vec::new();
        for file in files {
            if tokio::time::Instant::now() >= deadline {
                lines.push("…[stopped: time limit]".to_string());
                break;
            }
            if self.search_file(&file, call, &mut lines) {
                return (lines, true);
            }
        }
        (lines, false)
    }

    /// Search one file and append its matches to `lines`. Returns whether the
    /// cap was hit, so the caller stops the walk.
    fn search_file(&self, file: &Path, call: &AstCall, lines: &mut Vec<String>) -> bool {
        let Some(lang) = lang_for(file) else {
            return false;
        };
        let Some((_, pattern)) = call.patterns.iter().find(|(l, _)| *l == lang) else {
            return false;
        };
        let Ok(meta) = std::fs::metadata(file) else {
            return false;
        };
        if meta.len() > MAX_FILE_BYTES {
            return false;
        }
        let Ok(source) = std::fs::read_to_string(file) else {
            return false;
        };
        let rel = self.relative(file).into_owned();
        for hit in search_source(lang, &source, pattern) {
            let text = hit_text(&hit.text);
            if call
                .filter
                .as_ref()
                .is_some_and(|f| f.is_match(&text) == call.invert)
            {
                continue;
            }
            if lines.len() >= call.max_lines {
                return true;
            }
            lines.push(format!("{rel}:{}:{}: {text}", hit.line, hit.col));
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A workspace with a Rust file, a TypeScript file and a `.env`.
    fn workspace() -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join("src")).unwrap();
        std::fs::write(d.path().join("src/lib.rs"), "fn alpha() {}\nfn beta() {}\n").unwrap();
        std::fs::write(
            d.path().join("src/app.ts"),
            "const a = greet(1);\nconst b = greet(2);\n",
        )
        .unwrap();
        std::fs::write(d.path().join("src/.env"), "SECRET=greet\n").unwrap();
        d
    }

    fn tools(d: &tempfile::TempDir, shared: &[&str]) -> LocalTools {
        let shared: Vec<String> = shared.iter().map(|s| s.to_string()).collect();
        LocalTools::new(d.path(), &shared).unwrap()
    }

    #[test]
    fn offered_when_something_is_shared() {
        let d = workspace();
        let def = tools(&d, &["src"]).ast_definition().expect("shared");
        assert_eq!(def.name, AST);
        assert!(def.description.contains("rust"), "{}", def.description);
        assert!(
            tools(&d, &["."]).ast_definition().is_some(),
            "whole-workspace share still offers it"
        );
    }

    #[test]
    fn matches_by_shape_across_files() {
        let d = workspace();
        let t = tools(&d, &["."]);
        // `fn $NAME()` matches both Rust functions; `greet($A)` matches the TS calls.
        let out = t
            .ast(&json!({"pattern": "fn $NAME() {}", "lang": "rust"}))
            .unwrap();
        assert!(out.contains("src/lib.rs:1:1"), "{out}");
        assert!(out.contains("src/lib.rs:2:1"), "{out}");
        assert!(!out.contains(".env"), "{out}");

        let ts = t.ast(&json!({"pattern": "greet($A)"})).unwrap();
        assert!(ts.contains("src/app.ts:1:"), "{ts}");
        assert!(ts.contains("src/app.ts:2:"), "{ts}");
    }

    #[test]
    fn refuses_unknown_language_and_empty_pattern() {
        let d = workspace();
        let t = tools(&d, &["."]);
        assert!(t.ast(&json!({"pattern": "x", "lang": "klingon"})).is_err());
        assert!(t.ast(&json!({"pattern": "", "lang": "rust"})).is_err());
        assert!(t.ast(&json!({"pattern": "   "})).is_err());
    }

    #[test]
    fn filter_invert_and_max_lines_narrow() {
        let d = workspace();
        let t = tools(&d, &["."]);
        let kept = t
            .ast(&json!({"pattern": "fn $NAME() {}", "lang": "rust", "filter": "beta"}))
            .unwrap();
        assert!(kept.contains("beta") && !kept.contains("alpha"), "{kept}");
        let inverted = t
            .ast(&json!({"pattern": "fn $NAME() {}", "lang": "rust", "filter": "beta", "invert": true}))
            .unwrap();
        assert!(
            inverted.contains("alpha") && !inverted.contains("beta"),
            "{inverted}"
        );
        let capped = t
            .ast(&json!({"pattern": "greet($A)", "max_lines": 1}))
            .unwrap();
        assert!(capped.contains("first 1 shown"), "{capped}");
    }

    #[test]
    fn path_scopes_to_a_subdirectory_and_refuses_outside() {
        let d = workspace();
        let t = tools(&d, &["src"]);
        let scoped = t
            .ast(&json!({"pattern": "fn $NAME() {}", "lang": "rust", "path": "src"}))
            .unwrap();
        assert!(scoped.contains("src/lib.rs"), "{scoped}");
        assert!(
            t.ast(&json!({"pattern": "x", "path": "../outside"}))
                .is_err()
        );
    }
}
