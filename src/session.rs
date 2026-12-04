//! Session lifecycle: launch → run → exit → finish (merge / discard / keep).
//!
//! How completion is detected: each agent runs inside a tiny `sh -c` wrapper
//! that, when the agent exits, calls `gmux _exit <id> <code>`. That records the
//! outcome in the store immediately — no polling process, no process-tree
//! scraping, and it works even if the terminal that launched gmux is gone.
//!
//! How prompts are delivered: through the `GMUX_PROMPT` environment variable
//! of the pane (`tmux new-window -e`). The prompt is never part of any script
//! text, so quoting bugs and shell injection are structurally impossible.

use crate::config::{agent_script, Config};
use crate::git;
use crate::hooks::{self, Context as HookCtx};
use crate::notify;
use crate::provision;
use crate::store::{Session, Status, Store};
use crate::supervise;
use crate::tmux::{self, Tmux};
use crate::ui;
use crate::util::{self, canon, validate_name, INTERRUPTED};
use crate::verify;
use anyhow::{anyhow, bail, Context, Result};
use chrono::Utc;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::time::Duration;

pub struct Env {
    pub cfg: Config,
    pub store: Store,
    pub tmux: Tmux,
}

impl Env {
    /// Load configuration relative to the current directory (inside or outside
    /// a repository) and open the state store.
    pub fn load() -> Result<Env> {
        let cwd = std::env::current_dir().context("cannot determine current directory")?;
        let root = git::main_root(&cwd).ok();
        Ok(Env {
            cfg: Config::load(root.as_deref(), &cwd)?,
            store: Store::open()?,
            tmux: Tmux::from_env(),
        })
    }

    /// Config for a specific session (uses its repo and worktree layers).
    pub fn cfg_for(&self, s: &Session) -> Config {
        Config::load(Some(&s.repo_root), &s.worktree).unwrap_or_else(|_| self.cfg.clone())
    }
}

#[derive(Debug, Clone)]
pub struct LaunchOpts {
    pub name: String,
    pub prompt: String,
    pub agent: Option<String>,
    pub count: usize,
    pub panes: bool,
    pub base: Option<String>,
    pub no_provision: bool,
    /// Seconds before the agent is stopped (overrides config).
    pub timeout: Option<u64>,
    /// USD budget before the agent is stopped (overrides config).
    pub max_cost: Option<f64>,
}

pub fn check_tmux() -> Result<()> {
    let v = Tmux::version()?;
    if v < tmux::MIN_VERSION {
        bail!(
            "tmux {}.{} is too old; gmux needs {}.{} or newer (for `new-window -e`)",
            v.0,
            v.1,
            tmux::MIN_VERSION.0,
            tmux::MIN_VERSION.1
        );
    }
    Ok(())
}

