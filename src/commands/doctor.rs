//! `gmux doctor`: compare recorded state with what git and tmux actually have.
//!
//! Repairs are limited to bookkeeping that cannot lose work (marking a session
//! lost, dropping a record whose worktree *and* branch are both gone, pruning
//! dead worktree metadata). Anything that would delete data is only reported,
//! together with the command to run.

use crate::config::Config;
use crate::git;
use crate::hooks;
use crate::session::{self, Env};
use crate::store::{Session, Status};
use crate::tmux::{self, Tmux};
use crate::ui::{self, Cell, Color};
use crate::util::which;
use anyhow::Result;
use serde::Serialize;
use std::collections::BTreeSet;
use std::path::PathBuf;

#[derive(Debug, Serialize, Clone)]
pub struct Issue {
    pub session: Option<String>,
    pub kind: &'static str,
    pub detail: String,
    pub fixable: bool,
    pub fixed: bool,
}

fn issue(
    session: Option<&str>,
    kind: &'static str,
    detail: impl Into<String>,
    fixable: bool,
) -> Issue {
    Issue {
        session: session.map(str::to_string),
        kind,
        detail: detail.into(),
        fixable,
        fixed: false,
    }
}

pub fn tool_issues() -> Vec<Issue> {
    let mut v = Vec::new();
    match git::version() {
        Ok(ver) if ver >= (2, 17) => {}
        Ok(ver) => v.push(issue(
            None,
            "git-old",
            format!(
                "git {}.{} found; 2.17+ is required for `worktree remove`",
                ver.0, ver.1
            ),
            false,
        )),
        Err(e) => v.push(issue(None, "git-missing", format!("{e:#}"), false)),
    }
    match Tmux::version() {
        Ok(ver) if ver >= tmux::MIN_VERSION => {}
        Ok(ver) => v.push(issue(
            None,
            "tmux-old",
            format!(
                "tmux {}.{} found; {}.{}+ is required",
                ver.0,
                ver.1,
                tmux::MIN_VERSION.0,
                tmux::MIN_VERSION.1
            ),
            false,
        )),
        Err(e) => v.push(issue(None, "tmux-missing", format!("{e:#}"), false)),
    }
    v
}

fn check_session(s: &Session, live_panes: &[String]) -> Vec<Issue> {
    let mut v = Vec::new();
    let id = Some(s.id.as_str());
    let wt_exists = s.worktree.is_dir();
    let branch_exists = s.repo_root.is_dir() && git::branch_exists(&s.repo_root, &s.branch);

    if !s.repo_root.is_dir() {
        v.push(issue(
            id,
            "repo-missing",
            format!("repository {} no longer exists", s.repo_root.display()),
            false,
        ));
        return v;
    }
    if s.status == Status::Running && !s.pane_id.is_empty() && !live_panes.contains(&s.pane_id) {
        v.push(issue(
            id,
            "pane-missing",
            format!(
                "tmux pane {} is gone but the agent was never recorded as exited",
                s.pane_id
            ),
            true,
        ));
    }
    if !wt_exists && !branch_exists {
        v.push(issue(
            id,
            "stale-record",
            "worktree and branch are both gone; the record is dead weight",
            true,
        ));
    } else if !wt_exists {
        v.push(issue(id, "worktree-missing", format!("worktree {} is missing but branch {} still exists (merge it: gmux finish {} --merge)", s.worktree.display(), s.branch, s.id), false));
    } else if !branch_exists {
        v.push(issue(
            id,
            "branch-missing",
            format!("branch {} is gone but its worktree still exists", s.branch),
            false,
        ));
    } else if let Ok(list) = git::worktrees(&s.repo_root) {
        let registered = list
            .iter()
            .any(|w| crate::util::canon(&w.path) == s.worktree);
        if !registered {
            v.push(issue(
                id,
                "unregistered-worktree",
                format!(
                    "{} exists but git does not know it as a worktree",
                    s.worktree.display()
                ),
                false,
            ));
        }
    }
    v
}

fn orphan_issues(repos: &BTreeSet<PathBuf>, known: &[Session]) -> Vec<Issue> {
    let mut v = Vec::new();
    for repo in repos {
        if !repo.is_dir() {
            continue;
        }
        let mut with_worktree: BTreeSet<String> = BTreeSet::new();
        if let Ok(list) = git::worktrees(repo) {
            for w in list {
                if w.prunable {
                    v.push(issue(
                        None,
                        "prunable-worktree",
                        format!("git lists a dead worktree entry for {}", w.path.display()),
                        true,
                    ));
                }
                if let Some(b) = &w.branch {
                    if b.starts_with("gmux-") {
                        with_worktree.insert(b.clone());
                        if !known.iter().any(|s| &s.branch == b) {
                            v.push(issue(None, "orphan-worktree", format!("{} (branch {b}) has no session record; remove with: git -C {} worktree remove --force {}", w.path.display(), repo.display(), w.path.display()), false));
                        }
                    }
                }
            }
        }
        if let Some(out) = git::try_out(
            repo,
            &[
                "for-each-ref",
                "--format=%(refname:short)",
                "refs/heads/gmux-*",
            ],
        ) {
            for b in out.lines() {
                if !known.iter().any(|s| s.branch == b) && !with_worktree.contains(b) {
                    v.push(issue(
                        None,
                        "orphan-branch",
                        format!(
                            "branch {b} in {} has no session; delete with: git -C {} branch -D {b}",
                            repo.display(),
                            repo.display()
                        ),
                        false,
                    ));
                }
            }
        }
    }
    v
}

