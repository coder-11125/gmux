//! Command-line interface definition (clap).

use clap::{Args, Parser, Subcommand, ValueEnum};
use clap_complete::Shell;
use std::path::PathBuf;

#[derive(Parser, Debug)]
#[command(
    name = "gmux",
    version,
    about = "Run AI coding agents in isolated git worktrees, supervised through tmux",
    args_conflicts_with_subcommands = true,
    subcommand_precedence_over_arg = true,
    after_help = "\
EXAMPLES:
  gmux fix-auth \"Fix the login bug\" -A claude        one agent, one worktree
  gmux refactor \"Split utils.ts\" -A codex -a 4 -p    four agents, one window, four panes
  gmux fix-auth \"...\" -A aider --wait --auto-merge   block until done, then merge
  gmux list                                           sessions and their state
  gmux diff fix-auth                                  everything the agent changed
  gmux finish fix-auth --merge                        merge the branch, clean up
  gmux doctor --fix                                   repair stale state
"
)]
pub struct Cli {
    #[command(flatten)]
    pub launch: LaunchArgs,
    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Args, Debug, Clone, Default)]
pub struct LaunchArgs {
    /// Session name (letters, digits, '-', '_', '.')
    pub session: Option<String>,
    /// Prompt for the agent ('-' reads it from stdin)
    pub prompt: Option<String>,
    /// Read the prompt from a file instead
    #[arg(short = 'f', long, value_name = "FILE", conflicts_with = "prompt")]
    pub prompt_file: Option<PathBuf>,
    /// Agent command or preset name (overrides .gmuxrc). Repeat to race
    /// several agents on the same task: -A claude -A codex
    #[arg(short = 'A', long)]
    pub agent: Vec<String>,
    /// Number of agent instances (default: one per -A, or 1)
    #[arg(short = 'a', long)]
    pub agents: Option<usize>,
    /// Put all agents in one window as split panes
    #[arg(short = 'p', long)]
    pub panes: bool,
    /// Branch/commit the agents start from (default: current branch)
    #[arg(long)]
    pub base: Option<String>,
    /// Block until every agent exits, then offer to merge
    #[arg(short = 'w', long)]
    pub wait: bool,
    /// Merge each successful agent's branch automatically (implies --wait)
    #[arg(long)]
    pub auto_merge: bool,
    /// Skip copying config files and running setup commands
    #[arg(long)]
    pub no_provision: bool,
    /// Build the prompt from a template (.gmux/prompts/<NAME>.md)
    #[arg(short = 't', long, value_name = "NAME")]
    pub template: Option<String>,
    /// Template variable, repeatable: --var issue=123
    #[arg(long = "var", value_name = "KEY=VALUE")]
    pub vars: Vec<String>,
    /// Run these agents in order in the same worktree after the first succeeds
    /// (`agent` or `agent::prompt`), e.g. --then 'claude::review the diff'
    #[arg(long = "then", value_name = "AGENT[::PROMPT]")]
    pub then: Vec<String>,
    /// Start at most this many agents at once; queue the rest
    #[arg(long, value_name = "N")]
    pub max_parallel: Option<usize>,
    /// Do not start until these sessions are done (their work is merged in)
    #[arg(long = "needs", value_name = "SESSION")]
    pub needs: Vec<String>,
    /// Confine the agent's file writes to its worktree (OS sandbox)
    #[arg(long, conflicts_with = "no_sandbox")]
    pub sandbox: bool,
    /// Do not sandbox even if the config enables it
    #[arg(long)]
    pub no_sandbox: bool,
    /// Keep only these directories in the new worktrees (sparse checkout)
    #[arg(long, value_name = "DIR")]
    pub sparse: Vec<String>,
    /// Stop agents that run longer than this (e.g. 30m, 2h)
    #[arg(long, value_name = "DURATION")]
    pub timeout: Option<String>,
    /// Stop agents whose reported cost exceeds this many USD (needs cost_pattern)
    #[arg(long, value_name = "USD")]
    pub max_cost: Option<f64>,
}

/// The launch options that make sense when the prompt comes from elsewhere.
#[derive(Args, Debug, Clone, Default)]
pub struct AgentArgs {
    #[arg(short = 'A', long)]
    pub agent: Vec<String>,
    #[arg(short = 'a', long)]
    pub agents: Option<usize>,
    #[arg(short = 'p', long)]
    pub panes: bool,
    #[arg(short = 'w', long)]
    pub wait: bool,
    #[arg(long)]
    pub auto_merge: bool,
    #[arg(long, value_name = "DURATION")]
    pub timeout: Option<String>,
    #[arg(long, value_name = "USD")]
    pub max_cost: Option<f64>,
    #[arg(long, value_name = "N")]
    pub max_parallel: Option<usize>,
    #[arg(long)]
    pub no_provision: bool,
}