pub fn launch(env: &Env, opts: &LaunchOpts) -> Result<Vec<Session>> {
    validate_name(&opts.name)?;
    if opts.prompt.trim().is_empty() {
        bail!("the agent prompt is empty");
    }
    if !(1..=32).contains(&opts.count) {
        bail!("--agents must be between 1 and 32");
    }
    check_tmux()?;

    let cwd = std::env::current_dir()?;
    let toplevel = git::toplevel(&cwd)?;
    let repo_root = git::main_root(&cwd)?;

    let base_branch = match &opts.base {
        Some(b) => b.clone(),
        None => git::current_branch(&toplevel).ok_or_else(|| {
            anyhow!(
                "HEAD is detached; pass --base <branch> to say what the agents should branch from"
            )
        })?,
    };
    let base_commit = git::rev_parse(&toplevel, &base_branch)?;

    let agent = env.cfg.resolve_agent(opts.agent.as_deref())?;
    warn_if_agent_missing(&agent);

    let tmux_session = match env.tmux.current_session() {
        Some(s) => s,
        None => {
            env.tmux.ensure_session(&env.cfg.tmux_session, &repo_root)?;
            env.cfg.tmux_session.clone()
        }
    };

    let timeout = match opts.timeout {
        Some(t) => Some(t),
        None => env
            .cfg
            .timeout
            .as_deref()
            .map(util::parse_duration)
            .transpose()?,
    };
    let wt_base = env.cfg.worktree_base(&repo_root);
    let now = Utc::now();
    let mut sessions: Vec<Session> = Vec::new();

    // Phase 1: worktrees + provisioning + records. Ctrl-C here rolls back
    // cleanly because no agent has been started yet.
    let phase1: Result<()> = (|| {
        for _ in 0..opts.count {
            if INTERRUPTED.load(Ordering::SeqCst) {
                bail!("interrupted");
            }
            let id = format!("{}-{}", opts.name, util::random_hex8());
            let branch = format!("gmux-{id}");
            let worktree = wt_base.join(format!("gmux-{id}"));
            if worktree.exists() {
                bail!("{} already exists", worktree.display());
            }
            ui::tag("create", format!("worktree {branch} (from {base_branch})"));
            git::worktree_add(&repo_root, &worktree, &branch, &base_commit)
                .with_context(|| format!("cannot create worktree for {branch}"))?;
            let worktree = canon(&worktree);
            let rec = Session {
                id: id.clone(),
                name: opts.name.clone(),
                branch,
                base_branch: base_branch.clone(),
                base_commit: base_commit.clone(),
                repo_root: repo_root.clone(),
                worktree: worktree.clone(),
                tmux_session: tmux_session.clone(),
                agent: agent.clone(),
                prompt: opts.prompt.clone(),
                created_at: now,
                updated_at: now,
                timeout_secs: timeout,
                max_cost: opts.max_cost.or(env.cfg.max_cost),
                ..Session::default()
            };
            // Record before launching so an instantly-exiting agent can find it.
            env.store.insert(rec.clone())?;
            sessions.push(rec);
            if !opts.no_provision {
                provision::provision(&env.cfg, &repo_root, &worktree)?;
            }
        }
        Ok(())
    })();
    if let Err(e) = phase1 {
        ui::warn("rolling back worktrees created so far");
        rollback(env, &sessions);
        return Err(e);
    }

    // Phase 2: start the agents.
    if let Err(e) = start_agents(env, &mut sessions, opts) {
        ui::warn("agent launch failed; rolling back");
        rollback(env, &sessions);
        return Err(e);
    }

    for s in &sessions {
        let ctx = HookCtx::for_session(s);
        hooks::fire(&env.cfg, "window-create", &ctx);
        hooks::fire(&env.cfg, "session-start", &ctx);
    }
    Ok(sessions)
}

fn warn_if_agent_missing(agent: &str) {
    let first = agent.split_whitespace().next().unwrap_or("");
    // Skip anything that is clearly shell syntax rather than a program name.
    if first.is_empty() || first.contains(['=', '$', '(', '`']) {
        return;
    }
    if util::which(first).is_none() {
        ui::warn(format!(
            "'{first}' was not found on PATH; the pane may exit immediately"
        ));
    }
}

fn pane_env(env: &Env, s: &Session, prompt: &str) -> Result<Vec<(String, String)>> {
    let exe = std::env::current_exe().context("cannot locate the gmux executable")?;
    let mut v = vec![
        ("GMUX_PROMPT".to_string(), prompt.to_string()),
        ("GMUX_BIN".to_string(), exe.display().to_string()),
        ("GMUX_SESSION_ID".to_string(), s.id.clone()),
        ("GMUX_SESSION_NAME".to_string(), s.name.clone()),
        (
            "GMUX_WORKTREE".to_string(),
            s.worktree.display().to_string(),
        ),
        ("GMUX_BRANCH".to_string(), s.branch.clone()),
    ];
    if let Some(h) = std::env::var_os("GMUX_HOME").filter(|h| !h.is_empty()) {
        v.push((
            "GMUX_HOME".to_string(),
            PathBuf::from(h).display().to_string(),
        ));
    }
    v.extend(env.tmux.child_env());
    Ok(v)
}

