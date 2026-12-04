//! Thin, typed wrapper around the `git` CLI.
//!
//! Design rules:
//! * every call is `git -C <dir> ...` with an explicit argv (no shell);
//! * `LC_ALL=C` so output is stable, but control flow never depends on
//!   parsing human-readable messages — only exit codes and porcelain formats;
//! * paths are canonicalized before they are compared.

use crate::util::{canon, capture, passthrough, run_ok, Out};
use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};
use std::process::Command;

pub fn cmd(dir: &Path) -> Command {
    let mut c = Command::new("git");
    c.arg("-C")
        .arg(dir)
        .env("LC_ALL", "C")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_EDITOR", "true")
        .env("GIT_MERGE_AUTOEDIT", "no");
    c
}

/// stdout (trimmed) of a git command; error on non-zero exit.
pub fn out(dir: &Path, args: &[&str]) -> Result<String> {
    Ok(run_ok(cmd(dir).args(args))?.trim().to_string())
}

/// Raw output including exit code.
pub fn raw(dir: &Path, args: &[&str]) -> Result<Out> {
    capture(cmd(dir).args(args))
}

/// stdout (trimmed) on success, `None` on any failure.
pub fn try_out(dir: &Path, args: &[&str]) -> Option<String> {
    let o = raw(dir, args).ok()?;
    o.ok().then(|| o.stdout.trim().to_string())
}

/// Run with inherited stdio (pagers, interactive output); returns exit code.
pub fn pass(dir: &Path, args: &[&str]) -> Result<i32> {
    passthrough(cmd(dir).args(args))
}

pub fn version() -> Result<(u32, u32)> {
    let o = capture(Command::new("git").arg("--version"))?;
    parse_version(&o.stdout)
        .with_context(|| format!("cannot parse git version from {:?}", o.stdout))
}

/// Parse the first `major.minor` pair out of a version string such as
/// `git version 2.53.0` or `tmux 3.6a`.
pub fn parse_version(s: &str) -> Option<(u32, u32)> {
    let start = s.find(|c: char| c.is_ascii_digit())?;
    let rest = &s[start..];
    let mut parts = rest.split(|c: char| !c.is_ascii_digit());
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next().and_then(|m| m.parse().ok()).unwrap_or(0);
    Some((major, minor))
}

/// Top-level directory of the working tree containing `dir`.
pub fn toplevel(dir: &Path) -> Result<PathBuf> {
    let o = raw(dir, &["rev-parse", "--show-toplevel"])?;
    if !o.ok() {
        bail!("not a git repository: {}", dir.display());
    }
    Ok(canon(Path::new(o.stdout.trim())))
}

/// Root of the *main* working tree even when `dir` is inside a linked worktree.
pub fn main_root(dir: &Path) -> Result<PathBuf> {
    let o = raw(
        dir,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?;
    if !o.ok() {
        bail!("not a git repository: {}", dir.display());
    }
    let common = canon(Path::new(o.stdout.trim()));
    if common.file_name().map(|n| n == ".git").unwrap_or(false) {
        Ok(common.parent().map(Path::to_path_buf).unwrap_or(common))
    } else {
        // Bare repository or unusual layout: fall back to the toplevel.
        toplevel(dir)
    }
}

pub fn current_branch(dir: &Path) -> Option<String> {
    try_out(dir, &["symbolic-ref", "--short", "-q", "HEAD"]).filter(|s| !s.is_empty())
}

pub fn rev_parse(dir: &Path, rev: &str) -> Result<String> {
    out(
        dir,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("{rev}^{{commit}}"),
        ],
    )
    .with_context(|| format!("unknown revision '{rev}'"))
}

pub fn branch_exists(dir: &Path, name: &str) -> bool {
    raw(
        dir,
        &[
            "show-ref",
            "--verify",
            "--quiet",
            &format!("refs/heads/{name}"),
        ],
    )
    .map(|o| o.ok())
    .unwrap_or(false)
}

