# gmux

Run AI coding agents in isolated git worktrees, supervised through tmux.

Each agent gets its own branch and worktree, so any number of them can work on
the same repository at once without touching each other or your checkout. When
they finish, you review the diff and merge, squash or discard.

```sh
gmux fix-auth "Fix the login redirect bug" -A claude     # one agent
gmux refactor "Split utils into modules" -A codex -a 4 -p # four agents, one window, four panes
gmux list                                                 # what's running, what's done
gmux diff fix-auth                                        # everything the agent changed
gmux finish fix-auth --merge                              # merge, remove worktree + branch + window
```

Agents keep running in tmux after your terminal closes. Use `--wait` to block
until they finish, or `--wait --auto-merge` to merge the ones that succeed.

## Install

```sh
cargo install --path .        # from a clone
# or download a release binary:
gmux update                   # once installed, keeps itself current
```

Requires `git` ≥ 2.17 and `tmux` ≥ 3.2. Run `gmux doctor` to check.

## How it works

1. `git worktree add -b gmux-<id>` creates a branch and worktree from your current
   branch (`../worktrees/<repo>/gmux-<id>`, resolved from the **repository root**
   no matter which subdirectory you run from).
2. Files like `.env` are copied in; your setup commands run (see *Provisioning*).
3. A tmux window (or a pane, with `-p`) starts the agent. The prompt is passed in
   the `GMUX_PROMPT` environment variable and never spliced into any shell text,
   so quotes, `$(...)` and backticks in a prompt are inert.
4. When the agent exits, the pane calls `gmux _exit <id> <code>`, which records the
   result. There is no monitor process and no polling; this works even if the
   terminal that launched the agents is long gone.
5. `gmux finish` commits stray uncommitted work, merges into the branch the agents
   started from, and removes the worktree, branch and window.

State lives in `~/.gmux/sessions.json`, guarded by a kernel `flock` (released
automatically if gmux crashes) and written atomically.

### Safety properties

- **Ctrl-C never deletes agent work.** Interrupting `--wait` only stops waiting.
- **Merges are explicit and checked.** The merge runs in the checkout of the base
  branch (never "wherever the shell happens to be"), refuses if that checkout has
  uncommitted tracked changes, and on conflict is aborted so nothing is left half-merged.
  Conflicts are detected from git's exit status and unmerged-file list, not by
  matching message text.
- **Destructive actions fail closed.** `kill` / `--discard` ask first, default to no,
  and refuse (instead of assuming yes) when there is no terminal. `--yes` opts in.
- **Auto-merge only merges agents that exited 0.**
- Anything gmux can't safely repair is reported by `gmux doctor`, never silently deleted.

## Commands

| Command | What it does |
|---|---|
| `gmux <name> <prompt> [-A agent] [-a N] [-p]` | Launch N agents. `-p` puts them in one window as panes. `-f FILE` / `-` read the prompt from a file / stdin. `--base <rev>`, `--wait`, `--auto-merge`, `--no-provision`. |
| `list [--json] [-v] [-w]` | Sessions, status, work done (`-w` refreshes live) |
| `status <s>` | Everything about one session |
| `attach <s> [-r]` · `detach [s]` | Jump to / leave a session's window |
| `diff [s] [--stat] [--name-only] [--staged] [--base R] [--path P]` | Committed **and** uncommitted changes versus where the agent started |
| `finish <s…> [--merge\|--squash\|--discard\|--keep]` | Wrap up; `--all` for every finished session, `--force` for a running one |
| `kill <s>` · `kill --window @N` · `kill --pane %N` | Discard a session, or kill a raw window/pane |
| `send <s> <text>` | Type into an agent's pane |
| `log <s> [-f] [-n N]` | Pane output (falls back to the recorded log after the pane is gone) |
| `rename <s> <new>` | Rename a session and its window |
| `doctor [--fix] [--json]` | Check state against git and tmux; repair what is safe |
| `stats [--json]` · `export [-o FILE]` | Usage numbers; dump state as JSON |
| `git …` | See below |
| `window …` · `pane …` | tmux management by id |
| `tmux-conf [--write] [--apply]` · `status-line` | tmux settings, status bar summary |
| `config show\|path\|init\|check` | Inspect configuration |
| `completions <bash\|zsh\|fish\|…>` | Shell completions |
| `update [--check] [--force] [--version T]` | Self-update from GitHub releases (SHA-256 verified) |

