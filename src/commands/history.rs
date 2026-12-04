//! Checkpoints, undo and provenance.

use crate::git;
use crate::session::Env;
use crate::ui::{self, Cell};
use anyhow::{anyhow, bail, Result};

pub fn checkpoint(query: &str, message: &str) -> Result<()> {
    let env = Env::load()?;
    let s = env.store.resolve(query)?;
    if !s.worktree.is_dir() {
        bail!("{}: worktree is missing", s.id);
    }
    match git::checkpoint(&s.worktree, &s.id, message)? {
        Some(c) => ui::ok(format!("checkpoint {} of {}", &c[..10], s.id)),
        None => ui::tag(
            "checkpoint",
            format!("{}: nothing changed since the last one", s.id),
        ),
    }
    Ok(())
}

pub fn checkpoints(query: &str) -> Result<()> {
    let env = Env::load()?;
    let s = env.store.resolve(query)?;
    let list = git::checkpoints(&s.repo_root, &s.id);
    if list.is_empty() {
        println!("  No checkpoints yet for {}.", s.id);
        return Ok(());
    }
    let rows: Vec<Vec<Cell>> = list
        .iter()
        .enumerate()
        .map(|(i, c)| {
            let t = chrono::DateTime::from_timestamp(c.time, 0).unwrap_or_default();
            vec![
                Cell::plain((i + 1).to_string()),
                Cell::plain(c.sha[..10].to_string()),
                Cell::plain(format!("{} ago", ui::ago(t))),
                Cell::plain(c.subject.clone()),
            ]
        })
        .collect();
    print!("{}", ui::table(&["#", "COMMIT", "AGE", "NOTE"], &rows));
    Ok(())
}

pub fn undo(query: &str, which: &str) -> Result<()> {
    let env = Env::load()?;
    let s = env.store.resolve(query)?;
    if !s.worktree.is_dir() {
        bail!("{}: worktree is missing", s.id);
    }
    let list = git::checkpoints(&s.repo_root, &s.id);
    let target = match which.parse::<usize>() {
        Ok(n) if n >= 1 && n <= list.len() => list[n - 1].clone(),
        Ok(_) => bail!(
            "{} has {} checkpoint(s); see `gmux checkpoints`",
            s.id,
            list.len()
        ),
        Err(_) => list
            .iter()
            .find(|c| c.sha.starts_with(which))
            .cloned()
            .ok_or_else(|| anyhow!("no checkpoint '{which}' for {}", s.id))?,
    };
    // Make the undo itself undoable.
    if let Some(c) = git::checkpoint(&s.worktree, &s.id, "gmux: before undo")? {
        ui::tag("safety", format!("saved current state as {}", &c[..10]));
    }
    git::restore_checkpoint(&s.worktree, &target.sha)?;
    ui::ok(format!(
        "{} restored to checkpoint {}",
        s.id,
        &target.sha[..10]
    ));
    Ok(())
}

pub fn provenance(rev: Option<&str>) -> Result<()> {
    let cwd = std::env::current_dir()?;
    let top = git::toplevel(&cwd)?;
    let rev = rev.unwrap_or("HEAD");
    match git::note_for(&top, rev) {
        Some(n) => {
            println!("{n}");
            Ok(())
        }
        None => bail!(
            "{rev} has no gmux provenance note (it was not produced by a merged gmux session)"
        ),
    }
}