/// Best guess for the repository's trunk branch.
pub fn default_branch(dir: &Path) -> String {
    if let Some(r) = try_out(
        dir,
        &["symbolic-ref", "--short", "-q", "refs/remotes/origin/HEAD"],
    ) {
        if let Some(b) = r.strip_prefix("origin/") {
            return b.to_string();
        }
    }
    for cand in ["main", "master", "trunk", "develop"] {
        if branch_exists(dir, cand) {
            return cand.to_string();
        }
    }
    current_branch(dir).unwrap_or_else(|| "main".to_string())
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Worktree {
    pub path: PathBuf,
    pub head: String,
    pub branch: Option<String>,
    pub bare: bool,
    pub detached: bool,
    pub prunable: bool,
}

pub fn parse_worktrees(text: &str) -> Vec<Worktree> {
    let mut list = Vec::new();
    let mut cur: Option<Worktree> = None;
    for line in text.lines() {
        if line.is_empty() {
            if let Some(w) = cur.take() {
                list.push(w);
            }
            continue;
        }
        let (key, val) = line.split_once(' ').unwrap_or((line, ""));
        match key {
            "worktree" => {
                if let Some(w) = cur.take() {
                    list.push(w);
                }
                cur = Some(Worktree {
                    path: PathBuf::from(val),
                    ..Default::default()
                });
            }
            "HEAD" => {
                if let Some(w) = cur.as_mut() {
                    w.head = val.to_string();
                }
            }
            "branch" => {
                if let Some(w) = cur.as_mut() {
                    w.branch = Some(val.strip_prefix("refs/heads/").unwrap_or(val).to_string());
                }
            }
            "bare" => {
                if let Some(w) = cur.as_mut() {
                    w.bare = true;
                }
            }
            "detached" => {
                if let Some(w) = cur.as_mut() {
                    w.detached = true;
                }
            }
            "prunable" => {
                if let Some(w) = cur.as_mut() {
                    w.prunable = true;
                }
            }
            _ => {}
        }
    }
    if let Some(w) = cur {
        list.push(w);
    }
    list
}

pub fn worktrees(dir: &Path) -> Result<Vec<Worktree>> {
    let text = run_ok(cmd(dir).args(["worktree", "list", "--porcelain"]))?;
    Ok(parse_worktrees(&text))
}

/// The worktree that currently has `branch` checked out, if any.
pub fn worktree_for_branch(dir: &Path, branch: &str) -> Result<Option<PathBuf>> {
    Ok(worktrees(dir)?
        .into_iter()
        .find(|w| w.branch.as_deref() == Some(branch))
        .map(|w| canon(&w.path)))
}

pub fn worktree_add(repo: &Path, path: &Path, branch: &str, start: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("cannot create {}", parent.display()))?;
    }
    run_ok(
        cmd(repo)
            .args(["worktree", "add", "-b", branch])
            .arg(path)
            .arg(start),
    )
    .map(|_| ())
}

pub fn worktree_remove(repo: &Path, path: &Path, force: bool) -> Result<()> {
    let mut c = cmd(repo);
    c.args(["worktree", "remove"]);
    if force {
        c.arg("--force");
    }
    c.arg(path);
    run_ok(&mut c).map(|_| ())
}

pub fn worktree_prune(repo: &Path) {
    let _ = raw(repo, &["worktree", "prune"]);
}

pub fn delete_branch(repo: &Path, branch: &str, force: bool) -> Result<()> {
    out(repo, &["branch", if force { "-D" } else { "-d" }, branch]).map(|_| ())
}

// ---------------------------------------------------------------------------
// Checkpoints: hidden snapshot commits (refs/gmux/ckpt/<id>/<ms>) that never
// touch the branch, the real index or the working tree.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Checkpoint {
    pub refname: String,
    pub sha: String,
    pub time: i64,
    pub subject: String,
}

const MAX_CHECKPOINTS: usize = 100;

fn ckpt_prefix(id: &str) -> String {
    format!("refs/gmux/ckpt/{id}/")
}

/// Newest first.
pub fn checkpoints(dir: &Path, id: &str) -> Vec<Checkpoint> {
    let prefix = ckpt_prefix(id);
    let Some(text) = try_out(
        dir,
        &[
            "for-each-ref",
            "--sort=-refname",
            "--format=%(refname)|%(objectname)|%(creatordate:unix)|%(subject)",
            &prefix,
        ],
    ) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|l| {
            let mut p = l.splitn(4, '|');
            Some(Checkpoint {
                refname: p.next()?.to_string(),
                sha: p.next()?.to_string(),
                time: p.next()?.parse().ok()?,
                subject: p.next().unwrap_or("").to_string(),
            })
        })
        .collect()
}

