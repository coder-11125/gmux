//! `gmux git ...`: the git operations people actually need around agent
//! worktrees — status, diff, log, blame, stash, commit, merge, rebase, sync,
//! push, conflict inspection and resolution, PRs, branch cleanup.

use crate::cli::{GitArgs, GitCmd, SideArg, StashCmd};
use crate::git::{self, Side};
use crate::hooks::{self, Context as HookCtx};
use crate::session::Env;
use crate::store::Session;
use crate::ui::{self, Color};
use crate::util::which;
use anyhow::{anyhow, bail, Context, Result};
use std::path::{Path, PathBuf};

struct Target {
    dir: PathBuf,
    session: Option<Session>,
}

fn resolve_target(env: &Env, session: Option<&str>) -> Result<Target> {
    match session {
        Some(q) => {
            let s = env.store.resolve(q)?;
            if !s.worktree.is_dir() {
                bail!("{}: worktree {} is missing", s.id, s.worktree.display());
            }
            Ok(Target {
                dir: s.worktree.clone(),
                session: Some(s),
            })
        }
        None => Ok(Target {
            dir: git::toplevel(&std::env::current_dir()?)?,
            session: None,
        }),
    }
}

fn hook_ctx(t: &Target) -> HookCtx {
    match &t.session {
        Some(s) => HookCtx::for_session(s),
        None => HookCtx {
            worktree: t.dir.display().to_string(),
            ..Default::default()
        },
    }
}

/// Run git with inherited stdio and turn a non-zero exit into an error.
fn run_git(dir: &Path, args: &[&str]) -> Result<()> {
    let code = git::pass(dir, args)?;
    if code != 0 {
        bail!(
            "git {} failed (exit {code})",
            args.first().copied().unwrap_or("")
        );
    }
    Ok(())
}

fn popup_or_run(env: &Env, popup: bool, dir: &Path, args: &[&str]) -> Result<()> {
    if popup {
        let mut argv: Vec<String> = vec!["git".into(), "-C".into(), dir.display().to_string()];
        argv.extend(args.iter().map(|s| s.to_string()));
        env.tmux.display_popup(&argv, "90%", "90%")
    } else {
        run_git(dir, args)
    }
}

fn stash_ref(index: Option<u32>) -> Vec<String> {
    index
        .map(|i| vec![format!("stash@{{{i}}}")])
        .unwrap_or_default()
}