impl AgentArgs {
    pub fn into_launch(self) -> LaunchArgs {
        LaunchArgs {
            agent: self.agent,
            agents: self.agents,
            panes: self.panes,
            wait: self.wait,
            auto_merge: self.auto_merge,
            timeout: self.timeout,
            max_cost: self.max_cost,
            max_parallel: self.max_parallel,
            no_provision: self.no_provision,
            ..LaunchArgs::default()
        }
    }
}

// Parsed once at startup; boxing the big variants would only add noise.
#[allow(clippy::large_enum_variant)]
#[derive(Subcommand, Debug)]
pub enum Command {
    /// Launch agents (same as `gmux <session> <prompt>`)
    Run(LaunchArgs),
    /// List tracked sessions
    #[command(visible_alias = "ls")]
    List {
        #[arg(long)]
        json: bool,
        /// Show prompt, base and window columns
        #[arg(short, long)]
        verbose: bool,
        /// Refresh every 2 seconds
        #[arg(short, long)]
        watch: bool,
    },
    /// Show everything about one session
    Status { session: String },
    /// Attach your terminal to a session's tmux window
    Attach {
        session: String,
        /// Read-only attach
        #[arg(short, long)]
        read_only: bool,
    },
    /// Detach the tmux client
    Detach {
        session: Option<String>,
        /// Detach every client of the session
        #[arg(long)]
        all: bool,
    },
    /// Discard a session (worktree, branch, window) — or kill a raw window/pane
    Kill {
        /// Session name or id
        session: Option<String>,
        /// Kill a tmux window by id (@N)
        #[arg(long)]
        window: Option<String>,
        /// Kill a tmux pane by id (%N)
        #[arg(long)]
        pane: Option<String>,
        /// Skip the confirmation prompt
        #[arg(short = 'y', long, visible_alias = "force")]
        yes: bool,
    },
    /// Rename a session (and its tmux window)
    Rename { session: String, new_name: String },
    /// Merge, squash, discard or keep finished sessions
    Finish(FinishArgs),
    /// Type text into an agent's pane
    Send {
        session: String,
        /// Text to type (may start with '-')
        #[arg(allow_hyphen_values = true)]
        text: String,
        /// Do not press Enter afterwards
        #[arg(long)]
        no_enter: bool,
    },
    /// Show or follow an agent's output
    Log {
        session: String,
        /// Keep printing new output (Ctrl-C to stop)
        #[arg(short, long)]
        follow: bool,
        /// Lines of scrollback to show
        #[arg(short = 'n', long, default_value_t = 200)]
        lines: u32,
    },
    /// Show everything a session changed versus its base
    Diff {
        session: Option<String>,
        #[arg(long)]
        stat: bool,
        #[arg(long)]
        name_only: bool,
        /// Only staged changes
        #[arg(long)]
        staged: bool,
        /// Compare against this revision instead of the session's base commit
        #[arg(long)]
        base: Option<String>,
        /// Restrict to a path
        #[arg(long)]
        path: Option<String>,
        #[arg(long)]
        no_pager: bool,
    },
    /// Git helpers for a session or the current repo
    Git(GitArgs),
    /// Manage tmux windows
    #[command(subcommand)]
    Window(WindowCmd),
    /// Manage tmux panes
    #[command(subcommand)]
    Pane(PaneCmd),
    /// Check (and repair) state against git and tmux reality
    Doctor {
        #[arg(long)]
        json: bool,
        /// Apply safe repairs
        #[arg(long)]
        fix: bool,
        #[arg(short, long)]
        verbose: bool,
    },
    /// Usage statistics
    Stats {
        #[arg(long)]
        json: bool,
    },
    /// Export sessions and history as JSON
    Export {
        #[arg(short, long)]
        output: Option<PathBuf>,
    },
    /// Inspect or initialise configuration
    #[command(subcommand)]
    Config(ConfigCmd),
    /// Generate tmux settings (mouse, status bar, key bindings)
    TmuxConf {
        /// Write ~/.gmux/tmux.conf
        #[arg(long)]
        write: bool,
        /// Apply to the running tmux server now
        #[arg(long)]
        apply: bool,
    },
    /// One-line summary for the tmux status bar
    StatusLine { path: Option<PathBuf> },
    /// Print a shell completion script
    Completions { shell: Shell },
    /// Update gmux from GitHub releases
    Update {
        /// Only report whether an update exists
        #[arg(long)]
        check: bool,
        /// Reinstall even if already current
        #[arg(long)]
        force: bool,
        /// Install a specific tag (e.g. v0.4.0)
        #[arg(long)]
        version: Option<String>,
    },
    /// Run the configured verify commands in a session's worktree
    Verify {
        session: String,
        /// On failure, hand the output to the agent and retry up to N times
        #[arg(long, value_name = "N", default_value_t = 0)]
        fix: u32,
    },
    /// Start a finished/failed agent again in its existing worktree
    Resume {
        session: String,
        /// What to tell the agent (default: continue where it left off)
        prompt: Option<String>,
        /// Use this agent (preset or command) instead of the recorded one
        #[arg(short = 'A', long)]
        agent: Option<String>,
    },
    /// Send a follow-up prompt once the agent is idle (resumes it if it exited)
    Ask {
        session: String,
        #[arg(allow_hyphen_values = true)]
        text: String,
        /// Give up waiting for the agent to go idle after this long
        #[arg(long, default_value = "5m")]
        wait: String,
    },
    /// Launch many tasks from a TOML file ([[task]] entries with needs/then)
    Batch {
        file: PathBuf,
        /// Block until every task finishes
        #[arg(short = 'w', long)]
        wait: bool,
        /// Merge each successful task automatically (implies --wait)
        #[arg(long)]
        auto_merge: bool,
        /// Start at most this many agents at once
        #[arg(long, value_name = "N")]
        max_parallel: Option<usize>,
    },
    /// Show files that more than one session is editing
    Overlap {
        #[arg(long)]
        json: bool,
    },
    /// Compare the sessions of a race (same name): status, size, verify, cost
    Compare {
        name: String,
        /// Run the verify commands for each finished session
        #[arg(long)]
        verify: bool,
    },
    /// Keep one session of a race: merge it, discard the others
    Pick {
        name: String,
        /// Session id to keep
        id: Option<String>,
        /// Keep the smallest session that passes verify
        #[arg(long, conflicts_with = "id")]
        best: bool,
        #[arg(short = 'y', long)]
        yes: bool,
        #[arg(long)]
        no_verify: bool,
    },
    /// Walk through a session's changed files and reject what you don't want
    Review {
        session: String,
        /// Only list the changed files
        #[arg(long)]
        list: bool,
        /// Revert these files without asking (repeatable)
        #[arg(long, value_name = "PATH")]
        reject: Vec<String>,
        /// Hunk-level review with git's own prompts
        #[arg(long)]
        hunks: bool,
    },
    /// Start an agent on a GitHub issue (needs `gh`)
    Issue {
        number: u64,
        #[command(flatten)]
        launch: AgentArgs,
    },
    /// Start a review agent on a GitHub pull request (needs `gh`)
    ReviewPr {
        number: u64,
        #[command(flatten)]
        launch: AgentArgs,
    },
    /// Snapshot a session's worktree now (hidden commit; never touches the branch)
    Checkpoint {
        session: String,
        #[arg(short, long, default_value = "gmux: manual checkpoint")]
        message: String,
    },
    /// List a session's checkpoints, newest first
    Checkpoints { session: String },
    /// Restore a session's worktree to a checkpoint (undoable: it snapshots first)
    Undo {
        session: String,
        /// 1 = newest checkpoint; or a commit hash prefix
        #[arg(default_value = "1")]
        which: String,
    },
    /// Show which session and agent produced a commit
    Provenance {
        /// Commit (default HEAD)
        rev: Option<String>,
    },
    /// Show disk use per session; --prune removes merged/empty ones and orphans
    Gc {
        /// Only sessions that finished at least this long ago (e.g. 7d)
        #[arg(long, value_name = "AGE")]
        older: Option<String>,
        /// Actually remove what is marked prunable
        #[arg(long)]
        prune: bool,
        /// Also remove finished sessions with unmerged work (asks first)
        #[arg(long)]
        force: bool,
        #[arg(short = 'y', long)]
        yes: bool,
    },
    /// Scan a session's changes for secrets
    Scan { session: String },
    /// One window showing a live view of every running session
    Tile {
        /// Include finished sessions
        #[arg(long)]
        all: bool,
        /// Attach to the tile window afterwards
        #[arg(long)]
        attach: bool,
    },
    /// Pick a session (fzf if installed) and switch to its window
    Jump { session: Option<String> },
    /// Start agents again for sessions that lost their tmux window (e.g. after a reboot)
    Restore {
        sessions: Vec<String>,
        #[arg(long)]
        all: bool,
    },
    /// Print a session's worktree path (see `shell-init` for `gcd`)
    Path { session: String },
    /// Print shell functions: gcd, prompt segment, completions
    ShellInit { shell: String },
    /// Short status for a shell prompt
    Prompt,
    /// Open a session's worktree in your editor
    Open {
        session: String,
        /// Editor command (default: config `editor`, $VISUAL, $EDITOR, code)
        #[arg(long)]
        editor: Option<String>,
    },
    /// Run gmux on another machine over SSH
    Remote {
        host: String,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Set up gmux for this repository (detects verify/share/setup commands)
    Init {
        /// Accept detected defaults without asking
        #[arg(short = 'y', long)]
        yes: bool,
        /// Print the config instead of writing it
        #[arg(long)]
        print: bool,
        #[arg(long)]
        force: bool,
    },
    /// Finished sessions (merged, discarded, ...), newest first
    History {
        /// Only entries whose id, agent, prompt or outcome contain this
        search: Option<String>,
        #[arg(short = 'n', long, default_value_t = 20)]
        limit: usize,
        #[arg(long)]
        json: bool,
    },
    /// Markdown report for a session (prompt, agent, size, verify, files)
    Report {
        session: String,
        #[arg(short, long)]
        output: Option<PathBuf>,
    },
    /// Print a recorded agent log, even after the session is gone
    Replay {
        /// Session id or unique prefix
        session: String,
        /// Keep terminal escape sequences
        #[arg(long)]
        raw: bool,
        /// Only the last N lines
        #[arg(short = 'n', long)]
        lines: Option<usize>,
    },
    /// Generate man pages (stdout, or into --dir)
    Man {
        #[arg(long)]
        dir: Option<PathBuf>,
    },
    /// Serve gmux as an MCP server on stdio (tools: launch, list, status, log, diff, ask, finish)
    Mcp,
    /// Live terminal dashboard of all sessions
    Ui,
    /// List prompt templates
    Prompts,
    /// List agent presets and whether they are installed
    Agents,
    /// Supervise running agents in the foreground (waiting, timeouts, budgets)
    Watch {
        /// Do one pass and exit
        #[arg(long)]
        once: bool,
    },
    /// Internal: detached supervisor for one session
    #[command(name = "_supervise", hide = true)]
    Supervise { id: String },
    /// Internal: called by the agent wrapper when an agent exits
    #[command(name = "_exit", hide = true)]
    Exit { id: String, code: i32 },
}

#[derive(Args, Debug)]
pub struct FinishArgs {
    /// Sessions (name or id); a shared name selects every instance
    #[arg(required_unless_present = "all")]
    pub sessions: Vec<String>,
    /// Every session that is no longer running
    #[arg(long, conflicts_with = "sessions")]
    pub all: bool,
    /// Merge into the base branch
    #[arg(long, conflicts_with_all = ["squash", "discard", "keep"])]
    pub merge: bool,
    /// Squash-merge into the base branch
    #[arg(long, conflicts_with_all = ["discard", "keep"])]
    pub squash: bool,
    /// Throw the work away
    #[arg(long, conflicts_with = "keep")]
    pub discard: bool,
    /// Leave everything in place
    #[arg(long)]
    pub keep: bool,
    /// Finish even if the agent is still running
    #[arg(long)]
    pub force: bool,
    /// Answer yes to confirmations
    #[arg(short = 'y', long)]
    pub yes: bool,
    /// Rebase each session onto the current base branch before merging
    /// (lands many sessions one after another without conflicts between them)
    #[arg(long)]
    pub rebase: bool,
    /// Take only these paths from the session (it is kept afterwards)
    #[arg(long, num_args = 1.., value_name = "PATH")]
    pub paths: Vec<String>,
    /// Push the branch and open a pull request instead of merging
    #[arg(long, conflicts_with_all = ["merge", "squash", "discard", "keep"])]
    pub pr: bool,
    /// With --pr: open it as a draft
    #[arg(long)]
    pub draft: bool,
    /// Fail instead of auto-committing uncommitted work
    #[arg(long)]
    pub no_commit: bool,
    /// Skip the configured verify commands
    #[arg(long)]
    pub no_verify: bool,
    /// Merge even if the secret scan flags the changes
    #[arg(long)]
    pub allow_secrets: bool,
    /// Skip git hooks (pre-commit) for the auto-commit
    #[arg(long)]
    pub no_hooks: bool,
    /// Always create a merge commit
    #[arg(long)]
    pub no_ff: bool,
    /// Commit message for the auto-commit
    #[arg(short, long)]
    pub message: Option<String>,
}

#[derive(Args, Debug)]
pub struct GitArgs {
    /// Operate on this session's worktree instead of the current directory
    #[arg(short, long, global = true)]
    pub session: Option<String>,
    #[command(subcommand)]
    pub cmd: GitCmd,
}

#[derive(Subcommand, Debug)]
pub enum GitCmd {
    /// Branch, upstream, ahead/behind and change counts
    Status {
        /// Machine-friendly one-liner
        #[arg(long)]
        short: bool,
    },
    Diff {
        #[arg(long)]
        staged: bool,
        #[arg(long)]
        stat: bool,
        /// Show in a tmux popup
        #[arg(long)]
        popup: bool,
        paths: Vec<String>,
    },
    Log {
        #[arg(short = 'n', long, default_value_t = 20)]
        count: u32,
        #[arg(long)]
        graph: bool,
        #[arg(long)]
        popup: bool,
    },
    Blame {
        file: String,
        /// Line range, e.g. 10,20
        #[arg(short = 'L', long)]
        lines: Option<String>,
        #[arg(long)]
        popup: bool,
    },
    #[command(subcommand)]
    Stash(StashCmd),
    Commit {
        #[arg(short, long)]
        message: String,
        /// Stage everything first (including untracked files)
        #[arg(short, long)]
        all: bool,
        #[arg(long)]
        amend: bool,
    },
    /// Create and switch to a branch, or list branches when no name is given
    Branch {
        name: Option<String>,
        /// Start point
        #[arg(long)]
        from: Option<String>,
    },
    Merge {
        branch: String,
        #[arg(long)]
        no_ff: bool,
        #[arg(long)]
        squash: bool,
    },
    /// Rebase onto a branch (default: the session's base branch)
    Rebase {
        onto: Option<String>,
        #[arg(long = "abort", conflicts_with = "cont")]
        abort: bool,
        #[arg(long = "continue")]
        cont: bool,
    },
    /// Fetch and rebase onto the latest base branch
    Sync,
    Push {
        #[arg(short = 'u', long)]
        set_upstream: bool,
        #[arg(long)]
        force_with_lease: bool,
    },
    Pull,
    /// List conflicted files and their hunks
    Conflicts,
    /// Resolve a conflicted file
    Resolve {
        file: String,
        #[arg(value_enum, long, default_value_t = SideArg::Ours)]
        take: SideArg,
    },
    /// Open a pull request with the GitHub CLI
    Pr {
        #[arg(long)]
        title: Option<String>,
        #[arg(long)]
        body: Option<String>,
        #[arg(long)]
        draft: bool,
    },
    /// Binary-search for the commit that broke something (passes args to git bisect)
    Bisect {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, required = true)]
        args: Vec<String>,
    },
    /// Revert a commit with a new commit
    Revert {
        rev: String,
        /// Stage the revert without committing
        #[arg(long)]
        no_commit: bool,
    },
    /// Cherry-pick commits onto the current branch
    CherryPick {
        #[arg(required = true)]
        revs: Vec<String>,
    },
    /// Create a fixup commit for an earlier commit (and optionally squash it in)
    Fixup {
        rev: String,
        /// Also run an autosquash rebase
        #[arg(long)]
        squash: bool,
    },
    /// Delete local gmux-* branches that are fully merged
    PruneBranches {
        #[arg(short = 'n', long)]
        dry_run: bool,
    },
}