fn pane_argv(agent: &str) -> Vec<String> {
    let script = format!(
        "trap : INT; {}; code=$?; \"$GMUX_BIN\" _exit \"$GMUX_SESSION_ID\" \"$code\" >/dev/null 2>&1; exec \"${{SHELL:-sh}}\"",
        agent_script(agent)
    );
    vec!["sh".into(), "-c".into(), script, "gmux-agent".into()]
}

fn start_agents(env: &Env, sessions: &mut [Session], opts: &LaunchOpts) -> Result<()> {
    let total = sessions.len();
    let mut first_pane: Option<(String, String)> = None; // (window_id, pane_id) of the shared window
    for (i, slot) in sessions.iter_mut().enumerate() {
        let (window_id, pane_id) = {
            let s = &*slot;
            let penv = pane_env(env, s, &env.cfg.with_context(&s.repo_root, &s.prompt))?;
            let argv = pane_argv(&s.agent);
            if opts.panes && i > 0 {
                let (w, anchor) = first_pane.clone().expect("first pane exists");
                let p =
                    env.tmux
                        .split_window(&anchor, &s.worktree, i % 2 == 1, None, &penv, &argv)?;
                ui::tag("pane", format!("{} → {p}", s.id));
                (w, p)
            } else {
                let wname = if total == 1 || opts.panes {
                    opts.name.clone()
                } else {
                    format!("{}-{}", opts.name, i + 1)
                };
                let (w, p) =
                    env.tmux
                        .new_window(&s.tmux_session, &s.worktree, &wname, &penv, &argv)?;
                ui::tag("window", format!("{} → {w}", s.id));
                if opts.panes {
                    first_pane = Some((w.clone(), p.clone()));
                }
                (w, p)
            }
        };
        if env.cfg.log_output {
            let _ = std::fs::create_dir_all(env.store.log_dir());
            let log = env.store.log_dir().join(format!("{}.log", slot.id));
            let _ = env.tmux.pipe_pane(
                &pane_id,
                &format!("cat >> {}", util::sh_quote(&log.display().to_string())),
            );
        }
        *slot = env.store.update(&slot.id, |r| {
            r.window_id = window_id.clone();
            r.pane_id = pane_id.clone();
            r.started_at = Some(Utc::now());
        })?;
        supervise::spawn(env, &slot.id);
    }
    if opts.panes && total > 1 {
        if let Some((w, _)) = &first_pane {
            let _ = env.tmux.select_layout(w, "tiled");
        }
    }
    Ok(())
}