pub fn run(a: GitArgs) -> Result<()> {
    let env = Env::load()?;
    let t = resolve_target(&env, a.session.as_deref())?;
    let dir = t.dir.as_path();

    match a.cmd {
        GitCmd::Status { short } => status(dir, short),
        GitCmd::Diff {
            staged,
            stat,
            popup,
            paths,
        } => {
            let mut args: Vec<&str> = vec!["diff"];
            if staged {
                args.push("--cached");
            }
            if stat {
                args.push("--stat");
            }
            if !paths.is_empty() {
                args.push("--");
                args.extend(paths.iter().map(String::as_str));
            }
            popup_or_run(&env, popup, dir, &args)
        }
        GitCmd::Log {
            count,
            graph,
            popup,
        } => {
            let n = count.to_string();
            let mut args: Vec<&str> = vec!["log", "--oneline", "--decorate", "-n", &n];
            if graph {
                args.push("--graph");
            }
            popup_or_run(&env, popup, dir, &args)
        }
        GitCmd::Blame { file, lines, popup } => {
            let mut args: Vec<&str> = vec!["blame"];
            if let Some(l) = &lines {
                args.push("-L");
                args.push(l);
            }
            args.push("--");
            args.push(&file);
            popup_or_run(&env, popup, dir, &args)
        }
        GitCmd::Stash(cmd) => stash(dir, cmd),
        GitCmd::Commit {
            message,
            all,
            amend,
        } => {
            if all {
                git::out(dir, &["add", "-A"])?;
            }
            let mut args = vec!["commit", "-m", &message];
            if amend {
                args.push("--amend");
            }
            run_git(dir, &args)?;
            hooks::fire(&env.cfg, "git-commit", &hook_ctx(&t));
            Ok(())
        }
        GitCmd::Branch { name, from } => match name {
            None => run_git(dir, &["branch", "--list", "-vv"]),
            Some(n) => {
                if let Some(s) = &t.session {
                    bail!("refusing to switch branches inside a gmux session worktree: its record tracks branch '{}'", s.branch);
                }
                let mut args = vec!["checkout", "-b", &n];
                if let Some(f) = &from {
                    args.push(f);
                }
                run_git(dir, &args)
            }
        },
        GitCmd::Merge {
            branch,
            no_ff,
            squash,
        } => {
            let mut args = vec!["merge"];
            if squash {
                args.push("--squash");
            } else {
                args.push("--no-edit");
                if no_ff {
                    args.push("--no-ff");
                }
            }
            args.push(&branch);
            let o = git::raw(dir, &args)?;
            print!("{}", o.stdout);
            if !o.ok() {
                let files = git::conflicted_files(dir);
                if files.is_empty() {
                    bail!("merge failed: {}", o.stderr.trim());
                }
                bail!(
                    "merge stopped with {} conflicted file(s): {}\n  see them: gmux git conflicts\n  fix one:  gmux git resolve <file> --take ours|theirs|both\n  then:     git commit   (or abort: git merge --abort)",
                    files.len(),
                    files.join(", ")
                );
            }
            hooks::fire(&env.cfg, "git-merge", &hook_ctx(&t));
            Ok(())
        }
        GitCmd::Rebase { onto, abort, cont } => {
            if abort {
                return run_git(dir, &["rebase", "--abort"]);
            }
            if cont {
                return rebase_result(
                    dir,
                    git::raw(dir, &["-c", "core.editor=true", "rebase", "--continue"])?,
                );
            }
            let onto = onto
                .or_else(|| t.session.as_ref().map(|s| s.base_branch.clone()))
                .unwrap_or_else(|| git::default_branch(dir));
            rebase_result(dir, git::raw(dir, &["rebase", &onto])?)
        }
        GitCmd::Sync => sync(dir, t.session.as_ref()),
        GitCmd::Push {
            set_upstream,
            force_with_lease,
        } => {
            let branch = git::current_branch(dir)
                .ok_or_else(|| anyhow!("HEAD is detached; nothing to push"))?;
            let mut args = vec!["push"];
            if force_with_lease {
                args.push("--force-with-lease");
            }
            if set_upstream {
                args.extend(["-u", "origin", &branch]);
            }
            run_git(dir, &args)
        }
        GitCmd::Pull => run_git(dir, &["pull", "--ff-only"]),
        GitCmd::Conflicts => conflicts(dir),
        GitCmd::Resolve { file, take } => resolve(dir, &file, take),
        GitCmd::Pr { title, body, draft } => pr(dir, title, body, draft),
        GitCmd::Bisect { args } => {
            let mut a: Vec<&str> = vec!["bisect"];
            a.extend(args.iter().map(String::as_str));
            run_git(dir, &a)
        }
        GitCmd::Revert { rev, no_commit } => {
            let mut a = vec!["revert", "--no-edit"];
            if no_commit {
                a.push("--no-commit");
            }
            a.push(&rev);
            run_git(dir, &a)
        }
        GitCmd::CherryPick { revs } => {
            let mut a: Vec<&str> = vec!["cherry-pick"];
            a.extend(revs.iter().map(String::as_str));
            run_git(dir, &a)
        }
        GitCmd::Fixup { rev, squash } => {
            run_git(dir, &["commit", "--fixup", &rev])?;
            if squash {
                let parent = format!("{rev}^");
                let o = git::cmd(dir)
                    .env("GIT_SEQUENCE_EDITOR", "true")
                    .args(["rebase", "-i", "--autosquash", &parent])
                    .output()?;
                if !o.status.success() {
                    let _ = git::raw(dir, &["rebase", "--abort"]);
                    bail!(
                        "autosquash failed and was aborted: {}",
                        String::from_utf8_lossy(&o.stderr).trim()
                    );
                }
            }
            Ok(())
        }
        GitCmd::PruneBranches { dry_run } => prune_branches(&env, dir, dry_run),
    }
}