#[derive(ValueEnum, Debug, Clone, Copy)]
pub enum SideArg {
    Ours,
    Theirs,
    Both,
}

#[derive(Subcommand, Debug)]
pub enum StashCmd {
    List,
    Push {
        #[arg(short, long)]
        message: Option<String>,
        /// Include untracked files
        #[arg(short = 'u', long)]
        include_untracked: bool,
    },
    Pop {
        index: Option<u32>,
    },
    Apply {
        index: Option<u32>,
    },
    Drop {
        index: Option<u32>,
    },
    Show {
        index: Option<u32>,
    },
}

#[derive(Subcommand, Debug)]
pub enum WindowCmd {
    /// List windows
    List {
        /// Only this tmux session
        #[arg(short, long)]
        session: Option<String>,
    },
    Create {
        name: String,
        /// Working directory (default: current)
        #[arg(long)]
        dir: Option<PathBuf>,
    },
    Kill {
        id: Option<String>,
    },
    Rename {
        id: String,
        name: String,
    },
    Swap {
        a: String,
        b: String,
    },
    Select {
        id: String,
    },
    Next,
    Prev,
    /// Apply a layout
    Layout {
        layout: String,
        #[arg(long)]
        window: Option<String>,
    },
}

#[derive(Subcommand, Debug)]
pub enum PaneCmd {
    List {
        #[arg(long)]
        window: Option<String>,
    },
    Split {
        /// horizontal = side by side, vertical = stacked
        #[arg(short, long, default_value = "horizontal")]
        direction: String,
        /// Cells or percentage like 30%
        #[arg(long)]
        size: Option<String>,
        #[arg(long)]
        target: Option<String>,
        /// Working directory for the new pane
        #[arg(long)]
        dir: Option<PathBuf>,
    },
    Resize {
        direction: String,
        amount: u32,
        #[arg(long)]
        target: Option<String>,
    },
    Zoom {
        target: Option<String>,
    },
    /// Move a pane into its own window
    Break {
        target: Option<String>,
    },
    Join {
        src: String,
        dst: String,
        #[arg(short, long, default_value = "horizontal")]
        direction: String,
    },
    Kill {
        target: Option<String>,
    },
    Title {
        target: String,
        title: String,
    },
    Select {
        target: String,
    },
    Swap {
        a: String,
        b: String,
    },
    /// Mirror typing into every pane of a window
    Sync {
        #[arg(value_enum)]
        state: OnOff,
        #[arg(long)]
        window: Option<String>,
    },
    /// Print a pane's visible text and scrollback
    Capture {
        target: Option<String>,
        #[arg(short = 'n', long, default_value_t = 200)]
        lines: u32,
    },
}

