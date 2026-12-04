//! The optional per-session supervisor.
//!
//! Exit detection never depends on it (the pane wrapper reports exits), but the
//! supervisor adds the things that need to watch a *running* agent: "waiting
//! for you" detection, timeouts, cost budgets, and lost-pane detection. It is
//! a detached process that exits as soon as the session stops running.

use crate::config::Config;
use crate::hooks::{self, Context as HookCtx};
use crate::notify;
use crate::session::{self, Env};
use crate::store::{Session, Status};
use crate::ui;
use crate::util::INTERRUPTED;
use anyhow::Result;
use chrono::Utc;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::process::{Command, Stdio};
use std::sync::atomic::Ordering;
use std::time::Duration;

const POLL: Duration = Duration::from_secs(2);
/// Output must be unchanged for this long before a prompt counts as "waiting".
const STABLE_SECS: i64 = 4;

#[derive(Debug, PartialEq, Eq)]
pub enum Tick {
    Continue,
    Stop,
}

fn hash_text(s: &str) -> u64 {
    let mut h = DefaultHasher::new();
    s.hash(&mut h);
    h.finish()
}

/// Do any of `patterns` match the last lines of `text`? Invalid patterns are ignored.
pub fn looks_waiting(patterns: &[String], text: &str) -> bool {
    let lines: Vec<&str> = text.trim_end().lines().collect();
    let tail = lines[lines.len().saturating_sub(8)..].join("\n");
    patterns
        .iter()
        .filter_map(|p| regex::Regex::new(p).ok())
        .any(|re| re.is_match(&tail))
}

/// Last number captured by `pattern` (group 1) in `text`.
pub fn extract_cost(pattern: &str, text: &str) -> Option<f64> {
    let re = regex::Regex::new(pattern).ok()?;
    re.captures_iter(text)
        .filter_map(|c| c.get(1)?.as_str().replace(',', "").parse::<f64>().ok())
        .last()
}

/// One supervision step for a session.
pub fn tick(env: &Env, id: &str) -> Result<Tick> {
    let Some(s) = env.store.get(id)? else {
        return Ok(Tick::Stop);
    };
    if s.status != Status::Running {
        return Ok(Tick::Stop);
    }
    let cfg = env.cfg_for(&s);
    if s.pane_id.is_empty() {
        return Ok(Tick::Continue);
    }
    if !env.tmux.pane_exists(&s.pane_id) {
        let changed = session::refresh_liveness(env)?;
        if changed.contains(&s.id) {
            if let Some(l) = env.store.get(&s.id)? {
                notify::notify(&cfg, "lost", &l);
            }
        }
        return Ok(Tick::Stop);
    }

    if let Some(limit) = s.timeout_secs {
        let started = s.started_at.unwrap_or(s.created_at);
        if (Utc::now() - started).num_seconds() >= limit as i64 {
            stop_agent(env, &s, &cfg, "timeout");
            return Ok(Tick::Stop);
        }
    }

    let now = Utc::now();
    if let Some(every) = cfg.checkpoint_secs() {
        let due = s
            .last_checkpoint
            .map(|t| (now - t).num_seconds() >= every as i64)
            .unwrap_or(true);
        if due && s.worktree.is_dir() {
            let _ = crate::git::checkpoint(&s.worktree, &s.id, "gmux: automatic checkpoint");
            let _ = env.store.update(&s.id, |r| r.last_checkpoint = Some(now));
        }
    }
    let text = env.tmux.capture_pane(&s.pane_id, 200).unwrap_or_default();
    let h = hash_text(&text);
    let mut waiting = s.waiting;
    let mut last_activity = s.last_activity.unwrap_or(now);
    let mut cost = s.cost_usd;
    let mut changed = false;

    if h != s.last_hash {
        last_activity = now;
        waiting = false;
        changed = true;
    } else {
        let stable = (now - last_activity).num_seconds() >= STABLE_SECS;
        let idle = cfg
            .idle_minutes
            .map(|m| (now - last_activity).num_seconds() >= i64::from(m) * 60)
            .unwrap_or(false);
        if (stable && looks_waiting(&cfg.waiting_patterns, &text)) || idle {
            waiting = true;
        }
    }
    if let Some(p) = &cfg.cost_pattern {
        if let Some(c) = extract_cost(p, &text) {
            if cost != Some(c) {
                cost = Some(c);
                changed = true;
            }
        }
    }
    let became_waiting = waiting && !s.waiting;
    if changed || waiting != s.waiting {
        let updated = env.store.update(&s.id, |r| {
            r.last_hash = h;
            r.last_activity = Some(last_activity);
            r.waiting = waiting;
            r.cost_usd = cost;
        })?;
        if became_waiting {
            notify::notify(&cfg, "waiting", &updated);
            hooks::fire(&cfg, "session-waiting", &HookCtx::for_session(&updated));
        }
    }
    if let (Some(c), Some(max)) = (cost, s.max_cost) {
        if c > max {
            stop_agent(env, &s, &cfg, "budget");
            return Ok(Tick::Stop);
        }
    }
    Ok(Tick::Continue)
}