/// Start the agent again in an existing session's worktree (after it exited,
/// failed, timed out or was lost). `agent` overrides the command; otherwise the
/// agent's resume command is used (`claude --continue`, or the same command).
pub fn resume(
    env: &Env,
    s: &Session,
    prompt: Option<&str>,
    agent: Option<&str>,
) -> Result<Session> {
    check_tmux()?;
    let s = env.store.get(&s.id)?.unwrap_or_else(|| s.clone());
    if s.status == Status::Running && env.tmux.pane_exists(&s.pane_id) {
        bail!(
            "{}: the agent is still running (use `gmux ask` or `gmux send` to talk to it)",
            s.id
        );
    }
    if !s.worktree.is_dir() {
        bail!("{}: worktree {} is gone", s.id, s.worktree.display());
    }
    let cfg = env.cfg_for(&s);
    let agent_cmd = match agent {
        Some(a) => cfg.resolve_agent(Some(a))?,
        None => cfg.resume_command(&s.agent),
    };
    let prompt = prompt.unwrap_or("Continue where you left off.");
    if env.tmux.pane_exists(&s.pane_id) {
        close_tmux(env, &s);
    }
    if !env.tmux.has_session(&s.tmux_session) {
        env.tmux.ensure_session(&s.tmux_session, &s.repo_root)?;
    }
    let penv = pane_env(env, &s, &cfg.with_context(&s.repo_root, prompt))?;
    let (w, p) = env.tmux.new_window(
        &s.tmux_session,
        &s.worktree,
        &s.name,
        &penv,
        &pane_argv(&agent_cmd),
    )?;
    if cfg.log_output {
        let _ = std::fs::create_dir_all(env.store.log_dir());
        let log = env.store.log_dir().join(format!("{}.log", s.id));
        let _ = env.tmux.pipe_pane(
            &p,
            &format!("cat >> {}", util::sh_quote(&log.display().to_string())),
        );
    }
    let updated = env.store.update(&s.id, |r| {
        r.window_id = w.clone();
        r.pane_id = p.clone();
        r.status = Status::Running;
        r.exit_code = None;
        r.finished_at = None;
        r.started_at = Some(Utc::now());
        r.reason = None;
        r.waiting = false;
        r.last_hash = 0;
        r.cost_usd = None;
        r.verified = None;
        r.agent = agent_cmd.clone();
    })?;
    supervise::spawn(env, &updated.id);
    ui::tag("resume", format!("{} → {w}", updated.id));
    Ok(updated)
}

/// Undo a partial launch: windows, worktrees, branches, records.
pub fn rollback(env: &Env, sessions: &[Session]) {
    for s in sessions {
        let _ = teardown(env, s);
    }
}

/// Called by the pane wrapper (`gmux _exit`) when an agent exits.
pub fn record_exit(env: &Env, id: &str, code: i32) -> Result<()> {
    let updated = env.store.modify(|st| {
        Ok(st.sessions.iter_mut().find(|s| s.id == id).map(|s| {
            // A session already marked finished/lost keeps its first outcome.
            if s.status == Status::Running || s.status == Status::Lost {
                s.status = if code == 0 {
                    Status::Done
                } else {
                    Status::Failed
                };
                s.exit_code = Some(code);
                s.finished_at = Some(Utc::now());
                s.updated_at = Utc::now();
            }
            s.clone()
        }))
    })?;
    if let Some(s) = updated {
        let cfg = env.cfg_for(&s);
        let mut ctx = HookCtx::for_session(&s);
        ctx.extra.push(("EXIT_CODE".into(), code.to_string()));
        hooks::fire(&cfg, "session-end", &ctx);
        let event = match (&s.reason, s.status) {
            (Some(r), _) => r.as_str(),
            (None, Status::Done) => "done",
            _ => "failed",
        };
        notify::notify(&cfg, event, &s);
    }
    Ok(())
}

/// Mark running sessions whose tmux pane no longer exists as `Lost`.
/// Returns the ids that changed.
pub fn refresh_liveness(env: &Env) -> Result<Vec<String>> {
    let live = env.tmux.all_pane_ids().unwrap_or_default();
    env.store.modify(|st| {
        let mut changed = Vec::new();
        for s in st.sessions.iter_mut() {
            if s.status == Status::Running && !s.pane_id.is_empty() && !live.contains(&s.pane_id) {
                s.status = Status::Lost;
                s.finished_at = Some(Utc::now());
                s.updated_at = Utc::now();
                changed.push(s.id.clone());
            }
        }
        Ok(changed)
    })
}