#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnOff {
    On,
    Off,
}

#[derive(Subcommand, Debug)]
pub enum ConfigCmd {
    /// Print the merged configuration
    Show,
    /// List the files consulted, in precedence order
    Path,
    /// Write a sample ~/.gmux/config.json
    Init {
        #[arg(long)]
        force: bool,
    },
    /// Validate configuration and report problems
    Check,
    /// Print a JSON Schema for configuration files (for editor completion)
    Schema,
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn cli_definition_is_valid() {
        Cli::command().debug_assert();
    }

    #[test]
    fn bare_launch_form_parses() {
        let c =
            Cli::try_parse_from(["gmux", "fix", "do it", "-A", "codex", "-a", "3", "-p"]).unwrap();
        assert!(c.command.is_none());
        assert_eq!(c.launch.session.as_deref(), Some("fix"));
        assert_eq!(c.launch.prompt.as_deref(), Some("do it"));
        assert_eq!(c.launch.agents, Some(3));
        assert!(c.launch.panes);
    }

    #[test]
    fn subcommands_win_over_session_names() {
        let c = Cli::try_parse_from(["gmux", "list", "--json"]).unwrap();
        assert!(matches!(c.command, Some(Command::List { json: true, .. })));
        let c = Cli::try_parse_from(["gmux", "finish", "x", "--merge"]).unwrap();
        assert!(matches!(c.command, Some(Command::Finish(_))));
    }

    #[test]
    fn finish_flags_conflict() {
        assert!(Cli::try_parse_from(["gmux", "finish", "x", "--merge", "--discard"]).is_err());
        assert!(Cli::try_parse_from(["gmux", "finish", "x", "--keep", "--discard"]).is_err());
        assert!(Cli::try_parse_from(["gmux", "finish", "--all", "--merge"]).is_ok());
        assert!(Cli::try_parse_from(["gmux", "finish"]).is_err());
    }

    #[test]
    fn explicit_run_and_git_session_flag() {
        assert!(Cli::try_parse_from(["gmux", "run", "n", "p"]).is_ok());
        let c = Cli::try_parse_from(["gmux", "git", "-s", "abc", "status"]).unwrap();
        match c.command {
            Some(Command::Git(g)) => assert_eq!(g.session.as_deref(), Some("abc")),
            _ => panic!("expected git"),
        }
    }
}