/// Stop a running agent: Ctrl-C first, then kill the pane if it ignores it.
pub fn stop_agent(env: &Env, s: &Session, cfg: &Config, reason: &str) {
    let _ = env
        .store
        .update(&s.id, |r| r.reason = Some(reason.to_string()));
    let _ = env.tmux.exec(&["send-keys", "-t", &s.pane_id, "C-c"]);
    for _ in 0..16 {
        std::thread::sleep(Duration::from_millis(500));
        match env.store.get(&s.id) {
            Ok(Some(cur)) if cur.status == Status::Running => {}
            _ => return, // the wrapper reported the exit (and notified)
        }
    }
    // Ignored Ctrl-C: record the outcome ourselves, then kill the pane.
    let _ = session::record_exit(env, &s.id, 124);
    let _ = env.tmux.kill_pane(&s.pane_id);
    let _ = cfg;
}

/// Loop until the session stops running.
pub fn run_supervisor(env: &Env, id: &str) -> Result<()> {
    loop {
        if tick(env, id)? == Tick::Stop {
            return Ok(());
        }
        std::thread::sleep(POLL);
    }
}

/// Foreground supervision of every running session (`gmux watch`).
pub fn watch(env: &Env, once: bool) -> Result<()> {
    let mut seen: std::collections::HashMap<String, (Status, bool)> = Default::default();
    loop {
        if INTERRUPTED.load(Ordering::SeqCst) {
            return Ok(());
        }
        for s in env.store.sessions()? {
            if s.status == Status::Running {
                let _ = tick(env, &s.id);
            }
        }
        let _ = session::dispatch_queue(env);
        for s in env.store.sessions()? {
            let key = (s.status, s.waiting);
            if seen.get(&s.id) != Some(&key) {
                if seen.contains_key(&s.id) || once {
                    let st = if s.waiting && s.status == Status::Running {
                        "waiting".to_string()
                    } else {
                        s.status.label().to_string()
                    };
                    ui::tag("watch", format!("{} → {st}", s.id));
                }
                seen.insert(s.id.clone(), key);
            }
        }
        if once {
            return Ok(());
        }
        std::thread::sleep(POLL);
    }
}

/// Start a detached supervisor for `id` (survives the launching terminal).
pub fn spawn(env: &Env, id: &str) {
    if !env.cfg.supervise || std::env::var_os("GMUX_NO_SUPERVISE").is_some() {
        return;
    }
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    use std::os::unix::process::CommandExt;
    let mut c = Command::new(exe);
    c.args(["_supervise", id])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // SAFETY: setsid is async-signal-safe and runs between fork and exec.
    unsafe {
        c.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let _ = c.spawn();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waiting_detection_looks_only_at_the_tail() {
        let pats = crate::config::default_waiting_patterns();
        assert!(looks_waiting(
            &pats,
            "work\nDo you want to proceed? (y/n)\n"
        ));
        assert!(!looks_waiting(&pats, "all fine\ncompiling\n"));
        let mut long = String::from("Do you want to proceed?\n");
        for i in 0..20 {
            long.push_str(&format!("line {i}\n"));
        }
        assert!(!looks_waiting(&pats, &long), "old prompts scrolled away");
        assert!(!looks_waiting(&["(unclosed".to_string()], "x"));
    }

    #[test]
    fn cost_extraction_takes_the_last_match() {
        let p = r"Total cost:\s*\$([0-9.,]+)";
        assert_eq!(
            extract_cost(p, "Total cost: $0.50\nmore\nTotal cost: $1.25"),
            Some(1.25)
        );
        assert_eq!(extract_cost(p, "nothing"), None);
        assert_eq!(extract_cost("(", "x"), None);
    }
}
