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
use crate::sandbox;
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
    /// Agents to run; with several, instances cycle through them (a "race").
    pub agents: Vec<String>,
    pub count: usize,
    pub panes: bool,
    pub base: Option<String>,
    pub no_provision: bool,
    /// Seconds before the agent is stopped (overrides config).
    pub timeout: Option<u64>,
    /// USD budget before the agent is stopped (overrides config).
    pub max_cost: Option<f64>,
    /// Session ids that must finish first; this session starts queued.
    pub needs: Vec<String>,
    /// Follow-up pipeline stages: `agent` or `agent::prompt`.
    pub then: Vec<String>,
    /// Start queued when more than this many agents already run.
    pub max_parallel: Option<usize>,
    /// Sparse-checkout these directories in the new worktrees.
    pub sparse: Vec<String>,
    /// Force the sandbox on or off (default: the `sandbox.enabled` config).
    pub sandbox: Option<bool>,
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

    let requested: Vec<Option<&str>> = if opts.agents.is_empty() {
        vec![None]
    } else {
        opts.agents.iter().map(|a| Some(a.as_str())).collect()
    };
    let mut agent_cmds: Vec<String> = Vec::new();
    for r in &requested {
        let a = env.cfg.resolve_agent(*r)?;
        warn_if_agent_missing(&a);
        agent_cmds.push(a);
    }
    for spec in &opts.then {
        let (a, _) = split_stage(spec);
        env.cfg.resolve_agent(Some(a))?;
    }
    let sandboxed = opts.sandbox.unwrap_or(env.cfg.sandbox.enabled);
    if sandboxed {
        sandbox::detect(&env.cfg.sandbox)?;
    }
    let limit = opts.max_parallel.or(env.cfg.max_parallel);
    let mut slots = match limit {
        Some(l) => l.saturating_sub(
            env.store
                .sessions()?
                .iter()
                .filter(|s| s.status == Status::Running)
                .count(),
        ),
        None => usize::MAX,
    };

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
        for idx in 0..opts.count {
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
            let sparse: &[String] = if opts.sparse.is_empty() {
                &env.cfg.sparse
            } else {
                &opts.sparse
            };
            if let Err(e) = git::sparse_checkout(&worktree, sparse) {
                let _ = git::worktree_remove(&repo_root, &worktree, true);
                let _ = git::delete_branch(&repo_root, &branch, true);
                return Err(e);
            }
            if env.cfg.submodules {
                match git::init_submodules(&worktree) {
                    Ok(true) => ui::tag("submod", "initialised submodules"),
                    Ok(false) => {}
                    Err(e) => ui::warn(format!("submodules not initialised: {e:#}")),
                }
            }
            let rec = Session {
                id: id.clone(),
                name: opts.name.clone(),
                branch,
                base_branch: base_branch.clone(),
                base_commit: base_commit.clone(),
                repo_root: repo_root.clone(),
                worktree: worktree.clone(),
                tmux_session: tmux_session.clone(),
                agent: agent_cmds[idx % agent_cmds.len()].clone(),
                prompt: opts.prompt.clone(),
                status: if opts.needs.is_empty() && slots > 0 {
                    slots = slots.saturating_sub(1);
                    Status::Running
                } else {
                    Status::Queued
                },
                needs: opts.needs.clone(),
                sandbox: sandboxed,
                port: env.cfg.port_base.and_then(|b| allocate_port(env, b)),
                max_parallel: limit,
                then: opts.then.clone(),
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
    // A dependency may have finished while this launch was still setting up.
    dispatch_queue(env)?;
    let ids: Vec<String> = sessions.iter().map(|s| s.id.clone()).collect();
    let sessions = env
        .store
        .sessions()?
        .into_iter()
        .filter(|s| ids.contains(&s.id))
        .collect();
    Ok(sessions)
}

/// Lowest free port at or above `base` that no session holds and nothing listens on.
pub fn allocate_port(env: &Env, base: u16) -> Option<u16> {
    let used: Vec<u16> = env
        .store
        .sessions()
        .unwrap_or_default()
        .iter()
        .filter_map(|s| s.port)
        .collect();
    (base..base.saturating_add(2000))
        .find(|p| !used.contains(p) && std::net::TcpListener::bind(("127.0.0.1", *p)).is_ok())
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
    if let Some(port) = s.port {
        v.push(("GMUX_PORT".to_string(), port.to_string()));
        v.push(("PORT".to_string(), port.to_string()));
    }
    if let Some(h) = std::env::var_os("GMUX_HOME").filter(|h| !h.is_empty()) {
        v.push((
            "GMUX_HOME".to_string(),
            PathBuf::from(h).display().to_string(),
        ));
    }
    v.extend(env.tmux.child_env());
    Ok(v)
}

type PaneSpec = (Vec<(String, String)>, Vec<String>);

/// Environment and argv for a pane running `agent_cmd` for session `s`:
/// directly, or through the sandbox launcher.
fn launch_spec(env: &Env, s: &Session, agent_cmd: &str, prompt: &str) -> Result<PaneSpec> {
    let cfg = env.cfg_for(s);
    let mut penv = pane_env(env, s, &cfg.with_context(&s.repo_root, prompt))?;
    let script = if s.sandbox {
        let launcher = sandbox::write_launcher(&env.store.dir().join("sandbox"), s, &cfg.sandbox)?;
        penv.push(("GMUX_AGENT".into(), agent_script(agent_cmd)));
        penv.push(("GMUX_SANDBOX".into(), launcher.display().to_string()));
        "sh \"$GMUX_SANDBOX\"".to_string()
    } else {
        agent_script(agent_cmd)
    };
    Ok((penv, wrap_script(&script)))
}

fn wrap_script(agent_script: &str) -> Vec<String> {
    let script = format!(
        "trap : INT; {agent_script}; code=$?; \"$GMUX_BIN\" _exit \"$GMUX_SESSION_ID\" \"$code\" >/dev/null 2>&1; exec \"${{SHELL:-sh}}\""
    );
    vec!["sh".into(), "-c".into(), script, "gmux-agent".into()]
}

fn start_agents(env: &Env, sessions: &mut [Session], opts: &LaunchOpts) -> Result<()> {
    let total = sessions.len();
    let mut first_pane: Option<(String, String)> = None; // (window_id, pane_id) of the shared window
    let mut started = 0;
    for (i, slot) in sessions.iter_mut().enumerate() {
        if slot.status == Status::Queued {
            ui::tag(
                "queue",
                format!("{} waits for a free slot or its needs", slot.id),
            );
            continue;
        }
        let (window_id, pane_id) = {
            let s = &*slot;
            let (penv, argv) = launch_spec(env, s, &s.agent, &s.prompt)?;
            if opts.panes && started > 0 {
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
        started += 1;
    }
    if opts.panes && started > 1 {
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
    let updated = open_agent_window(env, &s, &agent_cmd, prompt)?;
    ui::tag("resume", format!("{} → {}", updated.id, updated.window_id));
    Ok(updated)
}

/// Start `agent_cmd` in a fresh tmux window in the session's worktree and
/// record the session as running again.
fn open_agent_window(env: &Env, s: &Session, agent_cmd: &str, prompt: &str) -> Result<Session> {
    let cfg = env.cfg_for(s);
    if !env.tmux.has_session(&s.tmux_session) {
        env.tmux.ensure_session(&s.tmux_session, &s.repo_root)?;
    }
    let (penv, argv) = launch_spec(env, s, agent_cmd, prompt)?;
    let (w, p) = env
        .tmux
        .new_window(&s.tmux_session, &s.worktree, &s.name, &penv, &argv)?;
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
        r.agent = agent_cmd.to_string();
    })?;
    supervise::spawn(env, &updated.id);
    Ok(updated)
}

/// Split a pipeline stage spec: `agent` or `agent::prompt`.
pub fn split_stage(spec: &str) -> (&str, Option<&str>) {
    match spec.split_once("::") {
        Some((a, p)) => (a.trim(), Some(p.trim())),
        None => (spec.trim(), None),
    }
}

fn stage_prompt(s: &Session, custom: Option<&str>) -> String {
    match custom {
        Some(p) if !p.is_empty() => format!("{p}\n\nOriginal task:\n{}", s.prompt),
        _ => format!(
            "Review and finish the work done so far for this task:\n\n{}\n\n\
             Run `git diff {}` to see what changed. Fix problems and gaps; keep changes focused.",
            s.prompt, s.base_commit
        ),
    }
}

/// Move a pipeline session on to its next stage by respawning its pane with
/// the next agent. Must be the last thing a caller inside that pane does: the
/// respawn replaces the process that is running us.
fn advance_stage(env: &Env, s: &Session) -> Result<()> {
    let cfg = env.cfg_for(s);
    let (agent_spec, custom) = split_stage(&s.then[s.stage - 1]);
    let agent_cmd = cfg.resolve_agent(Some(agent_spec))?;
    let prompt = stage_prompt(s, custom);
    let (penv, argv) = launch_spec(env, s, &agent_cmd, &prompt)?;
    env.store.update(&s.id, |r| {
        r.agent = agent_cmd.clone();
        r.waiting = false;
        r.last_hash = 0;
    })?;
    ui::tag(
        "stage",
        format!("{}: stage {} → {agent_cmd}", s.id, s.stage),
    );
    env.tmux
        .respawn_pane(&s.pane_id, &s.worktree, &penv, &argv)?;
    if cfg.log_output {
        let log = env.store.log_dir().join(format!("{}.log", s.id));
        let _ = env.tmux.pipe_pane(
            &s.pane_id,
            &format!("cat >> {}", util::sh_quote(&log.display().to_string())),
        );
    }
    Ok(())
}

/// Start queued sessions whose dependencies are satisfied while slots are free.
/// A session whose dependency failed is marked failed instead.
pub fn dispatch_queue(env: &Env) -> Result<()> {
    let merged: Vec<String> = env
        .store
        .history()?
        .iter()
        .filter(|h| matches!(h["outcome"].as_str(), Some("merged" | "squashed" | "empty")))
        .filter_map(|h| h["id"].as_str().map(str::to_string))
        .collect();
    let global = env.cfg.max_parallel.unwrap_or(usize::MAX);
    loop {
        let (start, dep_failed) = env.store.modify(|st| {
            let snapshot = st.sessions.clone();
            let mut running = snapshot
                .iter()
                .filter(|s| s.status == Status::Running)
                .count();
            let mut start: Option<Session> = None;
            let mut failed: Vec<Session> = Vec::new();
            for s in st
                .sessions
                .iter_mut()
                .filter(|s| s.status == Status::Queued)
            {
                let mut waiting = false;
                let mut broken = false;
                for n in &s.needs {
                    match snapshot.iter().find(|x| &x.id == n) {
                        Some(d) if d.status == Status::Done => {}
                        Some(d) if matches!(d.status, Status::Failed | Status::Lost) => {
                            broken = true
                        }
                        Some(_) => waiting = true,
                        None if merged.contains(n) => {}
                        None => broken = true,
                    }
                }
                if broken {
                    s.status = Status::Failed;
                    s.reason = Some("dependency-failed".into());
                    s.finished_at = Some(Utc::now());
                    s.updated_at = Utc::now();
                    failed.push(s.clone());
                } else if !waiting && start.is_none() && running < s.max_parallel.unwrap_or(global)
                {
                    s.status = Status::Running;
                    s.started_at = Some(Utc::now());
                    s.updated_at = Utc::now();
                    running += 1;
                    start = Some(s.clone());
                }
            }
            Ok((start, failed))
        })?;
        for s in &dep_failed {
            ui::warn(format!(
                "{}: a session it needs did not finish; not starting",
                s.id
            ));
            notify::notify(&env.cfg_for(s), "failed", s);
        }
        let Some(s) = start else {
            if dep_failed.is_empty() {
                return Ok(());
            }
            continue;
        };
        if let Err(e) = start_queued(env, &s) {
            let _ = env.store.update(&s.id, |r| {
                r.status = Status::Failed;
                r.reason = Some("start-failed".into());
                r.finished_at = Some(Utc::now());
            });
            ui::warn(format!("{}: could not start: {e:#}", s.id));
        }
    }
}

/// Bring a queued session's dependencies into its worktree, then start it.
fn start_queued(env: &Env, s: &Session) -> Result<()> {
    for n in &s.needs {
        let Some(dep) = env.store.get(n)? else {
            continue; // merged elsewhere; its work is already in the base branch
        };
        if !git::branch_exists(&s.repo_root, &dep.branch) {
            continue;
        }
        if dep.worktree.is_dir() && git::is_dirty(&dep.worktree).unwrap_or(false) {
            let _ = git::out(&dep.worktree, &["add", "-A"]);
            let _ = git::out(
                &dep.worktree,
                &["commit", "-m", "gmux: checkpoint before dependent starts"],
            );
        }
        let r = git::raw(&s.worktree, &["merge", "--no-edit", &dep.branch])?;
        if !r.ok() {
            let _ = git::raw(&s.worktree, &["merge", "--abort"]);
            bail!("could not merge {} into {} (conflict)", dep.id, s.id);
        }
        ui::tag("needs", format!("{} ← {}", s.id, dep.id));
    }
    let cfg = env.cfg_for(s);
    let sess = open_agent_window(env, s, &s.agent, &s.prompt)?;
    let _ = cfg;
    ui::tag(
        "start",
        format!("{} (was queued) → {}", sess.id, sess.window_id),
    );
    Ok(())
}

/// Undo a partial launch: windows, worktrees, branches, records.
pub fn rollback(env: &Env, sessions: &[Session]) {
    for s in sessions {
        let _ = teardown(env, s);
    }
}

/// Called by the pane wrapper (`gmux _exit`) when an agent exits.
pub fn record_exit(env: &Env, id: &str, code: i32) -> Result<()> {
    // Snapshot first, so anyone who sees the new status can rely on it.
    if let Some(s) = env.store.get(id)? {
        if env.cfg_for(&s).checkpoint_secs().is_some() && s.worktree.is_dir() {
            let _ = git::checkpoint(&s.worktree, &s.id, "gmux: agent exited");
        }
    }
    let (updated, advance) = env.store.modify(|st| {
        Ok(match st.sessions.iter_mut().find(|s| s.id == id) {
            None => (None, false),
            Some(s) => {
                let mut advance = false;
                // A session already marked finished/lost keeps its first outcome.
                if s.status == Status::Running || s.status == Status::Lost {
                    if code == 0 && s.status == Status::Running && s.stage < s.then.len() {
                        s.stage += 1;
                        advance = true;
                    } else {
                        s.status = if code == 0 {
                            Status::Done
                        } else {
                            Status::Failed
                        };
                        s.exit_code = Some(code);
                        s.finished_at = Some(Utc::now());
                    }
                    s.updated_at = Utc::now();
                }
                (Some(s.clone()), advance)
            }
        })
    })?;
    let Some(s) = updated else {
        return Ok(());
    };
    if advance {
        // Last action: the respawn replaces the process running this code.
        return advance_stage(env, &s);
    }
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
    dispatch_queue(env)
}

/// Mark running sessions whose tmux pane no longer exists as `Lost`.
/// Returns the ids that changed.
pub fn refresh_liveness(env: &Env) -> Result<Vec<String>> {
    let live = env.tmux.all_pane_ids().unwrap_or_default();
    let lost = env.store.modify(|st| {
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
    })?;
    if !lost.is_empty() {
        dispatch_queue(env)?;
    }
    Ok(lost)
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
        dispatch_queue(env)?;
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
    /// Push the branch and open a pull request with `gh`; the session stays.
    Pr,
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
    /// Rebase onto the current base branch before merging (merge-queue style).
    pub rebase: bool,
    /// Take only these paths from the session (the session is kept).
    pub paths: Vec<String>,
    /// Open pull requests as drafts.
    pub draft: bool,
    /// Skip git hooks for the auto-commit.
    pub no_hooks: bool,
    /// Merge even if the secret scan finds something.
    pub allow_secrets: bool,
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
            rebase: false,
            paths: Vec::new(),
            draft: false,
            no_hooks: false,
            allow_secrets: false,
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
            dispatch_queue(env)?;
            Ok(Outcome::Discarded)
        }
        Action::Pr => {
            open_pr(env, &s, opts)?;
            Ok(Outcome::Kept)
        }
        Action::Merge | Action::Squash if !opts.paths.is_empty() => {
            take_paths(env, &s, opts)?;
            Ok(Outcome::Kept)
        }
        Action::Merge | Action::Squash => {
            merge_session(env, &s, action == Action::Squash, opts)?;
            dispatch_queue(env)?;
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

fn commit_stray_work(env: &Env, s: &Session, cfg: &Config, opts: &FinishOpts) -> Result<()> {
    let _ = env;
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
        let trailer = provenance_text(s, "Gmux-");
        let mut args = vec!["commit"];
        if opts.no_hooks {
            args.push("--no-verify");
        }
        args.extend(["-m", &msg]);
        if cfg.provenance {
            args.extend(["-m", &trailer]);
        }
        git::out(&s.worktree, &args)
            .context("auto-commit failed (is user.name/user.email configured, or did a pre-commit hook fail?)")?;
        ui::tag("commit", format!("{} — {msg}", s.id));
        hooks::fire(cfg, "git-commit", &HookCtx::for_session(s));
    }
    Ok(())
}

/// `Gmux-Session: ...` style lines (trailers) or `gmux-session: ...` (notes).
pub fn provenance_text(s: &Session, prefix: &str) -> String {
    let first: String = s
        .prompt
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
        .chars()
        .take(200)
        .collect();
    let key = |k: &str| {
        if prefix.chars().next().is_some_and(char::is_uppercase) {
            format!("{prefix}{k}")
        } else {
            format!("{prefix}{}", k.to_lowercase())
        }
    };
    format!(
        "{}: {}\n{}: {}\n{}: {first}",
        key("Session"),
        s.id,
        key("Agent"),
        crate::commands::sessions::agent_label(&s.agent),
        key("Prompt")
    )
}

fn rebase_onto_base(s: &Session) -> Result<()> {
    ui::tag("rebase", format!("{} onto {}", s.id, s.base_branch));
    let r = git::raw(&s.worktree, &["rebase", &s.base_branch])?;
    if !r.ok() {
        let files = git::conflicted_files(&s.worktree);
        let _ = git::raw(&s.worktree, &["rebase", "--abort"]);
        bail!(
            "{}: cannot rebase onto {} ({} conflicting file(s): {}); the rebase was aborted",
            s.id,
            s.base_branch,
            files.len(),
            files.join(", ")
        );
    }
    Ok(())
}

fn verify_gate(env: &Env, s: &Session, cfg: &Config, opts: &FinishOpts) -> Result<()> {
    if opts.verify && !cfg.verify.is_empty() {
        let out = verify::run(cfg, s)?;
        env.store.update(&s.id, |r| r.verified = Some(out.ok)).ok();
        if !out.ok {
            bail!(
                "{}: verification failed ({}); not continuing. Output:\n{}\n(fix it, or skip with --no-verify)",
                s.id,
                out.failed_cmd.unwrap_or_default(),
                out.output
            );
        }
        ui::tag("verify", format!("{} passed", s.id));
    }
    Ok(())
}

fn secret_gate(s: &Session, cfg: &Config, opts: &FinishOpts) -> Result<()> {
    if !cfg.secret_scan || opts.allow_secrets {
        return Ok(());
    }
    let found =
        crate::secrets::scan_range(&s.repo_root, &s.base_commit, &s.branch, &cfg.secret_allow)?;
    if found.is_empty() {
        return Ok(());
    }
    let list: Vec<String> = found
        .iter()
        .take(10)
        .map(|f| {
            if f.line > 0 {
                format!("  {}:{}  {} ({})", f.file, f.line, f.kind, f.excerpt)
            } else {
                format!("  {}  {}", f.file, f.kind)
            }
        })
        .collect();
    bail!(
        "{}: the changes look like they contain secrets ({} finding(s)):\n{}\nRemove them, or merge anyway with --allow-secrets (or set secret_allow in the config).",
        s.id,
        found.len(),
        list.join("\n")
    )
}

/// Locate the checkout of the base branch and make sure merging there is safe.
fn merge_target(s: &Session) -> Result<PathBuf> {
    let target = git::worktree_for_branch(&s.repo_root, &s.base_branch)?.ok_or_else(|| {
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
    Ok(target)
}

/// Take only `opts.paths` from the session's branch into the base checkout.
fn take_paths(env: &Env, s: &Session, opts: &FinishOpts) -> Result<()> {
    let cfg = env.cfg_for(s);
    commit_stray_work(env, s, &cfg, opts)?;
    verify_gate(env, s, &cfg, opts)?;
    secret_gate(s, &cfg, opts)?;
    let target = merge_target(s)?;
    let mut args: Vec<&str> = vec!["checkout", &s.branch, "--"];
    args.extend(opts.paths.iter().map(String::as_str));
    let r = git::raw(&target, &args)?;
    if !r.ok() {
        bail!(
            "{}: cannot take those paths: {}",
            s.id,
            r.stderr.trim().lines().last().unwrap_or("unknown error")
        );
    }
    let msg = opts
        .message
        .clone()
        .unwrap_or_else(|| format!("gmux: take {} from {}", opts.paths.join(", "), s.id));
    if git::raw(&target, &["diff", "--cached", "--quiet"])?.ok() {
        ui::tag(
            "take",
            format!("{}: those paths already match {}", s.id, s.base_branch),
        );
    } else {
        git::out(&target, &["commit", "-m", &msg])?;
        hooks::fire(&cfg, "git-merge", &HookCtx::for_session(s));
        ui::ok(format!(
            "took {} from {} into {}; the session was kept",
            opts.paths.join(", "),
            s.id,
            s.base_branch
        ));
    }
    Ok(())
}

/// Push the branch and open a pull request. The session stays in place.
fn open_pr(env: &Env, s: &Session, opts: &FinishOpts) -> Result<()> {
    let cfg = env.cfg_for(s);
    if util::which("gh").is_none() {
        bail!("the GitHub CLI (`gh`) is required for --pr: https://cli.github.com");
    }
    commit_stray_work(env, s, &cfg, opts)?;
    verify_gate(env, s, &cfg, opts)?;
    secret_gate(s, &cfg, opts)?;
    if git::commits_between(&s.repo_root, &s.base_commit, &s.branch)? == 0 {
        bail!(
            "{}: nothing to propose, the branch has no new commits",
            s.id
        );
    }
    ui::tag("push", format!("{} → origin", s.branch));
    let code = git::pass(&s.worktree, &["push", "-u", "origin", &s.branch])?;
    if code != 0 {
        bail!("git push failed (exit {code})");
    }
    let title = pr_title(&s.prompt, &s.name);
    let body = pr_body(s);
    let mut c = std::process::Command::new("gh");
    c.current_dir(&s.worktree).args([
        "pr", "create", "--head", &s.branch, "--title", &title, "--body", &body,
    ]);
    if !s.base_branch.starts_with("refs/") {
        c.args(["--base", &s.base_branch]);
    }
    if opts.draft {
        c.arg("--draft");
    }
    let code = util::passthrough(&mut c)?;
    if code != 0 {
        bail!("gh pr create failed (exit {code})");
    }
    env.store.append_history(s, "pr").ok();
    ui::ok(format!("pull request opened for {}", s.id));
    Ok(())
}

pub fn pr_title(prompt: &str, name: &str) -> String {
    let first = prompt
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or(name);
    let t: String = first.trim().chars().take(72).collect();
    if t.is_empty() {
        name.to_string()
    } else {
        t
    }
}

fn pr_body(s: &Session) -> String {
    let commits = git::try_out(
        &s.repo_root,
        &[
            "log",
            "--format=- %s",
            &format!("{}..{}", s.base_commit, s.branch),
        ],
    )
    .unwrap_or_default();
    let stat = git::try_out(
        &s.repo_root,
        &[
            "diff",
            "--shortstat",
            &format!("{}..{}", s.base_commit, s.branch),
        ],
    )
    .unwrap_or_default();
    format!(
        "{}\n\n---\n**Commits**\n{commits}\n\n{stat}\n\nAgent: `{}` · session `{}`",
        s.prompt.trim(),
        crate::commands::sessions::agent_label(&s.agent),
        s.id
    )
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
    commit_stray_work(env, s, &cfg, opts)?;

    // 1a. Merge-queue style: land on top of whatever the base branch is now.
    if opts.rebase {
        rebase_onto_base(s)?;
    }

    // 1b. The verify gate: nothing merges unless the checks pass.
    verify_gate(env, s, &cfg, opts)?;
    secret_gate(s, &cfg, opts)?;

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

    if cfg.provenance {
        let note = provenance_text(s, "gmux-");
        let _ = git::annotate_range(repo, &s.base_commit, &s.branch, &note);
    }

    // 2. Find where the base branch is checked out; refuse to guess.
    let target = merge_target(s)?;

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
    git::delete_checkpoints(&s.repo_root, &s.id);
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