pub fn run(json: bool, fix: bool, verbose: bool) -> Result<()> {
    let env = Env::load()?;
    let mut issues = tool_issues();

    let live = env.tmux.all_pane_ids().unwrap_or_default();
    let sessions = env.store.sessions()?;
    let mut repos: BTreeSet<PathBuf> = BTreeSet::new();
    for s in &sessions {
        repos.insert(s.repo_root.clone());
        issues.extend(check_session(s, &live));
    }
    if let Ok(cwd) = std::env::current_dir() {
        if let Ok(root) = git::main_root(&cwd) {
            repos.insert(root);
        }
    }
    issues.extend(orphan_issues(&repos, &sessions));

    let cfg: Config = env.cfg.clone();
    for ev in hooks::unknown_events(&cfg) {
        issues.push(issue(
            None,
            "unknown-hook-event",
            format!(
                "hook event '{ev}' is not one of: {}",
                hooks::EVENTS.join(", ")
            ),
            false,
        ));
    }

    if fix {
        apply_fixes(&env, &mut issues)?;
    }

    let remaining = issues.iter().filter(|i| !i.fixed).count();
    if json {
        println!("{}", serde_json::to_string_pretty(&issues)?);
    } else if issues.is_empty() {
        ui::ok(format!("all clear ({} session(s) checked)", sessions.len()));
        if verbose {
            println!(
                "  tmux     {}",
                Tmux::version()
                    .map(|v| format!("{}.{}", v.0, v.1))
                    .unwrap_or_default()
            );
            println!(
                "  git      {}",
                git::version()
                    .map(|v| format!("{}.{}", v.0, v.1))
                    .unwrap_or_default()
            );
            println!(
                "  gh       {}",
                which("gh")
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| "not installed (needed only for `gmux git pr`)".into())
            );
        }
    } else {
        let rows: Vec<Vec<Cell>> = issues
            .iter()
            .map(|i| {
                let state = if i.fixed {
                    Cell::colored("fixed", Color::Green)
                } else if i.fixable {
                    Cell::colored("fixable", Color::Yellow)
                } else {
                    Cell::colored("manual", Color::Red)
                };
                vec![
                    Cell::plain(i.session.clone().unwrap_or_else(|| "-".into())),
                    Cell::plain(i.kind),
                    state,
                    Cell::plain(i.detail.clone()),
                ]
            })
            .collect();
        print!(
            "{}",
            ui::table(&["SESSION", "ISSUE", "STATE", "DETAIL"], &rows)
        );
        if remaining > 0 && issues.iter().any(|i| i.fixable && !i.fixed) {
            println!("\n  hint     run `gmux doctor --fix` to repair what is safe to repair");
        }
    }
    if remaining > 0 {
        std::process::exit(1);
    }
    Ok(())
}

fn apply_fixes(env: &Env, issues: &mut [Issue]) -> Result<()> {
    session::refresh_liveness(env)?; // handles every pane-missing issue
    let sessions = env.store.sessions()?;
    for i in issues.iter_mut().filter(|i| i.fixable) {
        match i.kind {
            "pane-missing" => i.fixed = true,
            "stale-record" => {
                if let Some(id) = &i.session {
                    i.fixed = env.store.remove(id)?.is_some();
                }
            }
            "prunable-worktree" => {
                for repo in sessions
                    .iter()
                    .map(|s| &s.repo_root)
                    .collect::<BTreeSet<_>>()
                {
                    git::worktree_prune(repo);
                }
                if let Ok(cwd) = std::env::current_dir() {
                    if let Ok(root) = git::main_root(&cwd) {
                        git::worktree_prune(&root);
                    }
                }
                i.fixed = true;
            }
            _ => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::sample;

    #[test]
    fn missing_repo_is_reported_first_and_alone() {
        let s = sample("a-1", "a");
        let v = check_session(&s, &[]);
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].kind, "repo-missing");
        assert!(!v[0].fixable);
    }

    #[test]
    fn dead_pane_and_stale_record_detected() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = sample("a-1", "a");
        s.repo_root = dir.path().to_path_buf();
        std::process::Command::new("git")
            .arg("-C")
            .arg(dir.path())
            .arg("init")
            .arg("-q")
            .status()
            .unwrap();
        let kinds: Vec<_> = check_session(&s, &["%9".to_string()])
            .iter()
            .map(|i| i.kind)
            .collect();
        assert!(kinds.contains(&"pane-missing"));
        assert!(kinds.contains(&"stale-record"));
        s.status = Status::Done;
        let kinds: Vec<_> = check_session(&s, &[]).iter().map(|i| i.kind).collect();
        assert!(
            !kinds.contains(&"pane-missing"),
            "finished sessions don't need a pane"
        );
    }
}