A shared name (`-a 4` creates four sessions named `refactor`) selects the whole
group for `finish` and `kill`; commands that act on one session ask for a full id.

### `gmux git`

Works on the current repo, or on a session's worktree with `-s <session>`.

| | |
|---|---|
| `status [--short]` | Branch, upstream, ahead/behind, staged/unstaged/untracked/conflicted |
| `diff` · `log` · `blame` | `--popup` shows them in a tmux popup |
| `stash list\|push\|pop\|apply\|drop\|show` | |
| `commit -m MSG [-a] [--amend]` | |
| `branch [name] [--from X]` | List, or create and switch (refused inside session worktrees) |
| `merge <branch> [--no-ff\|--squash]` | Stops with a list of conflicted files |
| `rebase [onto] [--abort\|--continue]` · `sync` | `sync` fetches and rebases onto the latest base |
| `push [-u] [--force-with-lease]` · `pull` | |
| `conflicts` · `resolve <file> --take ours\|theirs\|both` | Hunk-level resolution that keeps the non-conflicting parts of the file |
| `pr [--title T] [--draft]` | Opens a PR with `gh` |
| `prune-branches [-n]` | Deletes merged `gmux-*` branches that no session uses |

## More commands

| Area | Commands |
|---|---|
| **Supervise** | `watch [--once]` · `verify <s> [--fix N]` · `ask <s> <text>` · `resume <s> [prompt] [-A agent]` · `restore [--all]` · launch with `--timeout 30m`, `--max-cost 5` |
| **Orchestrate** | `--max-parallel N` · `--needs <s>` · `--then 'agent::prompt'` · `-A a -A b` (race) + `compare` / `pick [--best]` · `batch tasks.toml` · `overlap` · `-t template --var k=v` |
| **Review & land** | `review <s>` (`--list`, `--reject path`) · `finish --pr [--draft]` · `finish --paths a b` · `finish --rebase` · `issue <N>` · `review-pr <N>` · `scan <s>` |
| **Safety** | `--sandbox` · `checkpoint` / `checkpoints` / `undo <s> [N]` · `gc [--prune]` · `provenance [rev]` |
| **Navigate** | `ui` (dashboard) · `tile` · `jump` · `path` · `open` · `shell-init` · `prompt` · `remote <host> …` |
| **Records** | `history [term]` · `report <s>` · `replay <id>` · `stats` · `export` |
| **Setup** | `init` · `agents` · `prompts` · `config schema` · `man [--dir D]` · `mcp` |
| **git extras** | `git bisect` · `git revert` · `git cherry-pick` · `git fixup [--squash]` |

A session named like a subcommand (`ask`, `list`, …) must be launched with `gmux run <name> <prompt>`.

### What the supervisor does

`gmux` starts a small detached supervisor per session (`gmux _supervise`; disable with
`"supervise": false`). Exit detection never depends on it. It adds: *waiting for you* detection
(prompt patterns on stable output, or `idle_minutes`), `--timeout`, `--max-cost` (via `cost_pattern`),
lost-pane detection, notifications (desktop, `ntfy`, webhook) and periodic **checkpoints**
(hidden `refs/gmux/ckpt/*` commits; `gmux undo` rewinds to one — including commits made since).

### Verify gate, secrets, provenance

`"verify": ["cargo test"]` must pass before any merge/PR (`--no-verify` skips; `verify --fix N` hands failures
back to the agent). Changes are scanned for secrets (`secret_scan`, `--allow-secrets`). Merged commits get
`refs/notes/gmux` notes (`gmux provenance`) and auto-commits carry `Gmux-Session` trailers.

### Isolation

`--sandbox` confines writes to the worktree and `.git` (macOS Seatbelt, Linux bubblewrap, or Docker;
`sandbox.network=false` also blocks the network). `provision.share` clones/symlinks gitignored dirs
(`node_modules`, `target`) instead of reinstalling. `port_base` gives each session `GMUX_PORT`.
`sparse` / `--sparse dir` keeps monorepo worktrees small; submodules are initialised automatically.