fn status(dir: &Path, short: bool) -> Result<()> {
    let s = git::status(dir)?;
    let branch = s.branch.clone().unwrap_or_else(|| "(detached)".into());
    if short {
        println!(
            "{branch}{} ↑{}↓{} +{} ~{} ?{}{}",
            if s.dirty() { "*" } else { "" },
            s.ahead,
            s.behind,
            s.staged,
            s.unstaged,
            s.untracked,
            if s.conflicted > 0 {
                format!(" !{}", s.conflicted)
            } else {
                String::new()
            }
        );
        return Ok(());
    }
    let upstream = s
        .upstream
        .as_deref()
        .map(|u| format!(" → {u}"))
        .unwrap_or_default();
    println!(
        "  {:<10} {}{upstream}  ↑{} ↓{}",
        ui::paint(Color::Dim, "branch"),
        ui::paint(Color::Bold, &branch),
        s.ahead,
        s.behind
    );
    println!(
        "  {:<10} {} staged · {} unstaged · {} untracked · {} conflicted",
        ui::paint(Color::Dim, "changes"),
        s.staged,
        s.unstaged,
        s.untracked,
        s.conflicted
    );
    if let Some(op) = git::operation_in_progress(dir) {
        println!("  {:<10} {op:?}", ui::paint(Color::Yellow, "in progress"));
    }
    if s.dirty() {
        println!();
        run_git(dir, &["status", "--short"])?;
    }
    Ok(())
}

fn stash(dir: &Path, cmd: StashCmd) -> Result<()> {
    match cmd {
        StashCmd::List => run_git(dir, &["stash", "list"]),
        StashCmd::Push {
            message,
            include_untracked,
        } => {
            let mut args = vec!["stash", "push"];
            if include_untracked {
                args.push("-u");
            }
            if let Some(m) = &message {
                args.push("-m");
                args.push(m);
            }
            run_git(dir, &args)
        }
        StashCmd::Pop { index } => stash_with(dir, "pop", index),
        StashCmd::Apply { index } => stash_with(dir, "apply", index),
        StashCmd::Drop { index } => stash_with(dir, "drop", index),
        StashCmd::Show { index } => {
            let r = stash_ref(index);
            let mut args = vec!["stash", "show", "-p"];
            args.extend(r.iter().map(String::as_str));
            run_git(dir, &args)
        }
    }
}

fn stash_with(dir: &Path, verb: &str, index: Option<u32>) -> Result<()> {
    let r = stash_ref(index);
    let mut args = vec!["stash", verb];
    args.extend(r.iter().map(String::as_str));
    run_git(dir, &args)
}

fn rebase_result(dir: &Path, o: crate::util::Out) -> Result<()> {
    print!("{}", o.stdout);
    if o.ok() {
        ui::ok("rebase complete");
        return Ok(());
    }
    let files = git::conflicted_files(dir);
    if files.is_empty() {
        bail!("rebase failed: {}", o.stderr.trim());
    }
    bail!(
        "rebase stopped on conflicts in: {}\n  inspect: gmux git conflicts\n  resolve: gmux git resolve <file> --take ours|theirs|both, then `git add <file>`\n  go on:   gmux git rebase --continue   (or --abort)",
        files.join(", ")
    )
}

fn sync(dir: &Path, session: Option<&Session>) -> Result<()> {
    if git::is_dirty(dir)? {
        bail!("working tree has uncommitted changes; commit or stash before syncing");
    }
    let has_remote = git::try_out(dir, &["remote"])
        .map(|r| !r.is_empty())
        .unwrap_or(false);
    if has_remote {
        ui::tag("fetch", "all remotes");
        run_git(dir, &["fetch", "--all", "--prune"])?;
    }
    let base = session
        .map(|s| s.base_branch.clone())
        .unwrap_or_else(|| git::default_branch(dir));
    // Prefer the remote-tracking branch when it exists and is ahead of local.
    let remote_ref = format!("origin/{base}");
    let onto = if has_remote && git::rev_parse(dir, &remote_ref).is_ok() {
        remote_ref
    } else {
        base
    };
    ui::tag("rebase", format!("onto {onto}"));
    rebase_result(dir, git::raw(dir, &["rebase", &onto])?)
}