/// Snapshot everything in `dir` (tracked, staged and untracked-not-ignored)
/// as a hidden commit. Returns `None` when nothing changed since HEAD or since
/// the previous checkpoint.
pub fn checkpoint(dir: &Path, id: &str, msg: &str) -> Result<Option<String>> {
    let gitdir = PathBuf::from(out(dir, &["rev-parse", "--absolute-git-dir"])?);
    let idx = gitdir.join(format!("gmux-ckpt-index-{}", std::process::id()));
    let _ = std::fs::remove_file(&idx);
    let with_index = |args: &[&str]| -> Result<String> {
        Ok(run_ok(cmd(dir).env("GIT_INDEX_FILE", &idx).args(args))?
            .trim()
            .to_string())
    };
    let result: Result<Option<String>> = (|| {
        let head = out(dir, &["rev-parse", "HEAD"])?;
        let head_tree = out(dir, &["rev-parse", "HEAD^{tree}"])?;
        with_index(&["read-tree", "HEAD"])?;
        with_index(&["add", "-A"])?;
        let tree = with_index(&["write-tree"])?;
        if tree == head_tree {
            return Ok(None);
        }
        let existing = checkpoints(dir, id);
        if let Some(last) = existing.first() {
            if try_out(dir, &["rev-parse", &format!("{}^{{tree}}", last.sha)]).as_deref()
                == Some(&tree)
                && try_out(dir, &["rev-parse", &format!("{}^", last.sha)]).as_deref() == Some(&head)
            {
                return Ok(None);
            }
        }
        let commit = run_ok(
            cmd(dir)
                .env("GIT_AUTHOR_NAME", "gmux")
                .env("GIT_AUTHOR_EMAIL", "gmux@localhost")
                .env("GIT_COMMITTER_NAME", "gmux")
                .env("GIT_COMMITTER_EMAIL", "gmux@localhost")
                .args(["commit-tree", &tree, "-p", &head, "-m", msg]),
        )?
        .trim()
        .to_string();
        // Millisecond timestamp keeps refs sortable; the counter breaks ties.
        let ms = chrono::Utc::now().timestamp_millis();
        let name = format!("{}{ms:013}", ckpt_prefix(id));
        out(dir, &["update-ref", &name, &commit])?;
        for old in existing.iter().skip(MAX_CHECKPOINTS - 1) {
            let _ = raw(dir, &["update-ref", "-d", &old.refname]);
        }
        Ok(Some(commit))
    })();
    let _ = std::fs::remove_file(&idx);
    result
}

/// Put the working tree back exactly as it was at checkpoint `sha`, moving
/// the branch back to the commit the snapshot was taken on. Callers should
/// take a safety checkpoint first.
pub fn restore_checkpoint(dir: &Path, sha: &str) -> Result<()> {
    out(dir, &["clean", "-fdq"])?;
    out(dir, &["reset", "-q", "--hard", sha])?;
    out(dir, &["reset", "-q", "--mixed", &format!("{sha}^")])?;
    Ok(())
}

pub fn delete_checkpoints(repo: &Path, id: &str) {
    for c in checkpoints(repo, id) {
        let _ = raw(repo, &["update-ref", "-d", &c.refname]);
    }
}

// ---------------------------------------------------------------------------
// Provenance notes
// ---------------------------------------------------------------------------

pub const NOTES_REF: &str = "gmux";

/// Attach `note` (refs/notes/gmux) to every commit in `base..head`.
pub fn annotate_range(repo: &Path, base: &str, head: &str, note: &str) -> Result<usize> {
    let list = out(
        repo,
        &["rev-list", "--max-count=200", &format!("{base}..{head}")],
    )?;
    let mut n = 0;
    for sha in list.lines().filter(|l| !l.is_empty()) {
        let r = raw(
            repo,
            &[
                "-c",
                "user.name=gmux",
                "-c",
                "user.email=gmux@localhost",
                "notes",
                "--ref",
                NOTES_REF,
                "add",
                "-f",
                "-m",
                note,
                sha,
            ],
        )?;
        if r.ok() {
            n += 1;
        }
    }
    Ok(n)
}

