//! `gmux diff`: everything an agent changed versus where it started —
//! commits and uncommitted edits together.

use crate::git;
use crate::store::Store;
use anyhow::{anyhow, bail, Result};
use std::path::PathBuf;

/// Use `delta` as the pager when it is installed and the user has not chosen one.
fn prefer_delta(dir: &std::path::Path) -> bool {
    use std::io::IsTerminal;
    std::io::stdout().is_terminal()
        && std::env::var_os("GIT_PAGER").is_none()
        && crate::util::which("delta").is_some()
        && git::try_out(dir, &["config", "core.pager"]).is_none_or_empty()
}

trait NoneOrEmpty {
    fn is_none_or_empty(&self) -> bool;
}
impl NoneOrEmpty for Option<String> {
    fn is_none_or_empty(&self) -> bool {
        self.as_deref().map(str::is_empty).unwrap_or(true)
    }
}

pub fn run(
    session: Option<&str>,
    stat: bool,
    name_only: bool,
    staged: bool,
    base: Option<String>,
    path: Option<String>,
    no_pager: bool,
) -> Result<()> {
    let (dir, default_base): (PathBuf, String) = match session {
        Some(q) => {
            let s = Store::open()?.resolve(q)?;
            if !s.worktree.is_dir() {
                bail!("{}: worktree {} is missing", s.id, s.worktree.display());
            }
            (s.worktree.clone(), s.base_commit.clone())
        }
        None => {
            let top = git::toplevel(&std::env::current_dir()?)?;
            let trunk = git::default_branch(&top);
            let mb = git::try_out(&top, &["merge-base", "HEAD", &trunk]).ok_or_else(|| {
                anyhow!("cannot find a merge base with '{trunk}'; pass --base <rev>")
            })?;
            (top, mb)
        }
    };
    let base = base.unwrap_or(default_base);

    let mut args: Vec<&str> = Vec::new();
    if no_pager {
        args.push("--no-pager");
    } else if prefer_delta(&dir) {
        args.extend(["-c", "core.pager=delta"]);
    }
    args.push("diff");
    if stat {
        args.push("--stat");
    }
    if name_only {
        args.push("--name-only");
    }
    if staged {
        args.push("--cached");
    }
    args.push(&base);
    if let Some(p) = &path {
        args.push("--");
        args.push(p);
    }
    let code = git::pass(&dir, &args)?;
    if code > 1 {
        bail!("git diff failed (exit {code})");
    }

    // `git diff` cannot show files git does not track yet; say so rather than hide them.
    if !staged {
        if let Some(untracked) = git::try_out(&dir, &["ls-files", "--others", "--exclude-standard"])
        {
            let list: Vec<&str> = untracked.lines().collect();
            if !list.is_empty() {
                eprintln!(
                    "\n  note     {} untracked file(s) not shown above: {}",
                    list.len(),
                    list.join(", ")
                );
            }
        }
    }
    Ok(())
}
