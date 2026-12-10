---
title: Share a workspace with agents
order: 11
tagline: Let a deliberation's agents list, find, grep and read chosen directories of your checkout, read-only.
---
# Share a workspace with agents

A deliberation runs on remote agents that cannot see your checkout. Share
directories of it and every deliberation you start from that directory (`quorum
tui` or `quorum run`) offers the agents read-only tools, answered from your
disk by the client while the job runs:

| Tool (as the agent sees it) | Does |
|---|---|
| `user_workspace_list_files` | Lists a shared directory, `depth` levels down |
| `user_workspace_find_files` | Finds files by an fzf-style fuzzy match on their path (`clitui` → `src/cli/tui/mod.rs`) |
| `user_workspace_grep` | `grep -rEn` over the shared directories, paginated |
| `user_workspace_read_file` | Reads a file with numbered lines, by `start_line`/`max_lines` |
| `user_workspace_git` | Read-only git in a shared repository: `grep`, `log`, `show`, `diff`, `blame`, `ls-files`, `ls-tree`, `shortlog`, `status`, `rev-parse`, `describe`, and `branch`/`tag` to list. `filter` (regex, `invert`) and `max_lines` narrow the output as `\| grep -E … \| head` would |
| `user_workspace_ast` | Syntax search over the shared directories via ast-grep: write a `pattern` as ordinary code with `$NAME` wildcards — `$NAME` matches one AST node, `$$$NAME` matches a run of nodes (`fn $NAME($$$ARGS)`), and the same name twice matches the same node (`$A && $A()`). `lang` restricts to one of rust, typescript, tsx, javascript, python, go, json or yaml (omit to auto-detect per file). Returns `path:line:col: source` per match |

Nothing outside a shared directory is read, symlinks included. `user_workspace_git`
is offered only for repositories shared from their root, since history would
otherwise show the unshared part, and it refuses flags that write, run a program
or reach outside the repository (`--output`, `--no-index`, `--ext-diff`, `-c`, …). `.git`, `target`,
`node_modules` and similar are never walked, and files that tend to hold
credentials (`.env*`, `*.pem`, `*.key`, `id_rsa*`, `*.creds`, `*.seed`, `*.token`,
`.netrc`, …) are never listed, searched or read.

## Choose what to share

Run `quorum tui` in the directory. The first time, it opens on the **Workspace**
tab (later: `2` or `Tab`):

| Key | Does |
|---|---|
| `↑↓` / `jk` | Move |
| `→` / `l` / `Enter` | Open a directory |
| `←` / `h` | Close it, or go to its parent |
| `Space` | Share / unshare (saved at once) |
| `/` | Filter every directory by a fuzzy match; `Enter` stops typing, `Enter` again shows the pick in the tree, `Esc` clears |
| `a` | Share the whole workspace |
| `n` | Share nothing (stops the first-run prompt) |

Sharing a directory takes in everything below it. The choice is saved to
`.quorum/workspace.yml`:

```yaml
shared:
- crates/quorum-rs/src
- docs
```

Edit it by hand if you prefer; paths are relative to the directory, `.` shares
all of it. Add `.quorum/` to `.gitignore` if the choice is yours alone.

## Turn it off or move it

- `QUORUM_LOCAL_TOOLS=0` offers no tools, whatever is shared.
- `QUORUM_LOCAL_TOOLS_ROOT=/path` uses that directory (and its
  `.quorum/workspace.yml`) instead of the working directory.

## Limits

An answer stays under the orchestrator's 32 KiB tool-answer cap: a read returns
400 lines by default and says where to continue; a file over 8 MiB is refused
(grep it instead). The client must keep running while the job does — it is what
answers the calls. A TUI reopened on a running job picks the answering back up.

## Have a council write new files

The Workspace tab also queues files for a deliberation to write. This creates
new files only; editing existing files isn't supported yet.

1. Select a directory and press `+`. Type the file name (subdirectories are
   allowed, e.g. `new/mod.rs`; end with `/` for a directory), `Enter`, then the
   spec: what the file should hold. `Ctrl-S` saves. Repeat for as many files
   and directories as you want. They show as `✚` rows (`e` edits, `d` drops)
   and are kept in `.quorum/pending.yml`. What you type in the editor is saved
   there as you type: `Esc` closes it with the draft kept, and `+` picks the
   draft up again, after a restart too. `X` twice clears every planned file and
   the draft.
2. Press `t`, then pick **＋ New thread** or an existing thread. The thread
   opens on its compose box, showing the files it will ask for. If you leave
   it without sending, the files go back to "to assign" in the Workspace tab.
3. Write the prompt and send. The turn lists the files and their specs, and
   the agents are offered `user_workspace_write_file`, which accepts only those
   paths.

Each agent's writes are staged in the client, not written. When the
deliberation completes, the files the **winning proposal's author** staged are
created, along with any queued directories, and the status line says what was
written. A path that exists by then is never overwritten. Once the job
completes, the thread's planned files are cleared from the queue, written or
not; queue the missing ones again for another turn. A failed or cancelled job
writes nothing and leaves the plan as it was.

Staged writes live in the running TUI: if it is closed before the job ends,
nothing is written.
