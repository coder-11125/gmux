//! `gmux gc` (disk usage and cleanup) and `gmux scan` (secret scan).

use crate::git;
use crate::session::{self, Action, Env, FinishOpts};
use crate::store::{Session, Status};
use crate::ui::{self, Cell, Color};
use crate::util::{capture, parse_duration};
use anyhow::{bail, Result};
use chrono::Utc;
use std::collections::BTreeSet;
use std::process::Command;

/// Disk usage of a directory in bytes (via `du -sk`, portable across macOS and Linux).
pub fn dir_size(path: &std::path::Path) -> u64 {
    capture(Command::new("du").arg("-sk").arg(path))
        .ok()
        .and_then(|o| {
            o.stdout
                .split_whitespace()
                .next()
                .and_then(|n| n.parse::<u64>().ok())
        })
        .map(|k| k * 1024)
        .unwrap_or(0)
}

pub fn human(bytes: u64) -> String {
    const U: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = bytes as f64;
    let mut i = 0;
    while v >= 1024.0 && i < U.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{bytes} B")
    } else {
        format!("{v:.1} {}", U[i])
    }
}

/// Why a session may be pruned automatically, or `None` if it holds unmerged work.
pub fn prunable(s: &Session, sum: &session::Summary) -> Option<&'static str> {
    if s.status == Status::Running || s.status == Status::Queued {
        return None;
    }
    if !sum.worktree_exists && sum.commits == 0 {
        return Some("worktree already gone");
    }
    if sum.dirty {
        return None;
    }
    if sum.commits == 0 {
        return Some("no changes");
    }
    if git::is_ancestor(&s.repo_root, &s.branch, &s.base_branch) {
        return Some("already merged");
    }
    None
}

pub fn gc(older: Option<String>, prune: bool, force: bool, yes: bool) -> Result<()> {
    let env = Env::load()?;
    session::refresh_liveness(&env)?;
    let min_age = older
        .as_deref()
        .map(parse_duration)
        .transpose()?
        .unwrap_or(0) as i64;
    let sessions = env.store.sessions()?;
    let mut rows: Vec<Vec<Cell>> = Vec::new();
    let mut total = 0u64;
    let mut doomed: Vec<(Session, u64)> = Vec::new();
    for s in &sessions {
        let sum = session::summarize(s);
        let size = if sum.worktree_exists {
            dir_size(&s.worktree)
        } else {
            0
        };
        total += size;
        let since = s.finished_at.unwrap_or(s.created_at);
        let age = (Utc::now() - since).num_seconds().max(0);
        let reason = prunable(s, &sum);
        let eligible = age >= min_age
            && (reason.is_some()
                || (force && s.status != Status::Running && s.status != Status::Queued));
        if eligible {
            doomed.push((s.clone(), size));
        }
        rows.push(vec![
            Cell::plain(s.id.clone()),
            Cell::colored(
                s.status.label(),
                crate::commands::sessions::status_color(s.status),
            ),
            Cell::plain(ui::ago(since)),
            Cell::plain(human(size)),
            Cell::plain(format!(
                "{} commit(s){}",
                sum.commits,
                if sum.dirty { " +dirty" } else { "" }
            )),
            match (eligible, reason) {
                (true, Some(r)) => Cell::colored(r, Color::Green),
                (true, None) => Cell::colored("forced", Color::Yellow),
                (false, _) => Cell::plain("-"),
            },
        ]);
    }
    if rows.is_empty() {
        println!("  No sessions.");
    } else {
        print!(
            "{}",
            ui::table(&["ID", "STATUS", "AGE", "SIZE", "WORK", "PRUNABLE"], &rows)
        );
        println!(
            "\n  {} in {} session worktree(s)",
            human(total),
            sessions.len()
        );
    }

    // Leftovers that belong to no session.
    let live: BTreeSet<String> = sessions.iter().map(|s| s.id.clone()).collect();
    let mut orphan_refs: Vec<(std::path::PathBuf, String)> = Vec::new();
    let repos: BTreeSet<std::path::PathBuf> =
        sessions.iter().map(|s| s.repo_root.clone()).collect();
    for r in &repos {
        if let Some(t) = git::try_out(
            r,
            &["for-each-ref", "--format=%(refname)", "refs/gmux/ckpt/"],
        ) {
            for name in t.lines() {
                let id = name
                    .trim_start_matches("refs/gmux/ckpt/")
                    .split('/')
                    .next()
                    .unwrap_or("");
                if !live.contains(id) {
                    orphan_refs.push((r.clone(), name.to_string()));
                }
            }
        }
    }
    let mut orphan_logs: Vec<std::path::PathBuf> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(env.store.log_dir()) {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if let Some(id) = name.strip_suffix(".log") {
                if !live.contains(id) {
                    orphan_logs.push(e.path());
                }
            }
        }
    }
    if !orphan_refs.is_empty() || !orphan_logs.is_empty() {
        println!(
            "  orphaned: {} checkpoint ref(s), {} log file(s)",
            orphan_refs.len(),
            orphan_logs.len()
        );
    }

    if !prune {
        if !doomed.is_empty() || !orphan_refs.is_empty() || !orphan_logs.is_empty() {
            println!("  run `gmux gc --prune` to remove what is marked prunable");
        }
        return Ok(());
    }
    if doomed.is_empty() && orphan_refs.is_empty() && orphan_logs.is_empty() {
        ui::ok("nothing to clean");
        return Ok(());
    }
    if !doomed.is_empty()
        && !ui::confirm(
            &format!("Remove {} session(s) and their worktrees?", doomed.len()),
            false,
            yes,
        )?
    {
        bail!("cancelled; nothing removed");
    }
    let mut reclaimed = 0u64;
    let opts = FinishOpts {
        action: Action::Discard,
        force: true,
        yes: true,
        ..FinishOpts::default()
    };
    for (s, size) in &doomed {
        env.store.append_history(s, "gc").ok();
        match session::finish(&env, s, &opts) {
            Ok(_) => reclaimed += size,
            Err(e) => ui::error(format!("{e:#}")),
        }
    }
    for (repo, name) in &orphan_refs {
        let _ = git::raw(repo, &["update-ref", "-d", name]);
    }
    for p in &orphan_logs {
        reclaimed += std::fs::metadata(p).map(|m| m.len()).unwrap_or(0);
        let _ = std::fs::remove_file(p);
    }
    for r in &repos {
        git::worktree_prune(r);
    }
    ui::ok(format!("reclaimed about {}", human(reclaimed)));
    Ok(())
}