### Not included

Windows (tmux is the premise). tmux control mode: the pane wrapper plus the supervisor already cover
exit and lost-pane detection, so it would add complexity without new capability.

## Configuration

Layers, later overriding earlier (objects merge key by key; arrays and scalars
are replaced). A malformed file is an error that names the file.

1. `~/.gmuxrc` · 2. `~/.gmux/config.json` · 3. `<repo>/.gmuxrc` ·
4. `<repo>/.gmux/config.json` · 5. `./.gmuxrc`

```json
{
  "default_agent": "claude",
  "agents": {
    "claude": "claude",
    "aider": "aider --message {prompt}"
  },
  "commit_message": "gmux: {name} agent changes",
  "provision": { "copy": [".env", ".env.*"], "commands": ["npm ci"] },
  "hooks": [{ "event": "session-end", "command": "notify-send \"$SESSION_NAME done\"" }],
  "mouse": true,
  "prefix": "C-a",
  "status_bar": { "enabled": true, "interval": 5, "git": true },
  "keys": [{ "key": "g", "command": "display-popup -E 'gmux git status'" }]
}
```

`gmux config init` writes a fuller sample. Agent commands get the prompt appended
(`claude "<prompt>"`); put `{prompt}` where it should go instead if the agent
needs it elsewhere. `-A` accepts a preset name or a literal command.

### Provisioning

Files matching `provision.copy` (globs relative to the repo root, minus anything in
`.gmuxignore`) are copied into each new worktree unless the checkout already has
them. Then `provision.commands` run inside the worktree, then `.gmux/provision.sh <worktree>`
if present. gmux no longer guesses your package manager; add `"npm ci"` / `"uv sync"` yourself.

### Hooks

Events: `session-start`, `session-end`, `session-merge`, `session-discard`,
`pane-create`, `pane-kill`, `window-create`, `window-kill`, `git-commit`, `git-merge`.
Context arrives as environment variables — `SESSION_ID`, `SESSION_NAME`, `WORKTREE_PATH`,
`BRANCH_NAME`, `REPO_ROOT`, `PANE_ID`, `WINDOW_ID`, `GMUX_EVENT`, plus `EXIT_CODE` for
`session-end` — so a hostile name can never inject shell commands. Hooks time out after 30 s.

### tmux

`gmux tmux-conf --write` creates `~/.gmux/tmux.conf` (mouse, prefix, status bar showing
`●running ✓done ✗failed │ branch*↑↓`, your key bindings); add `source-file ~/.gmux/tmux.conf`
to `~/.tmux.conf`, or use `--apply` for a running server.

Outside tmux, gmux creates a detached tmux session named `gmux`; `gmux attach <name>` takes you there.

## Migrating from the TypeScript/Go version

- The old `gmux scripts …` (Python/Ruby) are now native: `cleanup`/`health` → `doctor --fix`,
  `export` → `export`, `stats` → `stats`, `auto-commit` → `git commit -a`, `branch-cleanup` →
  `git prune-branches`, `conflict-helper` → `git conflicts` / `git resolve`, `pr-ready` → `git pr`,
  `logger`/`watcher` → `log -f`, `notifier` → hooks.
- Merge is **opt-in**: the old `[Y/n]` prompt defaulted to yes; `finish` defaults to *keep*.
- `gmux <name> <prompt>` returns immediately; add `--wait` for the old blocking behaviour.
- An old `~/.gmux/sessions.json` is moved aside to `sessions.json.bak-<timestamp>`, never deleted.
  Old `config.json` keys (`prefixKey`, `keyBindings`, …) are still read.

## Development

```sh
cargo test          # unit tests + end-to-end tests (real git, private tmux server)
cargo clippy --all-targets -- -D warnings
```

The end-to-end suite starts its own tmux server (`tmux -L <unique>`), so it never touches
yours. Set `GMUX_HOME` to relocate state and `GMUX_TMUX_SOCKET` to use a private tmux server.

## License

MIT
