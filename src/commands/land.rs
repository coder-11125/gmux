//! Reviewing and landing work: `review`, `issue`, `review-pr`.

use crate::cli::LaunchArgs;
use crate::git;
use crate::session::Env;
use crate::ui::{self, Color};
use crate::util::{capture, which};
use anyhow::{anyhow, bail, Context, Result};
use std::path::Path;
use std::process::Command;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    pub status: char,
    pub path: String,
}

/// Parse `git diff --name-status` output (renames count as a modification of the new path).
pub fn parse_name_status(text: &str) -> Vec<Change> {
    text.lines()
        .filter_map(|l| {
            let mut it = l.split('\t');
            let st = it.next()?.chars().next()?;
            let path = it.next_back()?.to_string();
            Some(Change { status: st, path })
        })
        .collect()
}

fn changes(dir: &Path, base: &str) -> Vec<Change> {
    let mut v = git::try_out(dir, &["diff", "--name-status", base])
        .map(|t| parse_name_status(&t))
        .unwrap_or_default();
    if let Some(u) = git::try_out(dir, &["ls-files", "--others", "--exclude-standard"]) {
        for p in u.lines().filter(|l| !l.is_empty()) {
            v.push(Change {
                status: 'A',
                path: p.to_string(),
            });
        }
    }
    v.sort_by(|a, b| a.path.cmp(&b.path));
    v
}

/// Put `path` back to how it was at `base` (delete it if it did not exist there).
fn revert_path(dir: &Path, base: &str, path: &str) -> Result<()> {
    let existed = git::raw(dir, &["cat-file", "-e", &format!("{base}:{path}")])?.ok();
    if existed {
        git::out(dir, &["checkout", base, "--", path])?;
    } else {
        // Added by the agent: drop it from the index (if tracked) and from disk.
        let _ = git::raw(dir, &["rm", "-f", "-q", "--cached", "--", path]);
        let full = dir.join(path);
        if full.exists() {
            std::fs::remove_file(&full).with_context(|| format!("cannot remove {path}"))?;
        }
    }
    Ok(())
}

pub fn review(query: &str, list_only: bool, reject: Vec<String>, hunks: bool) -> Result<()> {
    let env = Env::load()?;
    let s = env.store.resolve(query)?;
    if !s.worktree.is_dir() {
        bail!("{}: worktree {} is missing", s.id, s.worktree.display());
    }
    let all = changes(&s.worktree, &s.base_commit);
    if all.is_empty() && reject.is_empty() {
        ui::ok(format!("{} has no changes to review", s.id));
        return Ok(());
    }
    if list_only {
        for c in &all {
            println!("  {} {}", c.status, c.path);
        }
        return Ok(());
    }

    let mut rejected: Vec<String> = Vec::new();
    if !reject.is_empty() {
        for p in &reject {
            if !all.iter().any(|c| &c.path == p) {
                bail!("{p} is not among the changed files (see `gmux review {query} --list`)");
            }
            revert_path(&s.worktree, &s.base_commit, p)?;
            rejected.push(p.clone());
        }
    } else {
        if !ui::is_interactive() {
            bail!("review is interactive; use --list, or --reject <path> from scripts");
        }
        let n = all.len();
        'files: for (i, c) in all.iter().enumerate() {
            loop {
                let stat = git::try_out(
                    &s.worktree,
                    &["diff", "--shortstat", &s.base_commit, "--", &c.path],
                )
                .unwrap_or_default();
                println!(
                    "\n  [{}/{n}] {} {}  {}",
                    i + 1,
                    ui::paint(Color::Yellow, &c.status.to_string()),
                    ui::paint(Color::Bold, &c.path),
                    ui::paint(Color::Dim, stat.trim())
                );
                let ans =
                    ui::prompt("  (a)ccept  (r)eject  (d)iff  (h)unks  (s)kip rest  (q)uit › ")?;
                match ans.to_ascii_lowercase().as_str() {
                    "d" => {
                        let _ = git::pass(&s.worktree, &["diff", &s.base_commit, "--", &c.path]);
                    }
                    "h" => {
                        let _ = git::pass(
                            &s.worktree,
                            &["checkout", "-p", &s.base_commit, "--", &c.path],
                        );
                        break;
                    }
                    "r" => {
                        revert_path(&s.worktree, &s.base_commit, &c.path)?;
                        rejected.push(c.path.clone());
                        break;
                    }
                    "s" => break 'files,
                    "q" => break 'files,
                    _ => break,
                }
            }
        }
    }
    let _ = hunks;
    if rejected.is_empty() {
        ui::tag("review", "nothing rejected");
        return Ok(());
    }
    git::out(&s.worktree, &["add", "-A"])?;
    if !git::raw(&s.worktree, &["diff", "--cached", "--quiet"])?.ok() {
        let msg = format!("gmux review: reject {}", rejected.join(", "));
        git::out(&s.worktree, &["commit", "-m", &msg])?;
    }
    ui::ok(format!(
        "rejected {} file(s) in {}: {}",
        rejected.len(),
        s.id,
        rejected.join(", ")
    ));
    Ok(())
}

