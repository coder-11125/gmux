//! History, reports and log replay.

use crate::git;
use crate::session::{self, Env};
use crate::ui::{self, Cell, Color};
use anyhow::{anyhow, bail, Result};
use chrono::{DateTime, Utc};
use serde_json::Value;
use std::path::PathBuf;

fn field<'a>(v: &'a Value, k: &str) -> &'a str {
    v[k].as_str().unwrap_or("")
}

/// Does a history record match a search term (id, name, agent, prompt, outcome)?
pub fn matches(v: &Value, term: &str) -> bool {
    let t = term.to_lowercase();
    ["id", "name", "agent", "prompt", "outcome"]
        .iter()
        .any(|k| field(v, k).to_lowercase().contains(&t))
}

pub fn history(search: Option<&str>, limit: usize, json: bool) -> Result<()> {
    let env = Env::load()?;
    let mut all: Vec<Value> = env.store.history()?;
    if let Some(t) = search {
        all.retain(|v| matches(v, t));
    }
    all.reverse(); // newest first
    all.truncate(limit);
    if json {
        println!("{}", serde_json::to_string_pretty(&all)?);
        return Ok(());
    }
    if all.is_empty() {
        println!("  No finished sessions recorded yet.");
        return Ok(());
    }
    let rows: Vec<Vec<Cell>> = all
        .iter()
        .map(|v| {
            let closed = v["closed_at"]
                .as_str()
                .and_then(|t| t.parse::<DateTime<Utc>>().ok())
                .map(|t| format!("{} ago", ui::ago(t)))
                .unwrap_or_default();
            let outcome = field(v, "outcome");
            let color = match outcome {
                "merged" | "squashed" => Color::Green,
                "discarded" | "gc" => Color::Dim,
                _ => Color::Yellow,
            };
            vec![
                Cell::plain(field(v, "id")),
                Cell::colored(outcome, color),
                Cell::plain(crate::commands::sessions::agent_label(field(v, "agent"))),
                Cell::plain(closed),
                Cell::plain(
                    field(v, "prompt")
                        .lines()
                        .next()
                        .unwrap_or("")
                        .chars()
                        .take(60)
                        .collect::<String>(),
                ),
            ]
        })
        .collect();
    print!(
        "{}",
        ui::table(&["ID", "OUTCOME", "AGENT", "CLOSED", "PROMPT"], &rows)
    );
    Ok(())
}

fn fmt_dur(secs: i64) -> String {
    crate::commands::misc::fmt_duration(secs.max(0))
}

/// Markdown report for a live session, suitable for pasting into a PR.
pub fn report(query: &str, output: Option<PathBuf>) -> Result<()> {
    let env = Env::load()?;
    session::refresh_liveness(&env)?;
    let s = env.store.resolve(query)?;
    let sum = session::summarize(&s);
    let stat = crate::commands::orch::diff_stat(&s);
    let files: Vec<String> = crate::commands::orch::changed_files(&s)
        .into_iter()
        .collect();
    let commits = git::try_out(
        &s.repo_root,
        &[
            "log",
            "--format=- %s (%h)",
            &format!("{}..{}", s.base_commit, s.branch),
        ],
    )
    .unwrap_or_default();
    let duration = match (s.started_at.or(Some(s.created_at)), s.finished_at) {
        (Some(a), Some(b)) => fmt_dur((b - a).num_seconds()),
        (Some(a), None) => format!("{} (running)", fmt_dur((Utc::now() - a).num_seconds())),
        _ => "-".into(),
    };
    let mut md = format!("# {}\n\n", s.name);
    md.push_str(&format!("**Task**\n\n{}\n\n", s.prompt.trim()));
    md.push_str("| | |\n|---|---|\n");
    md.push_str(&format!("| Session | `{}` |\n", s.id));
    md.push_str(&format!(
        "| Agent | `{}` |\n",
        crate::commands::sessions::agent_label(&s.agent)
    ));
    md.push_str(&format!("| Status | {} |\n", s.status.label()));
    md.push_str(&format!("| Duration | {duration} |\n"));
    md.push_str(&format!(
        "| Branch | `{}` (from `{}`) |\n",
        s.branch, s.base_branch
    ));
    md.push_str(&format!(
        "| Changes | {} commit(s), {} file(s), +{} −{}{} |\n",
        sum.commits,
        stat.files,
        stat.insertions,
        stat.deletions,
        if sum.dirty { ", uncommitted work" } else { "" }
    ));
    if let Some(v) = s.verified {
        md.push_str(&format!(
            "| Verify | {} |\n",
            if v { "passed" } else { "FAILED" }
        ));
    }
    if let Some(c) = s.cost_usd {
        md.push_str(&format!("| Cost | ${c:.2} |\n"));
    }
    if !commits.is_empty() {
        md.push_str(&format!("\n**Commits**\n\n{commits}\n"));
    }
    if !files.is_empty() {
        md.push_str("\n**Files**\n\n");
        for f in &files {
            md.push_str(&format!("- `{f}`\n"));
        }
    }
    match output {
        Some(p) => {
            std::fs::write(&p, &md)?;
            ui::ok(format!("wrote {}", p.display()));
        }
        None => print!("{md}"),
    }
    Ok(())
}

/// Find the recorded log for an id or unique id prefix (works after the session is gone).
pub fn find_log(dir: &std::path::Path, query: &str) -> Result<PathBuf> {
    let mut hits: Vec<PathBuf> = Vec::new();
    for e in std::fs::read_dir(dir)
        .map_err(|_| anyhow!("no logs recorded yet"))?
        .flatten()
    {
        let name = e.file_name().to_string_lossy().to_string();
        if let Some(id) = name.strip_suffix(".log") {
            if id == query {
                return Ok(e.path());
            }
            if id.starts_with(query) {
                hits.push(e.path());
            }
        }
    }
    match hits.len() {
        0 => bail!("no recorded log matches '{query}'"),
        1 => Ok(hits.remove(0)),
        n => bail!("'{query}' matches {n} logs; use a longer prefix"),
    }
}

pub fn replay(query: &str, raw: bool, lines: Option<usize>) -> Result<()> {
    let env = Env::load()?;
    let path = find_log(&env.store.log_dir(), query)?;
    let text = std::fs::read_to_string(&path)?;
    let text = if raw {
        text
    } else {
        crate::commands::sessions::strip_ansi(&text)
    };
    let all: Vec<&str> = text.lines().collect();
    let start = lines.map(|n| all.len().saturating_sub(n)).unwrap_or(0);
    println!("{}", all[start..].join("\n"));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn search_matches_any_field_case_insensitively() {
        let v = json!({"id": "fix-1", "name": "fix", "agent": "claude", "prompt": "Fix the Login bug", "outcome": "merged"});
        assert!(matches(&v, "login"));
        assert!(matches(&v, "MERGED"));
        assert!(matches(&v, "claude"));
        assert!(!matches(&v, "nothing"));
    }

    #[test]
    fn log_lookup_by_prefix() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("fix-aaaa1111.log"), "x").unwrap();
        std::fs::write(d.path().join("fix-bbbb2222.log"), "y").unwrap();
        std::fs::write(d.path().join("other-cccc3333.log"), "z").unwrap();
        assert!(find_log(d.path(), "fix-aaaa1111").is_ok());
        assert!(find_log(d.path(), "other").is_ok());
        assert!(find_log(d.path(), "fix").is_err(), "ambiguous");
        assert!(find_log(d.path(), "nope").is_err());
    }
}