pub fn note_for(repo: &Path, rev: &str) -> Option<String> {
    try_out(repo, &["notes", "--ref", NOTES_REF, "show", rev])
}

// ---------------------------------------------------------------------------
// Sparse checkout and submodules for new worktrees
// ---------------------------------------------------------------------------

pub fn sparse_checkout(worktree: &Path, paths: &[String]) -> Result<()> {
    if paths.is_empty() {
        return Ok(());
    }
    let v = version()?;
    if v < (2, 37) {
        bail!(
            "sparse worktrees need git 2.37 or newer (found {}.{})",
            v.0,
            v.1
        );
    }
    let mut args: Vec<&str> = vec!["sparse-checkout", "set", "--cone"];
    args.extend(paths.iter().map(String::as_str));
    out(worktree, &args).map(|_| ())
}

pub fn init_submodules(worktree: &Path) -> Result<bool> {
    if !worktree.join(".gitmodules").is_file() {
        return Ok(false);
    }
    out(worktree, &["submodule", "update", "--init", "--recursive"])?;
    Ok(true)
}

/// True when the working tree has any change, including untracked files.
pub fn is_dirty(dir: &Path) -> Result<bool> {
    Ok(!out(dir, &["status", "--porcelain"])?.is_empty())
}

/// True when tracked files have changes (untracked files ignored).
pub fn has_tracked_changes(dir: &Path) -> Result<bool> {
    Ok(!out(dir, &["status", "--porcelain", "--untracked-files=no"])?.is_empty())
}

pub fn conflicted_files(dir: &Path) -> Vec<String> {
    try_out(dir, &["diff", "--name-only", "--diff-filter=U"])
        .map(|s| s.lines().map(str::to_string).collect())
        .unwrap_or_default()
}

pub fn commits_between(dir: &Path, base: &str, head: &str) -> Result<usize> {
    let n = out(dir, &["rev-list", "--count", &format!("{base}..{head}")])?;
    Ok(n.parse().unwrap_or(0))
}