pub fn scan(query: &str) -> Result<()> {
    let env = Env::load()?;
    let s = env.store.resolve(query)?;
    if !s.worktree.is_dir() {
        bail!("{}: worktree is missing", s.id);
    }
    let cfg = env.cfg_for(&s);
    let _ = git::raw(&s.worktree, &["add", "-N", "."]);
    let allow: Vec<regex::Regex> = cfg
        .secret_allow
        .iter()
        .filter_map(|a| regex::Regex::new(a).ok())
        .collect();
    let diff = git::out(&s.worktree, &["diff", "-U0", "--no-color", &s.base_commit])?;
    let found = crate::secrets::scan_diff(&diff, &allow);
    if found.is_empty() {
        ui::ok(format!("{}: no secrets found in the changes", s.id));
        return Ok(());
    }
    for f in &found {
        if f.line > 0 {
            println!("  {}:{}  {} ({})", f.file, f.line, f.kind, f.excerpt);
        } else {
            println!("  {}  {}", f.file, f.kind);
        }
    }
    bail!("{} possible secret(s) found", found.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::sample;

    #[test]
    fn human_sizes() {
        assert_eq!(human(0), "0 B");
        assert_eq!(human(1536), "1.5 KB");
        assert_eq!(human(5 * 1024 * 1024), "5.0 MB");
    }

    #[test]
    fn prunable_rules() {
        let mut s = sample("a-1", "a");
        let none = session::Summary {
            commits: 0,
            dirty: false,
            worktree_exists: true,
        };
        assert_eq!(
            prunable(&s, &none),
            None,
            "running sessions are never pruned"
        );
        s.status = Status::Done;
        assert_eq!(prunable(&s, &none), Some("no changes"));
        let dirty = session::Summary {
            commits: 0,
            dirty: true,
            worktree_exists: true,
        };
        assert_eq!(prunable(&s, &dirty), None);
        let gone = session::Summary {
            commits: 0,
            dirty: false,
            worktree_exists: false,
        };
        assert_eq!(prunable(&s, &gone), Some("worktree already gone"));
    }
}