/// Block until none of `ids` is running, printing each transition.
/// Returns `Ok(false)` if interrupted (agents keep running).
pub fn wait_for(env: &Env, ids: &[String]) -> Result<bool> {
    let mut reported: Vec<String> = Vec::new();
    loop {
        if INTERRUPTED.load(Ordering::SeqCst) {
            return Ok(false);
        }
        refresh_liveness(env)?;
        let all = env.store.sessions()?;
        let mut pending = 0;
        for id in ids {
            match all.iter().find(|s| &s.id == id) {
                Some(s) if matches!(s.status, Status::Running | Status::Queued) => pending += 1,
                Some(s) => {
                    if !reported.contains(id) {
                        reported.push(id.clone());
                        let detail = match (s.status, s.exit_code) {
                            (Status::Done, _) => ui::paint(ui::Color::Green, "done"),
                            (Status::Failed, c) => ui::paint(
                                ui::Color::Red,
                                &format!("failed (exit {})", c.unwrap_or(-1)),
                            ),
                            _ => ui::paint(ui::Color::Yellow, "lost (pane disappeared)"),
                        };
                        ui::tag("exit", format!("{id}: {detail}"));
                    }
                }
                None => {
                    if !reported.contains(id) {
                        reported.push(id.clone());
                    }
                }
            }
        }
        if pending == 0 {
            return Ok(true);
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

// ---------------------------------------------------------------------------
// Finish
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Ask on the terminal.
    Ask,
    Merge,
    Squash,
    Discard,
    Keep,
}

#[derive(Debug, Clone)]
pub struct FinishOpts {
    pub action: Action,
    /// Finish even though the agent is still running.
    pub force: bool,
    /// Skip confirmation prompts.
    pub yes: bool,
    /// Commit uncommitted work before merging (default true).
    pub commit: bool,
    /// Run the configured verify commands before merging (default true).
    pub verify: bool,
    pub no_ff: bool,
    pub message: Option<String>,
}

impl Default for FinishOpts {
    fn default() -> Self {
        FinishOpts {
            action: Action::Ask,
            force: false,
            yes: false,
            commit: true,
            verify: true,
            no_ff: false,
            message: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Merged,
    Discarded,
    Kept,
}

#[derive(Debug, Clone)]
pub struct Summary {
    pub commits: usize,
    pub dirty: bool,
    pub worktree_exists: bool,
}

pub fn summarize(s: &Session) -> Summary {
    let worktree_exists = s.worktree.is_dir();
    let dirty = worktree_exists && git::is_dirty(&s.worktree).unwrap_or(false);
    let commits = if git::branch_exists(&s.repo_root, &s.branch) {
        git::commits_between(&s.repo_root, &s.base_commit, &s.branch).unwrap_or(0)
    } else {
        0
    };
    Summary {
        commits,
        dirty,
        worktree_exists,
    }
}

pub fn finish(env: &Env, s: &Session, opts: &FinishOpts) -> Result<Outcome> {
    // Re-read: the pane wrapper may have updated the record since the caller loaded it.
    let s = env.store.get(&s.id)?.unwrap_or_else(|| s.clone());
    let live = env.tmux.pane_exists(&s.pane_id);
    if s.status == Status::Running && live && !opts.force {
        bail!(
            "{}: the agent is still running (use --force to finish anyway)",
            s.id
        );
    }

    let sum = summarize(&s);
    ui::tag(
        "finish",
        format!(
            "{} — {} commit(s){}{}",
            s.id,
            sum.commits,
            if sum.dirty {
                ", uncommitted changes"
            } else {
                ""
            },
            if sum.worktree_exists {
                ""
            } else {
                ", worktree missing"
            }
        ),
    );

    let action = match opts.action {
        Action::Ask => ask_action(&s)?,
        a => a,
    };

    match action {
        Action::Keep | Action::Ask => {
            ui::tag(
                "keep",
                format!("{} left in place ({})", s.id, s.worktree.display()),
            );
            Ok(Outcome::Kept)
        }
        Action::Discard => {
            let lost = if sum.commits > 0 || sum.dirty {
                format!(
                    "{} commit(s){} will be lost",
                    sum.commits,
                    if sum.dirty {
                        " and uncommitted changes"
                    } else {
                        ""
                    }
                )
            } else {
                "nothing to lose".to_string()
            };
            if !ui::confirm(&format!("Discard {} ({lost})?", s.id), false, opts.yes)? {
                ui::tag("keep", format!("{} left in place", s.id));
                return Ok(Outcome::Kept);
            }
            let cfg = env.cfg_for(&s);
            hooks::fire(&cfg, "session-discard", &HookCtx::for_session(&s));
            env.store.append_history(&s, "discarded").ok();
            teardown(env, &s)?;
            ui::ok(format!("discarded {}", s.id));
            Ok(Outcome::Discarded)
        }
        Action::Merge | Action::Squash => {
            merge_session(env, &s, action == Action::Squash, opts)?;
            Ok(Outcome::Merged)
        }
    }
}

fn ask_action(s: &Session) -> Result<Action> {
    if !ui::is_interactive() {
        bail!(
            "{}: choose what to do with --merge, --squash, --discard or --keep (no terminal to ask on)",
            s.id
        );
    }
    let ans = ui::prompt(&format!(
        "  {} {}: [m]erge into {}, [s]quash, [d]iscard, [k]eep (default k) ",
        ui::paint(ui::Color::Yellow, "prompt"),
        s.id,
        s.base_branch
    ))?;
    Ok(match ans.trim().to_ascii_lowercase().as_str() {
        "m" | "merge" => Action::Merge,
        "s" | "squash" => Action::Squash,
        "d" | "discard" => Action::Discard,
        _ => Action::Keep,
    })
}

fn merge_session(env: &Env, s: &Session, squash: bool, opts: &FinishOpts) -> Result<()> {
    let cfg = env.cfg_for(s);
    let repo = &s.repo_root;

    if !git::branch_exists(repo, &s.branch) {
        bail!(
            "branch '{}' no longer exists; nothing to merge (try `gmux doctor`)",
            s.branch
        );
    }

    // 1. Commit stray work so it is part of the merge instead of being lost.
    if s.worktree.is_dir() && git::is_dirty(&s.worktree)? {
        if !opts.commit {
            bail!(
                "{}: uncommitted changes in {} (commit them, or drop --no-commit)",
                s.id,
                s.worktree.display()
            );
        }
        let msg = opts
            .message
            .clone()
            .unwrap_or_else(|| cfg.commit_message_for(&s.name));
        git::out(&s.worktree, &["add", "-A"])?;
        git::out(&s.worktree, &["commit", "-m", &msg])
            .context("auto-commit failed (is user.name/user.email configured, or did a pre-commit hook fail?)")?;
        ui::tag("commit", format!("{} — {msg}", s.id));
        hooks::fire(&cfg, "git-commit", &HookCtx::for_session(s));
    }

    let ahead = git::commits_between(repo, &s.base_commit, &s.branch)?;
    if ahead == 0 {
        ui::tag(
            "merge",
            format!("{} has no new commits; nothing to merge", s.id),
        );
        env.store.append_history(s, "empty").ok();
        teardown(env, s)?;
        return Ok(());
    }

    // 1b. The verify gate: nothing merges unless the checks pass.
    if opts.verify && !cfg.verify.is_empty() {
        let out = verify::run(&cfg, s)?;
        env.store.update(&s.id, |r| r.verified = Some(out.ok)).ok();
        if !out.ok {
            bail!(
                "{}: verification failed ({}); not merging. Output:\n{}\n(fix it, or merge anyway with --no-verify)",
                s.id,
                out.failed_cmd.unwrap_or_default(),
                out.output
            );
        }
        ui::tag("verify", format!("{} passed", s.id));
    }

    // 2. Find where the base branch is checked out; refuse to guess.
    let target = git::worktree_for_branch(repo, &s.base_branch)?.ok_or_else(|| {
        anyhow!(
            "base branch '{}' is not checked out in any worktree, so there is nowhere to merge.\n\
             Check it out in your repository, or merge manually: git merge {}",
            s.base_branch,
            s.branch
        )
    })?;
    if let Some(op) = git::operation_in_progress(&target) {
        bail!(
            "{} has a {op:?} in progress; finish or abort it first",
            target.display()
        );
    }
    if git::has_tracked_changes(&target)? {
        bail!(
            "{} has uncommitted changes to tracked files; commit or stash them before merging",
            target.display()
        );
    }

    // 3. Merge. Success is decided by exit code and the unmerged-file list,
    //    never by matching message text.
    ui::tag(
        "merge",
        format!("{} ({ahead} commit(s)) → {}", s.branch, s.base_branch),
    );
    let mut args: Vec<&str> = vec!["merge"];
    if squash {
        args.push("--squash");
    } else {
        args.push("--no-edit");
        if opts.no_ff {
            args.push("--no-ff");
        }
    }
    args.push(&s.branch);
    let res = git::raw(&target, &args)?;
    if !res.ok() {
        let files = git::conflicted_files(&target);
        if squash {
            let _ = git::raw(&target, &["reset", "--merge"]);
        } else {
            let _ = git::raw(&target, &["merge", "--abort"]);
        }
        if files.is_empty() {
            bail!(
                "merge failed: {}",
                res.stderr.trim().lines().last().unwrap_or("unknown error")
            );
        }
        bail!(
            "merge conflict in {} file(s): {}\nThe merge was aborted and {} is untouched. Resolve manually:\n  cd {} && git merge {}",
            files.len(),
            files.join(", "),
            s.base_branch,
            target.display(),
            s.branch
        );
    }
    if squash {
        let msg = format!(
            "{}\n\nSquashed from {} ({ahead} commit(s)) by gmux",
            s.name, s.branch
        );
        // `--squash` may produce an empty change set; commit only if staged.
        if !git::raw(&target, &["diff", "--cached", "--quiet"])?.ok() {
            git::out(&target, &["commit", "-m", &msg])?;
        }
    }
    hooks::fire(&cfg, "git-merge", &HookCtx::for_session(s));
    hooks::fire(&cfg, "session-merge", &HookCtx::for_session(s));
    env.store
        .append_history(s, if squash { "squashed" } else { "merged" })
        .ok();
    teardown(env, s)?;
    ui::ok(format!("merged {} into {}", s.branch, s.base_branch));
    Ok(())
}

/// Remove everything a session owns: worktree, branch, tmux window/pane,
/// state record. Callers have already decided the work is merged or
/// discarded, so removal is forced. tmux is closed last so that running
/// `gmux` from inside the window being closed finishes its bookkeeping first.
pub fn teardown(env: &Env, s: &Session) -> Result<()> {
    if s.worktree.is_dir() {
        if let Err(e) = git::worktree_remove(&s.repo_root, &s.worktree, true) {
            ui::warn(format!(
                "could not remove worktree {}: {e}",
                s.worktree.display()
            ));
        }
    }
    git::worktree_prune(&s.repo_root);
    if git::branch_exists(&s.repo_root, &s.branch) {
        // -D: `git branch -d` judges "merged" against the repo root's HEAD,
        // which need not be the base branch we merged into.
        if let Err(e) = git::delete_branch(&s.repo_root, &s.branch, true) {
            ui::warn(format!("could not delete branch {}: {e}", s.branch));
        }
    }
    env.store.remove(&s.id)?;
    close_tmux(env, s);
    Ok(())
}

fn close_tmux(env: &Env, s: &Session) {
    if s.pane_id.is_empty() || !env.tmux.pane_exists(&s.pane_id) {
        return;
    }
    let others = env
        .tmux
        .list_panes(Some(&s.window_id))
        .map(|p| p.len())
        .unwrap_or(1);
    let _ = if others > 1 {
        env.tmux.kill_pane(&s.pane_id)
    } else {
        env.tmux.kill_window(&s.window_id)
    };
}
