//! Day-to-day workflow helpers: mission-control tile, jump picker, restore
//! after a reboot, shell integration, editor, and remote machines.

use crate::session::{self, Env};
use crate::store::{Session, Status};
use crate::ui;
use crate::util::{passthrough, sh_quote, which};
use anyhow::{anyhow, bail, Context, Result};
use std::io::Write;
use std::process::{Command, Stdio};

pub const TILE_WINDOW: &str = "gmux-tile";

// ---------------------------------------------------------------------------
// tile
// ---------------------------------------------------------------------------

/// One window with a live read-only view of every (running) session.
pub fn tile(all: bool, attach: bool) -> Result<()> {
    let env = Env::load()?;
    session::check_tmux()?;
    session::refresh_liveness(&env)?;
    let sessions: Vec<Session> = env
        .store
        .sessions()?
        .into_iter()
        .filter(|s| all || s.status == Status::Running)
        .collect();
    if sessions.is_empty() {
        bail!("no running sessions to tile (use --all to include finished ones)");
    }
    let session_name = match env.tmux.current_session() {
        Some(s) => s,
        None => {
            env.tmux
                .ensure_session(&env.cfg.tmux_session, &std::env::current_dir()?)?;
            env.cfg.tmux_session.clone()
        }
    };
    // Replace an earlier tile window instead of stacking them up.
    for w in env.tmux.list_windows(Some(&session_name))? {
        if w.name == TILE_WINDOW {
            let _ = env.tmux.kill_window(&w.id);
        }
    }
    let exe = std::env::current_exe().context("cannot locate the gmux executable")?;
    let cwd = std::env::current_dir()?;
    let argv_for = |s: &Session| -> Vec<String> {
        vec![
            exe.display().to_string(),
            "log".into(),
            s.id.clone(),
            "--follow".into(),
            "-n".into(),
            "40".into(),
        ]
    };
    let (window, first_pane) = env.tmux.new_window(
        &session_name,
        &cwd,
        TILE_WINDOW,
        &[],
        &argv_for(&sessions[0]),
    )?;
    for (i, s) in sessions.iter().enumerate().skip(1) {
        env.tmux
            .split_window(&first_pane, &cwd, i % 2 == 1, None, &[], &argv_for(s))?;
        let _ = env.tmux.select_layout(&window, "tiled");
    }
    let _ = env.tmux.select_layout(&window, "tiled");
    ui::ok(format!(
        "tiled {} session(s) in window {window}",
        sessions.len()
    ));
    if attach {
        env.tmux.attach(&session_name, Some(&window), false)?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// jump
// ---------------------------------------------------------------------------

/// One line per session for pickers: `id<TAB>status<TAB>agent<TAB>prompt`.
pub fn choice_lines(sessions: &[Session]) -> Vec<String> {
    sessions
        .iter()
        .map(|s| {
            let status = if s.waiting && s.status == Status::Running {
                "waiting"
            } else {
                s.status.label()
            };
            format!(
                "{}\t{}\t{}\t{}",
                s.id,
                status,
                crate::commands::sessions::agent_label(&s.agent),
                s.prompt
                    .lines()
                    .next()
                    .unwrap_or("")
                    .chars()
                    .take(60)
                    .collect::<String>()
            )
        })
        .collect()
}

pub fn choice_id(line: &str) -> Option<&str> {
    line.split('\t').next().filter(|s| !s.is_empty())
}

fn pick_interactively(lines: &[String]) -> Result<String> {
    if which("fzf").is_some() {
        let mut child = Command::new("fzf")
            .args([
                "--delimiter",
                "\t",
                "--with-nth",
                "1..",
                "--prompt",
                "gmux> ",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .context("cannot start fzf")?;
        child
            .stdin
            .take()
            .ok_or_else(|| anyhow!("no fzf stdin"))?
            .write_all(lines.join("\n").as_bytes())?;
        let o = child.wait_with_output()?;
        let picked = String::from_utf8_lossy(&o.stdout).trim().to_string();
        return choice_id(&picked)
            .map(str::to_string)
            .ok_or_else(|| anyhow!("nothing chosen"));
    }
    if !ui::is_interactive() {
        bail!("jump needs a terminal; pass a session name instead");
    }
    for (i, l) in lines.iter().enumerate() {
        println!("  [{}] {}", i + 1, l.replace('\t', "  "));
    }
    let ans = ui::prompt("  jump to › ")?;
    let n: usize = ans.trim().parse().unwrap_or(0);
    lines
        .get(n.wrapping_sub(1))
        .and_then(|l| choice_id(l))
        .map(str::to_string)
        .ok_or_else(|| anyhow!("no such choice"))
}

pub fn jump(query: Option<&str>) -> Result<()> {
    let env = Env::load()?;
    session::refresh_liveness(&env)?;
    let sessions = env.store.sessions()?;
    let s = match query {
        Some(q) => env.store.resolve(q)?,
        None => {
            if sessions.is_empty() {
                bail!("no sessions");
            }
            let id = pick_interactively(&choice_lines(&sessions))?;
            env.store.resolve(&id)?
        }
    };
    if !env.tmux.window_exists(&s.window_id) {
        bail!(
            "{}: its tmux window no longer exists (try `gmux restore`)",
            s.id
        );
    }
    if env.tmux.inside() {
        env.tmux.select_window(&s.window_id)?;
        let _ = env.tmux.select_pane(&s.pane_id);
        Ok(())
    } else {
        env.tmux.attach(&s.tmux_session, Some(&s.window_id), false)
    }
}

// ---------------------------------------------------------------------------
// restore
// ---------------------------------------------------------------------------

/// Start agents again for sessions whose tmux pane vanished (reboot, crash).
pub fn restore(queries: &[String], all: bool) -> Result<()> {
    let env = Env::load()?;
    session::refresh_liveness(&env)?;
    let targets: Vec<Session> = if all || queries.is_empty() {
        env.store
            .sessions()?
            .into_iter()
            .filter(|s| s.status == Status::Lost)
            .collect()
    } else {
        let mut v = Vec::new();
        for q in queries {
            v.extend(env.store.resolve_group(q)?);
        }
        v
    };
    if targets.is_empty() {
        ui::ok("nothing to restore: no session has lost its tmux window");
        return Ok(());
    }
    let mut failed = 0;
    for s in &targets {
        match session::resume(&env, s, Some("Continue where you left off."), None) {
            Ok(_) => {}
            Err(e) => {
                ui::error(format!("{}: {e:#}", s.id));
                failed += 1;
            }
        }
    }
    if failed > 0 {
        bail!("{failed} session(s) could not be restored");
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// path / shell-init / prompt / open / remote
// ---------------------------------------------------------------------------

pub fn path(query: &str) -> Result<()> {
    let env = Env::load()?;
    let s = env.store.resolve(query)?;
    if !s.worktree.is_dir() {
        bail!("{}: worktree {} is missing", s.id, s.worktree.display());
    }
    println!("{}", s.worktree.display());
    Ok(())
}

pub fn shell_init(shell: &str) -> Result<()> {
    let exe = std::env::current_exe().context("cannot locate the gmux executable")?;
    let exe = sh_quote(&exe.display().to_string());
    match shell {
        "bash" | "zsh" => {
            println!(
                "# gmux shell integration\n\
                 gcd() {{ local p; p=\"$({exe} path \"$@\")\" || return; cd \"$p\"; }}\n\
                 gmux_prompt() {{ {exe} prompt 2>/dev/null; }}\n\
                 # add to your prompt, e.g.:  PS1='$(gmux_prompt)'\"$PS1\"\n\
                 source <({exe} completions {shell})"
            );
        }
        "fish" => {
            println!(
                "# gmux shell integration\n\
                 function gcd; set -l p ({exe} path $argv); and cd $p; end\n\
                 function gmux_prompt; {exe} prompt 2>/dev/null; end\n\
                 {exe} completions fish | source"
            );
        }
        other => bail!("unsupported shell '{other}' (bash, zsh or fish)"),
    }
    Ok(())
}

/// Compact summary for a shell prompt; reads the state file only (no tmux calls).
pub fn prompt_text(sessions: &[Session]) -> String {
    if sessions.is_empty() {
        return String::new();
    }
    let n = |st: Status| sessions.iter().filter(|s| s.status == st).count();
    let waiting = sessions
        .iter()
        .filter(|s| s.status == Status::Running && s.waiting)
        .count();
    let mut parts: Vec<String> = Vec::new();
    if n(Status::Running) > 0 {
        parts.push(format!("▶{}", n(Status::Running)));
    }
    if waiting > 0 {
        parts.push(format!("⏸{waiting}"));
    }
    if n(Status::Done) > 0 {
        parts.push(format!("✓{}", n(Status::Done)));
    }
    if n(Status::Failed) + n(Status::Lost) > 0 {
        parts.push(format!("✗{}", n(Status::Failed) + n(Status::Lost)));
    }
    if n(Status::Queued) > 0 {
        parts.push(format!("…{}", n(Status::Queued)));
    }
    format!("[gmux {}] ", parts.join(" "))
}

pub fn prompt() -> Result<()> {
    let store = crate::store::Store::open()?;
    print!("{}", prompt_text(&store.sessions()?));
    Ok(())
}

pub fn open(query: &str, editor: Option<&str>) -> Result<()> {
    let env = Env::load()?;
    let s = env.store.resolve(query)?;
    if !s.worktree.is_dir() {
        bail!("{}: worktree {} is missing", s.id, s.worktree.display());
    }
    let editor = editor
        .map(str::to_string)
        .or_else(|| env.cfg.editor.clone())
        .or_else(|| std::env::var("VISUAL").ok().filter(|v| !v.is_empty()))
        .or_else(|| std::env::var("EDITOR").ok().filter(|v| !v.is_empty()))
        .unwrap_or_else(|| "code".to_string());
    // The editor command is user-authored (may carry flags); the path is an argument.
    let mut c = Command::new("sh");
    c.args(["-c", "$GMUX_EDITOR \"$1\"", "gmux-open"])
        .arg(&s.worktree)
        .env("GMUX_EDITOR", &editor);
    let code = passthrough(&mut c)?;
    if code != 0 {
        bail!("`{editor}` exited with status {code}");
    }
    ui::ok(format!("opened {} in {editor}", s.worktree.display()));
    Ok(())
}

/// Run gmux on another machine over SSH.
pub fn remote(host: &str, args: &[String]) -> Result<()> {
    if which("ssh").is_none() {
        bail!("`ssh` was not found on PATH");
    }
    let remote_cmd = std::iter::once("gmux".to_string())
        .chain(args.iter().map(|a| sh_quote(a)))
        .collect::<Vec<_>>()
        .join(" ");
    let mut c = Command::new("ssh");
    c.args(["-t", "--", host, &remote_cmd]);
    let code = passthrough(&mut c)?;
    if code != 0 {
        bail!("remote gmux exited with status {code}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::sample;

    #[test]
    fn picker_lines_roundtrip() {
        let mut a = sample("fix-1", "fix");
        a.prompt = "Fix the thing\nsecond line".into();
        let lines = choice_lines(&[a]);
        assert_eq!(choice_id(&lines[0]), Some("fix-1"));
        assert!(lines[0].contains("Fix the thing") && !lines[0].contains("second"));
        assert_eq!(choice_id(""), None);
    }

    #[test]
    fn prompt_summary() {
        assert_eq!(prompt_text(&[]), "");
        let mut a = sample("a", "a");
        let mut b = sample("b", "b");
        b.status = Status::Done;
        a.waiting = true;
        assert_eq!(prompt_text(&[a, b]), "[gmux ▶1 ⏸1 ✓1] ");
    }
}
