//! Session-level commands: list, status, attach, detach, kill, rename,
//! finish, send, log, and the internal `_exit` callback.

use crate::cli::FinishArgs;
use crate::hooks::{self, Context as HookCtx};
use crate::session::{self, Action, Env, FinishOpts, Outcome};
use crate::store::{Session, Status};
use crate::ui::{self, Cell, Color};
use crate::util::{install_interrupt_handler, INTERRUPTED};
use anyhow::{bail, Result};
use serde_json::json;
use std::sync::atomic::Ordering;
use std::time::Duration;

struct Row {
    s: Session,
    commits: usize,
    dirty: bool,
}

fn rows(env: &Env) -> Result<Vec<Row>> {
    session::refresh_liveness(env)?;
    Ok(env
        .store
        .sessions()?
        .into_iter()
        .map(|s| {
            let sum = session::summarize(&s);
            Row {
                s,
                commits: sum.commits,
                dirty: sum.dirty,
            }
        })
        .collect())
}

pub fn status_color(s: Status) -> Color {
    match s {
        Status::Running => Color::Green,
        Status::Done => Color::Blue,
        Status::Failed => Color::Red,
        Status::Lost => Color::Yellow,
        Status::Queued => Color::Dim,
    }
}

/// Program name of an agent command, without directories or arguments.
pub fn agent_label(agent: &str) -> String {
    agent
        .split_whitespace()
        .next()
        .and_then(|w| w.rsplit('/').next())
        .unwrap_or("")
        .to_string()
}

fn render_list(rows: &[Row], verbose: bool) -> String {
    if rows.is_empty() {
        return "  No sessions. Start one with: gmux <name> \"<prompt>\" -A <agent>\n".to_string();
    }
    let mut header = vec!["ID", "STATUS", "AGENT", "BRANCH", "AGE", "WORK"];
    if verbose {
        header.extend(["BASE", "WINDOW", "PROMPT"]);
    }
    let body: Vec<Vec<Cell>> = rows
        .iter()
        .map(|r| {
            let s = &r.s;
            let status = match (s.status, s.exit_code) {
                (Status::Failed, Some(c)) => match &s.reason {
                    Some(r) => format!("{r}({c})"),
                    None => format!("failed({c})"),
                },
                (Status::Running, _) if s.waiting => "waiting".to_string(),
                (st, _) => st.label().to_string(),
            };
            let work = match (r.commits, r.dirty) {
                (0, false) => "-".to_string(),
                (c, d) => format!(
                    "{c} commit{}{}",
                    if c == 1 { "" } else { "s" },
                    if d { " +dirty" } else { "" }
                ),
            };
            let mut cells = vec![
                Cell::plain(s.id.clone()),
                Cell::colored(
                    status,
                    if s.waiting && s.status == Status::Running {
                        Color::Yellow
                    } else {
                        status_color(s.status)
                    },
                ),
                Cell::plain(agent_label(&s.agent)),
                Cell::plain(s.branch.clone()),
                Cell::plain(ui::ago(s.created_at)),
                Cell::plain(work),
            ];
            if verbose {
                cells.push(Cell::plain(s.base_branch.clone()));
                cells.push(Cell::plain(format!("{}:{}", s.window_id, s.pane_id)));
                let p: String = s
                    .prompt
                    .chars()
                    .take(50)
                    .collect::<String>()
                    .replace('\n', " ");
                cells.push(Cell::plain(p));
            }
            cells
        })
        .collect();
    ui::table(&header, &body)
}