fn conflicts(dir: &Path) -> Result<()> {
    let files = git::conflicted_files(dir);
    if files.is_empty() {
        ui::ok("no conflicts");
        return Ok(());
    }
    for f in &files {
        println!("{}", ui::paint(Color::Red, f));
        let text = std::fs::read_to_string(dir.join(f)).unwrap_or_default();
        let hunks = git::conflict_hunks(&text);
        if hunks.is_empty() {
            println!("    (no text markers — binary, deleted-vs-modified or rename conflict; resolve with git)");
        }
        for h in hunks {
            println!(
                "    lines {}-{}: ours {} line(s) / theirs {} line(s)",
                h.start_line,
                h.end_line,
                h.ours.len(),
                h.theirs.len()
            );
        }
    }
    println!("\n  hint     gmux git resolve <file> --take ours|theirs|both");
    Ok(())
}

fn resolve(dir: &Path, file: &str, take: SideArg) -> Result<()> {
    let rel = Path::new(file);
    if rel.is_absolute()
        || rel
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        bail!("give the file path relative to the repository");
    }
    let path = dir.join(rel);
    let text = std::fs::read_to_string(&path)
        .with_context(|| format!("cannot read {}", path.display()))?;
    let side = match take {
        SideArg::Ours => Side::Ours,
        SideArg::Theirs => Side::Theirs,
        SideArg::Both => Side::Both,
    };
    let resolved = git::resolve_text(&text, side)
        .ok_or_else(|| anyhow!("{file}: no conflict markers found"))?;
    std::fs::write(&path, resolved)?;
    git::out(dir, &["add", "--", file])?;
    ui::ok(format!("{file}: resolved ({take:?}) and staged"));
    let left = git::conflicted_files(dir);
    if left.is_empty() {
        println!("  hint     all conflicts resolved — finish with `git commit` (merge) or `gmux git rebase --continue`");
    } else {
        println!("  hint     still conflicted: {}", left.join(", "));
    }
    Ok(())
}

fn pr(dir: &Path, title: Option<String>, body: Option<String>, draft: bool) -> Result<()> {
    if which("gh").is_none() {
        bail!("the GitHub CLI (`gh`) is required for `gmux git pr`: https://cli.github.com");
    }
    let mut c = std::process::Command::new("gh");
    c.current_dir(dir).args(["pr", "create"]);
    match (&title, &body) {
        (Some(t), b) => {
            c.args(["--title", t, "--body", b.as_deref().unwrap_or("")]);
        }
        (None, Some(b)) => {
            c.args(["--fill", "--body", b]);
        }
        (None, None) => {
            c.arg("--fill");
        }
    }
    if draft {
        c.arg("--draft");
    }
    let code = crate::util::passthrough(&mut c)?;
    if code != 0 {
        bail!("gh pr create failed (exit {code})");
    }
    Ok(())
}

fn prune_branches(env: &Env, dir: &Path, dry_run: bool) -> Result<()> {
    let trunk = git::default_branch(dir);
    let merged = git::out(
        dir,
        &[
            "branch",
            "--merged",
            &trunk,
            "--format=%(refname:short)",
            "--list",
            "gmux-*",
        ],
    )?;
    let live: Vec<String> = env
        .store
        .sessions()?
        .into_iter()
        .map(|s| s.branch)
        .collect();
    let checked_out: Vec<String> = git::worktrees(dir)?
        .into_iter()
        .filter_map(|w| w.branch)
        .collect();
    let mut n = 0;
    for b in merged.lines().map(str::trim).filter(|b| !b.is_empty()) {
        if live.iter().any(|l| l == b) || checked_out.iter().any(|c| c == b) {
            continue;
        }
        if dry_run {
            ui::tag("would", format!("delete {b}"));
        } else {
            git::delete_branch(dir, b, false)?;
            ui::tag("delete", b);
        }
        n += 1;
    }
    if n == 0 {
        ui::ok(format!(
            "no merged gmux-* branches to remove (trunk: {trunk})"
        ));
    }
    Ok(())
}