fn gh_json(args: &[&str], dir: &Path) -> Result<serde_json::Value> {
    if which("gh").is_none() {
        bail!("the GitHub CLI (`gh`) is required: https://cli.github.com");
    }
    let o = capture(Command::new("gh").current_dir(dir).args(args))?;
    if !o.ok() {
        bail!("gh {} failed: {}", args.join(" "), o.stderr.trim());
    }
    serde_json::from_str(&o.stdout).context("unexpected output from gh")
}

pub fn issue_prompt(number: u64, title: &str, body: &str) -> String {
    format!(
        "Resolve GitHub issue #{number}: {title}\n\n{body}\n\nCommit your work with a message that references #{number}."
    )
    .trim()
    .to_string()
}

pub fn issue(number: u64, mut launch: LaunchArgs) -> Result<()> {
    let cwd = std::env::current_dir()?;
    let v = gh_json(
        &[
            "issue",
            "view",
            &number.to_string(),
            "--json",
            "number,title,body",
        ],
        &cwd,
    )?;
    let title = v["title"].as_str().unwrap_or("").to_string();
    let body = v["body"].as_str().unwrap_or("").to_string();
    launch.session = Some(format!("issue-{number}"));
    launch.prompt = Some(issue_prompt(number, &title, &body));
    ui::tag("issue", format!("#{number} {title}"));
    crate::commands::launch::run(launch)
}

pub fn review_pr_prompt(number: u64, title: &str, body: &str, base: &str) -> String {
    format!(
        "Review pull request #{number}: {title}\n\n{body}\n\n\
         The pull request's code is already checked out in this worktree. Inspect the changes \
         (`git diff origin/{base}...HEAD`), look for bugs, risky changes and missing tests, and \
         write your findings to REVIEW.md. Do not modify other files."
    )
}

pub fn review_pr(number: u64, mut launch: LaunchArgs) -> Result<()> {
    let cwd = std::env::current_dir()?;
    let root = git::main_root(&cwd)?;
    let v = gh_json(
        &[
            "pr",
            "view",
            &number.to_string(),
            "--json",
            "number,title,body,baseRefName",
        ],
        &root,
    )?;
    let title = v["title"].as_str().unwrap_or("").to_string();
    let body = v["body"].as_str().unwrap_or("").to_string();
    let base = v["baseRefName"].as_str().unwrap_or("main").to_string();
    let local = format!("refs/gmux/pr/{number}");
    let refspec = format!("+pull/{number}/head:{local}");
    ui::tag("fetch", format!("PR #{number}"));
    git::out(&root, &["fetch", "origin", &refspec])
        .map_err(|e| anyhow!("cannot fetch PR #{number} from origin: {e}"))?;
    launch.session = Some(format!("pr-{number}"));
    launch.prompt = Some(review_pr_prompt(number, &title, &body, &base));
    launch.base = Some(local);
    crate::commands::launch::run(launch)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn name_status_parsing() {
        let c = parse_name_status("M\tsrc/a.rs\nA\tnew.txt\nR100\told.rs\tnew.rs\nD\tgone");
        assert_eq!(c.len(), 4);
        assert_eq!(
            c[0],
            Change {
                status: 'M',
                path: "src/a.rs".into()
            }
        );
        assert_eq!(
            c[2],
            Change {
                status: 'R',
                path: "new.rs".into()
            }
        );
        assert_eq!(c[3].status, 'D');
    }

    #[test]
    fn prompts() {
        let p = issue_prompt(7, "Crash", "stack trace");
        assert!(p.starts_with("Resolve GitHub issue #7: Crash"));
        assert!(p.contains("references #7"));
        assert!(review_pr_prompt(3, "T", "B", "main").contains("origin/main...HEAD"));
    }
}