pub fn list(json: bool, verbose: bool, watch: bool) -> Result<()> {
    if watch {
        install_interrupt_handler();
    }
    let env = Env::load()?;
    loop {
        let rows = rows(&env)?;
        if json {
            let v: Vec<_> = rows
                .iter()
                .map(|r| {
                    let mut v = serde_json::to_value(&r.s).unwrap_or_default();
                    v["commits_ahead"] = json!(r.commits);
                    v["dirty"] = json!(r.dirty);
                    v
                })
                .collect();
            println!("{}", serde_json::to_string_pretty(&v)?);
        } else {
            if watch {
                print!("\x1b[2J\x1b[H");
            }
            print!("{}", render_list(&rows, verbose));
        }
        if !watch {
            return Ok(());
        }
        for _ in 0..20 {
            if INTERRUPTED.load(Ordering::SeqCst) {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

pub fn status(query: &str) -> Result<()> {
    let env = Env::load()?;
    session::refresh_liveness(&env)?;
    let s = env.store.resolve(query)?;
    let sum = session::summarize(&s);
    let kv = |k: &str, v: String| println!("  {:<10} {v}", ui::paint(Color::Dim, k));
    kv("id", s.id.clone());
    kv(
        "status",
        ui::paint(status_color(s.status), s.status.label()),
    );
    if let Some(c) = s.exit_code {
        kv("exit code", c.to_string());
    }
    if s.waiting && s.status == Status::Running {
        kv("waiting", "the agent looks like it needs you".into());
    }
    if let Some(r) = &s.reason {
        kv("stopped", r.clone());
    }
    if let Some(c) = s.cost_usd {
        kv("cost", format!("${c:.2}"));
    }
    if let Some(v) = s.verified {
        kv("verify", if v { "passed" } else { "FAILED" }.to_string());
    }
    kv("agent", s.agent.clone());
    kv(
        "branch",
        format!(
            "{} (from {} @ {})",
            s.branch,
            s.base_branch,
            &s.base_commit[..s.base_commit.len().min(10)]
        ),
    );
    kv(
        "worktree",
        s.worktree.display().to_string()
            + if sum.worktree_exists {
                ""
            } else {
                "  (missing)"
            },
    );
    kv(
        "tmux",
        format!("{} {} {}", s.tmux_session, s.window_id, s.pane_id),
    );
    kv(
        "work",
        format!(
            "{} commit(s){}",
            sum.commits,
            if sum.dirty {
                ", uncommitted changes"
            } else {
                ""
            }
        ),
    );
    kv("started", format!("{} ago", ui::ago(s.created_at)));
    if let Some(f) = s.finished_at {
        kv("finished", format!("{} ago", ui::ago(f)));
    }
    kv("prompt", s.prompt.lines().next().unwrap_or("").to_string());
    Ok(())
}

pub fn attach(query: &str, read_only: bool) -> Result<()> {
    let env = Env::load()?;
    session::refresh_liveness(&env)?;
    let s = env.store.resolve(query)?;
    if !env.tmux.window_exists(&s.window_id) {
        bail!(
            "{}: its tmux window no longer exists (try `gmux doctor`)",
            s.id
        );
    }
    env.tmux
        .attach(&s.tmux_session, Some(&s.window_id), read_only)
}

pub fn detach(query: Option<&str>, all: bool) -> Result<()> {
    let env = Env::load()?;
    let target = match query {
        Some(q) => Some(env.store.resolve(q)?.tmux_session),
        None if all => Some(env.cfg.tmux_session.clone()),
        None => None,
    };
    env.tmux.detach_client(target.as_deref())?;
    ui::ok("detached");
    Ok(())
}

pub fn kill(
    session: Option<String>,
    window: Option<String>,
    pane: Option<String>,
    yes: bool,
) -> Result<()> {
    let env = Env::load()?;
    match (session, window, pane) {
        (Some(q), None, None) => {
            let group = env.store.resolve_group(&q)?;
            let opts = FinishOpts {
                action: Action::Discard,
                force: true,
                yes,
                ..FinishOpts::default()
            };
            if group.len() > 1 {
                ui::tag("kill", format!("'{q}' matches {} sessions", group.len()));
            }
            let mut failed = 0;
            for s in &group {
                if let Err(e) = session::finish(&env, s, &opts) {
                    ui::error(format!("{e:#}"));
                    failed += 1;
                }
            }
            if failed > 0 {
                bail!("{failed} session(s) could not be removed");
            }
            Ok(())
        }
        (None, Some(w), None) => {
            env.tmux.kill_window(&w)?;
            hooks::fire(
                &env.cfg,
                "window-kill",
                &HookCtx {
                    window_id: w.clone(),
                    ..Default::default()
                },
            );
            ui::ok(format!("killed window {w}"));
            Ok(())
        }
        (None, None, Some(p)) => {
            env.tmux.kill_pane(&p)?;
            hooks::fire(
                &env.cfg,
                "pane-kill",
                &HookCtx {
                    pane_id: p.clone(),
                    ..Default::default()
                },
            );
            ui::ok(format!("killed pane {p}"));
            Ok(())
        }
        (None, None, None) => {
            bail!("say what to kill: gmux kill <session> | --window <@id> | --pane <%id>")
        }
        _ => bail!("give exactly one of <session>, --window, --pane"),
    }
}

pub fn rename(query: &str, new_name: &str) -> Result<()> {
    crate::util::validate_name(new_name)?;
    let env = Env::load()?;
    let s = env.store.resolve(query)?;
    env.store.update(&s.id, |r| r.name = new_name.to_string())?;
    if env.tmux.window_exists(&s.window_id) {
        let _ = env.tmux.rename_window(&s.window_id, new_name);
    }
    ui::ok(format!(
        "{} is now named '{new_name}' (id, branch and worktree are unchanged)",
        s.id
    ));
    Ok(())
}

pub fn finish(a: FinishArgs) -> Result<()> {
    let env = Env::load()?;
    session::refresh_liveness(&env)?;
    let targets: Vec<Session> = if a.all {
        env.store
            .sessions()?
            .into_iter()
            .filter(|s| s.status != Status::Running)
            .collect()
    } else {
        let mut v: Vec<Session> = Vec::new();
        for q in &a.sessions {
            for s in env.store.resolve_group(q)? {
                if !v.iter().any(|x| x.id == s.id) {
                    v.push(s);
                }
            }
        }
        v
    };
    if targets.is_empty() {
        ui::tag("finish", "no sessions to finish");
        return Ok(());
    }
    let action = if a.pr {
        Action::Pr
    } else if a.merge || (!a.paths.is_empty() && !a.squash) {
        Action::Merge
    } else if a.squash {
        Action::Squash
    } else if a.discard {
        Action::Discard
    } else if a.keep {
        Action::Keep
    } else {
        Action::Ask
    };
    let opts = FinishOpts {
        action,
        force: a.force,
        yes: a.yes,
        commit: !a.no_commit,
        verify: !a.no_verify,
        rebase: a.rebase,
        paths: a.paths.clone(),
        draft: a.draft,
        no_hooks: a.no_hooks,
        allow_secrets: a.allow_secrets,
        no_ff: a.no_ff,
        message: a.message.clone(),
    };
    let mut failed = 0;
    let mut merged = 0;
    for s in &targets {
        match session::finish(&env, s, &opts) {
            Ok(Outcome::Merged) => merged += 1,
            Ok(_) => {}
            Err(e) => {
                ui::error(format!("{e:#}"));
                failed += 1;
            }
        }
    }
    if targets.len() > 1 {
        ui::tag(
            "summary",
            format!("{merged} merged, {failed} failed, {} total", targets.len()),
        );
    }
    if failed > 0 {
        bail!("{failed} session(s) could not be finished; they were left in place");
    }
    Ok(())
}

pub fn send(query: &str, text: &str, enter: bool) -> Result<()> {
    let env = Env::load()?;
    let s = env.store.resolve(query)?;
    if !env.tmux.pane_exists(&s.pane_id) {
        bail!("{}: its tmux pane no longer exists", s.id);
    }
    env.tmux.send_text(&s.pane_id, text, enter)?;
    ui::ok(format!("sent to {}", s.id));
    Ok(())
}

/// Remove terminal escape sequences so saved logs are readable.
pub fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\x1b' => match chars.peek() {
                Some('[') => {
                    chars.next();
                    for n in chars.by_ref() {
                        if ('@'..='~').contains(&n) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    while let Some(n) = chars.next() {
                        if n == '\x07' || (n == '\x1b' && chars.peek() == Some(&'\\')) {
                            if n == '\x1b' {
                                chars.next();
                            }
                            break;
                        }
                    }
                }
                Some(_) => {
                    chars.next();
                }
                None => {}
            },
            '\r' => {}
            c if c.is_control() && c != '\n' && c != '\t' => {}
            c => out.push(c),
        }
    }
    out
}

pub fn log(query: &str, follow: bool, lines: u32) -> Result<()> {
    let env = Env::load()?;
    let s = env.store.resolve(query)?;
    if follow {
        install_interrupt_handler();
    }
    let mut last = String::new();
    loop {
        if env.tmux.pane_exists(&s.pane_id) {
            let text = env.tmux.capture_pane(&s.pane_id, lines)?;
            if text != last {
                if follow {
                    print!("\x1b[2J\x1b[H");
                }
                print!("{}", text.trim_end());
                println!();
                last = text;
            }
        } else {
            let path = env.store.log_dir().join(format!("{}.log", s.id));
            match std::fs::read_to_string(&path) {
                Ok(raw) => {
                    let clean = strip_ansi(&raw);
                    let all: Vec<&str> = clean.lines().collect();
                    let start = all.len().saturating_sub(lines as usize);
                    println!("{}", all[start..].join("\n"));
                }
                Err(_) => bail!("{}: the pane is gone and no log was recorded", s.id),
            }
            return Ok(());
        }
        if !follow {
            return Ok(());
        }
        for _ in 0..10 {
            if INTERRUPTED.load(Ordering::SeqCst) {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

/// `gmux verify <session>` — run the configured verify commands now.
/// With `fix > 0`, failures are handed to the agent and retried.
pub fn verify(query: &str, fix: u32) -> Result<()> {
    if fix > 0 {
        install_interrupt_handler();
    }
    let env = Env::load()?;
    let s = env.store.resolve(query)?;
    let cfg = env.cfg_for(&s);
    if cfg.verify.is_empty() {
        bail!("no \"verify\" commands are configured (add them to .gmux/config.json)");
    }
    let mut attempt = 0;
    loop {
        let out = crate::verify::run(&cfg, &s)?;
        env.store.update(&s.id, |r| r.verified = Some(out.ok))?;
        if out.ok {
            ui::ok(format!("{} passed verification", s.id));
            return Ok(());
        }
        let cmd = out.failed_cmd.clone().unwrap_or_default();
        if attempt >= fix || INTERRUPTED.load(Ordering::SeqCst) {
            println!("{}", out.output);
            bail!("{}: verification failed at `{cmd}`", s.id);
        }
        attempt += 1;
        ui::tag(
            "fix",
            format!(
                "{}: attempt {attempt}/{fix} — asking the agent to fix `{cmd}`",
                s.id
            ),
        );
        let prompt = format!(
            "The verification command `{cmd}` failed. Its output:\n\n{}\n\nFix the problem so it passes. Do not edit the verification command itself.",
            out.output
        );
        session::refresh_liveness(&env)?;
        let cur = env.store.get(&s.id)?.unwrap_or_else(|| s.clone());
        ask_session(&env, &cur, &prompt, Duration::from_secs(300))?;
        if !session::wait_for(&env, std::slice::from_ref(&s.id))? {
            bail!("interrupted while waiting for the agent");
        }
    }
}

/// Send `text` to the agent once it has gone quiet; resume it if it exited.
pub fn ask_session(env: &Env, s: &Session, text: &str, limit: Duration) -> Result<()> {
    if s.status != Status::Running || !env.tmux.pane_exists(&s.pane_id) {
        session::resume(env, s, Some(text), None)?;
        return Ok(());
    }
    let start = std::time::Instant::now();
    let mut last = String::new();
    let mut stable = 0;
    loop {
        if INTERRUPTED.load(Ordering::SeqCst) {
            bail!("interrupted");
        }
        let cur = env.store.get(&s.id)?.unwrap_or_else(|| s.clone());
        if cur.status != Status::Running {
            session::resume(env, &cur, Some(text), None)?;
            return Ok(());
        }
        let cap = env.tmux.capture_pane(&s.pane_id, 50).unwrap_or_default();
        if cap == last {
            stable += 1;
        } else {
            stable = 0;
            last = cap;
        }
        if stable >= 3 || cur.waiting {
            env.tmux.send_text(&s.pane_id, text, true)?;
            ui::ok(format!("sent to {}", s.id));
            return Ok(());
        }
        if start.elapsed() > limit {
            bail!(
                "{}: the agent never went idle; use `gmux send` to interrupt it",
                s.id
            );
        }
        std::thread::sleep(Duration::from_secs(1));
    }
}

pub fn ask(query: &str, text: &str, wait: &str) -> Result<()> {
    install_interrupt_handler();
    let env = Env::load()?;
    session::refresh_liveness(&env)?;
    let s = env.store.resolve(query)?;
    let limit = Duration::from_secs(crate::util::parse_duration(wait)?);
    ask_session(&env, &s, text, limit)
}

pub fn resume(query: &str, prompt: Option<&str>, agent: Option<&str>) -> Result<()> {
    let env = Env::load()?;
    session::refresh_liveness(&env)?;
    let s = env.store.resolve(query)?;
    session::resume(&env, &s, prompt, agent)?;
    Ok(())
}

/// `gmux _supervise <id>` — detached watcher for one session.
pub fn supervise(id: &str) -> Result<()> {
    let env = Env::load()?;
    crate::supervise::run_supervisor(&env, id)
}

/// `gmux watch` — supervise every running session in the foreground.
pub fn watch(once: bool) -> Result<()> {
    install_interrupt_handler();
    let env = Env::load()?;
    crate::supervise::watch(&env, once)
}

/// `gmux _exit <id> <code>` — invoked by the agent wrapper.
pub fn record_exit(id: &str, code: i32) -> Result<()> {
    let env = Env::load()?;
    session::record_exit(&env, id, code)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agent_labels() {
        assert_eq!(agent_label("/opt/bin/claude --flag x"), "claude");
        assert_eq!(agent_label("aider --message {prompt}"), "aider");
        assert_eq!(agent_label(""), "");
    }

    #[test]
    fn ansi_stripped() {
        assert_eq!(strip_ansi("\x1b[31mred\x1b[0m plain"), "red plain");
        assert_eq!(strip_ansi("a\x1b]0;title\x07b"), "ab");
        assert_eq!(strip_ansi("line1\r\nline2\x08"), "line1\nline2");
        assert_eq!(strip_ansi("ünï ✓"), "ünï ✓");
    }
}