pub fn is_ancestor(dir: &Path, ancestor: &str, descendant: &str) -> bool {
    raw(dir, &["merge-base", "--is-ancestor", ancestor, descendant])
        .map(|o| o.ok())
        .unwrap_or(false)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Operation {
    Merge,
    Rebase,
    CherryPick,
}

/// An unfinished multi-step operation in this working tree, if any.
pub fn operation_in_progress(dir: &Path) -> Option<Operation> {
    let path_of = |name: &str| {
        try_out(dir, &["rev-parse", "--git-path", name]).map(|p| {
            let p = PathBuf::from(p);
            if p.is_absolute() {
                p
            } else {
                dir.join(p)
            }
        })
    };
    if path_of("MERGE_HEAD").map(|p| p.exists()).unwrap_or(false) {
        return Some(Operation::Merge);
    }
    for d in ["rebase-merge", "rebase-apply"] {
        if path_of(d).map(|p| p.exists()).unwrap_or(false) {
            return Some(Operation::Rebase);
        }
    }
    if path_of("CHERRY_PICK_HEAD")
        .map(|p| p.exists())
        .unwrap_or(false)
    {
        return Some(Operation::CherryPick);
    }
    None
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Status {
    pub oid: Option<String>,
    pub branch: Option<String>,
    pub upstream: Option<String>,
    pub ahead: u32,
    pub behind: u32,
    pub staged: u32,
    pub unstaged: u32,
    pub untracked: u32,
    pub conflicted: u32,
}

impl Status {
    pub fn dirty(&self) -> bool {
        self.staged + self.unstaged + self.untracked + self.conflicted > 0
    }
}

pub fn status(dir: &Path) -> Result<Status> {
    let text = run_ok(cmd(dir).args(["status", "--porcelain=v2", "--branch"]))?;
    Ok(parse_status_v2(&text))
}

/// Parse `git status --porcelain=v2 --branch`.
pub fn parse_status_v2(text: &str) -> Status {
    let mut s = Status::default();
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("# branch.oid ") {
            s.oid = (rest != "(initial)").then(|| rest.to_string());
        } else if let Some(rest) = line.strip_prefix("# branch.head ") {
            s.branch = (rest != "(detached)").then(|| rest.to_string());
        } else if let Some(rest) = line.strip_prefix("# branch.upstream ") {
            s.upstream = Some(rest.to_string());
        } else if let Some(rest) = line.strip_prefix("# branch.ab ") {
            for tok in rest.split_whitespace() {
                if let Some(n) = tok.strip_prefix('+') {
                    s.ahead = n.parse().unwrap_or(0);
                } else if let Some(n) = tok.strip_prefix('-') {
                    s.behind = n.parse().unwrap_or(0);
                }
            }
        } else if line.starts_with("1 ") || line.starts_with("2 ") {
            let xy: Vec<char> = line.chars().skip(2).take(2).collect();
            if xy.len() == 2 {
                if xy[0] != '.' {
                    s.staged += 1;
                }
                if xy[1] != '.' {
                    s.unstaged += 1;
                }
            }
        } else if line.starts_with("u ") {
            s.conflicted += 1;
        } else if line.starts_with("? ") {
            s.untracked += 1;
        }
    }
    s
}

// ---------------------------------------------------------------------------
// Conflict markers
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConflictHunk {
    /// 1-based line of the `<<<<<<<` marker.
    pub start_line: usize,
    /// 1-based line of the `>>>>>>>` marker.
    pub end_line: usize,
    pub ours: Vec<String>,
    pub theirs: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Ours,
    Theirs,
    Both,
}

fn is_marker(line: &str, c: char) -> bool {
    let n = line.chars().take_while(|&x| x == c).count();
    n >= 7
        && line[n..]
            .chars()
            .next()
            .map(|x| x == ' ' || x == '\n' || x == '\r')
            .unwrap_or(true)
}

/// Locate conflict hunks in file contents (supports diff3 style too).
pub fn conflict_hunks(text: &str) -> Vec<ConflictHunk> {
    #[derive(PartialEq)]
    enum St {
        Outside,
        Ours,
        Base,
        Theirs,
    }
    let mut st = St::Outside;
    let mut hunks = Vec::new();
    let (mut start, mut ours, mut theirs) = (0usize, Vec::new(), Vec::new());
    for (i, line) in text.lines().enumerate() {
        let n = i + 1;
        match st {
            St::Outside => {
                if is_marker(line, '<') {
                    st = St::Ours;
                    start = n;
                    ours = Vec::new();
                    theirs = Vec::new();
                }
            }
            St::Ours => {
                if is_marker(line, '|') {
                    st = St::Base;
                } else if is_marker(line, '=') {
                    st = St::Theirs;
                } else {
                    ours.push(line.to_string());
                }
            }
            St::Base => {
                if is_marker(line, '=') {
                    st = St::Theirs;
                }
            }
            St::Theirs => {
                if is_marker(line, '>') {
                    hunks.push(ConflictHunk {
                        start_line: start,
                        end_line: n,
                        ours: std::mem::take(&mut ours),
                        theirs: std::mem::take(&mut theirs),
                    });
                    st = St::Outside;
                } else {
                    theirs.push(line.to_string());
                }
            }
        }
    }
    hunks
}

/// Resolve every conflict hunk in `text` by taking one side or both.
/// Returns `None` if there are no (complete) conflict markers.
pub fn resolve_text(text: &str, side: Side) -> Option<String> {
    let hunks = conflict_hunks(text);
    if hunks.is_empty() {
        return None;
    }
    let mut out = String::with_capacity(text.len());
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let mut idx = 0usize;
    for h in &hunks {
        while idx + 1 < h.start_line {
            out.push_str(lines[idx]);
            idx += 1;
        }
        let pick: Vec<&String> = match side {
            Side::Ours => h.ours.iter().collect(),
            Side::Theirs => h.theirs.iter().collect(),
            Side::Both => h.ours.iter().chain(h.theirs.iter()).collect(),
        };
        for l in pick {
            out.push_str(l);
            out.push('\n');
        }
        idx = h.end_line;
    }
    while idx < lines.len() {
        out.push_str(lines[idx]);
        idx += 1;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions() {
        assert_eq!(parse_version("git version 2.53.0"), Some((2, 53)));
        assert_eq!(parse_version("tmux 3.6a"), Some((3, 6)));
        assert_eq!(parse_version("tmux next-3.5"), Some((3, 5)));
        assert_eq!(parse_version("nonsense"), None);
    }

    #[test]
    fn worktree_porcelain() {
        let text = "worktree /r\nHEAD abc\nbranch refs/heads/main\n\n\
                    worktree /w/gmux-a\nHEAD def\nbranch refs/heads/gmux-a\n\n\
                    worktree /w/det\nHEAD 123\ndetached\nprunable gitdir file points to non-existent location\n";
        let w = parse_worktrees(text);
        assert_eq!(w.len(), 3);
        assert_eq!(w[0].branch.as_deref(), Some("main"));
        assert_eq!(w[1].path, PathBuf::from("/w/gmux-a"));
        assert!(w[2].detached && w[2].prunable && w[2].branch.is_none());
    }

    #[test]
    fn status_v2() {
        let text = "# branch.oid abc123\n# branch.head feat\n# branch.upstream origin/feat\n# branch.ab +2 -3\n\
                    1 M. N... 100644 100644 100644 a b file1\n\
                    1 .M N... 100644 100644 100644 a b file2\n\
                    1 MM N... 100644 100644 100644 a b file3\n\
                    2 R. N... 100644 100644 100644 a b R100 new\told\n\
                    u UU N... 1 2 3 4 a b c conflict\n\
                    ? untracked\n? another\n! ignored\n";
        let s = parse_status_v2(text);
        assert_eq!(s.branch.as_deref(), Some("feat"));
        assert_eq!(s.upstream.as_deref(), Some("origin/feat"));
        assert_eq!((s.ahead, s.behind), (2, 3));
        assert_eq!(s.staged, 3); // M., MM, R.
        assert_eq!(s.unstaged, 2); // .M, MM
        assert_eq!(s.untracked, 2);
        assert_eq!(s.conflicted, 1);
        assert!(s.dirty());
    }

    #[test]
    fn status_detached_initial() {
        let s = parse_status_v2("# branch.oid (initial)\n# branch.head (detached)\n");
        assert_eq!(s.oid, None);
        assert_eq!(s.branch, None);
        assert!(!s.dirty());
    }

    const CONFLICT: &str =
        "keep1\n<<<<<<< HEAD\nours1\nours2\n=======\ntheirs1\n>>>>>>> feature\nkeep2\n\
<<<<<<< HEAD\na\n||||||| base\nb\n=======\nc\n>>>>>>> feature\nkeep3\n";

    #[test]
    fn hunks_found() {
        let h = conflict_hunks(CONFLICT);
        assert_eq!(h.len(), 2);
        assert_eq!((h[0].start_line, h[0].end_line), (2, 7));
        assert_eq!(h[0].ours, vec!["ours1", "ours2"]);
        assert_eq!(h[0].theirs, vec!["theirs1"]);
        assert_eq!(h[1].ours, vec!["a"]);
        assert_eq!(h[1].theirs, vec!["c"]);
    }

    #[test]
    fn resolve_sides() {
        assert_eq!(
            resolve_text(CONFLICT, Side::Ours).unwrap(),
            "keep1\nours1\nours2\nkeep2\na\nkeep3\n"
        );
        assert_eq!(
            resolve_text(CONFLICT, Side::Theirs).unwrap(),
            "keep1\ntheirs1\nkeep2\nc\nkeep3\n"
        );
        assert_eq!(
            resolve_text(CONFLICT, Side::Both).unwrap(),
            "keep1\nours1\nours2\ntheirs1\nkeep2\na\nc\nkeep3\n"
        );
        assert!(resolve_text("no conflicts here\n", Side::Ours).is_none());
    }

    #[test]
    fn marker_detection_is_strict() {
        assert!(is_marker("<<<<<<< HEAD", '<'));
        assert!(is_marker("=======", '='));
        assert!(!is_marker("<<<<<< short", '<'));
        assert!(is_marker("======== x", '='));
        assert!(!is_marker("=======x", '='));
    }
}
