# CLAUDE.md

Guidance for Claude Code (claude.ai/code) when working in this repository.

## Commands

```bash
cargo build                                  # debug build -> target/debug/gmux
cargo build --release                        # release build
cargo test                                   # unit + end-to-end tests
cargo test --lib                             # fast unit tests only
cargo test --test e2e <name>                 # one end-to-end test
cargo clippy --all-targets -- -D warnings    # must pass (CI enforces)
cargo fmt --all                              # CI enforces `--check`
```

The e2e tests need `git` and `tmux` ≥ 3.2 installed. They use a private tmux server
(`GMUX_TMUX_SOCKET`) and a temp `GMUX_HOME`, so they never touch the developer's tmux
or `~/.gmux`. On some macOS versions the first run of a freshly written script takes
~3 s; `tests/e2e.rs` creates agent scripts once per run and warms them for that reason.

## What gmux is

A Rust CLI that runs AI agents in isolated git worktrees, one tmux window/pane each.
Rewritten from a TypeScript + Go + Python + Ruby implementation (still in git history
on `main`) into a single Rust crate: library in `src/lib.rs`, thin `src/main.rs`.

## Architecture

```
cli.rs            clap definitions only (Cli, Command, GitCmd, ...)
commands/         one handler module per command group; mod.rs is the dispatch
session.rs        the lifecycle: launch -> record_exit -> finish -> teardown
store.rs          sessions.json (flock + atomic rename), history.jsonl, id resolution
git.rs            typed `git` wrapper + porcelain parsers + conflict-marker logic
tmux.rs           typed `tmux` wrapper (everything addressed by @window / %pane id)
config.rs         layered JSON config, agent resolution, agent_script()
hooks.rs          lifecycle hooks (context via env vars, 30 s timeout)
provision.rs      copy .env etc. into worktrees, run setup commands
ui.rs / util.rs   output, prompts, process helpers, name validation
supervise.rs      detached per-session watcher: waiting, timeout, budget, checkpoints
verify.rs notify.rs secrets.rs sandbox.rs prompts.rs   gates, notifications, launchers
mcp.rs tui.rs     MCP server and ratatui dashboard (both drive the CLI via argv)
commands/         + orch (batch/race/overlap), land (review/issue), history (undo),
                  gc, flow (tile/jump/restore), records, init
```

### Session lifecycle

1. `session::launch`: resolve repo root (`git::main_root`, works from subdirs and
   from inside worktrees), pick the base (current branch or `--base`), create
   `gmux-<name>-<hex8>` worktrees under `<repo parent>/worktrees/<repo>/`, provision,
   **insert the store record first**, then start tmux. Any failure rolls back.
2. Each pane runs `sh -c '<agent> "$GMUX_PROMPT"; code=$?; "$GMUX_BIN" _exit "$GMUX_SESSION_ID" "$code"; exec $SHELL'`.
   The prompt travels via `tmux new-window -e GMUX_PROMPT=...`. **Never interpolate a
   prompt, branch, or name into a shell string.**
3. `gmux _exit` (hidden) calls `session::record_exit`: status `done`/`failed`, fires `session-end`.
4. `session::finish` -> `Action::{Merge,Squash,Discard,Keep,Ask}`. Merge auto-commits dirty
   work, finds where the base branch is checked out (`git::worktree_for_branch`), refuses on
   a dirty/mid-operation target, merges, aborts on conflict, then `teardown` (worktree,
   branch, store record, and tmux **last**).

### Invariants — do not break

- No shell for external programs: always `Command::new(..).arg(..)`. Shell is only used for
  user-authored config strings (agent, hooks, provision commands) and receives context via env.
- Decide git outcomes by exit status / porcelain output, never by parsing English messages.
- tmux targets are ids (`@N`, `%N`), and `session` targets use `=name` exact matching.
- Compare paths canonically (`util::canon`); macOS `/var` vs `/private/var` bit us.
- Destructive paths use `ui::confirm`, which defaults to no and errors without a TTY unless `--yes`.
- The Ctrl-C handler (`util::install_interrupt_handler`) is installed only by commands that
  poll `INTERRUPTED`, and must never delete worktrees. A test enforces this.
- Store writes go through `Store::modify` (exclusive `flock`, temp file + rename). Call
  `fs2::FileExt` methods explicitly (`FileExt::lock_shared(&f)`) — newer std has same-named
  inherent methods that would silently raise the MSRV.
- Config layer parse errors are hard errors; never swallow them.

### Environment variables

`GMUX_HOME` (state dir, default `~/.gmux`), `GMUX_TMUX_SOCKET` (private tmux server, `tmux -L`),
`NO_COLOR`. Inside panes: `GMUX_PROMPT`, `GMUX_BIN`, `GMUX_SESSION_ID`.

### Added invariants

- The queue (`Status::Queued`) is advanced by `session::dispatch_queue`, called from `record_exit`,
  `refresh_liveness`, `finish`, launch, `wait_for` and `watch`. Claims happen inside `Store::modify`.
- Never call `Store::history()`/`sessions()` from inside a `modify` closure (same-process flock deadlock).
- A pipeline stage (`then`) respawns the pane; that call must be the last thing `_exit` does.
- Checkpoints use a temporary `GIT_INDEX_FILE`; they must never touch the branch, index or worktree.
- Tests set `GMUX_NO_SUPERVISE` / `GMUX_NO_NOTIFY`; supervision tests remove the former on purpose.
- After editing, check that a `str.replace`-style edit really applied (rustfmt can reflow the target text).

## Adding a command

1. Add the variant (and any args struct) in `cli.rs`; the `cli::tests` debug-assert catches clap mistakes.
2. Add a handler in the right `commands/*.rs` and a line in `commands/mod.rs`.
3. Put pure logic in a function with unit tests; add an e2e test in `tests/e2e.rs` if it touches git/tmux.

## Releases

Tag `vX.Y.Z`; `.github/workflows/release.yml` builds `gmux-<target>.tar.gz` for four targets plus a
`SHA256SUMS`, which is exactly what `gmux update` downloads and verifies.
