//! stats, export, config, completions.

use crate::cli::{Cli, ConfigCmd};
use crate::config::{gmux_home, Config, SAMPLE_CONFIG};
use crate::hooks;
use crate::session::Env;
use crate::store::{Session, Status};
use crate::ui;
use crate::util::which;
use anyhow::{bail, Result};
use clap::CommandFactory;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::PathBuf;

#[derive(Debug, Default, PartialEq)]
pub struct Stats {
    pub active: BTreeMap<&'static str, usize>,
    pub outcomes: BTreeMap<String, usize>,
    pub agents: BTreeMap<String, usize>,
    pub avg_run_secs: Option<i64>,
}

fn agent_name(cmd: &str) -> String {
    cmd.split_whitespace()
        .next()
        .and_then(|w| w.rsplit('/').next())
        .unwrap_or("?")
        .to_string()
}

pub fn compute_stats(active: &[Session], history: &[Value]) -> Stats {
    let mut st = Stats::default();
    let mut durations: Vec<i64> = Vec::new();
    for s in active {
        *st.active.entry(s.status.label()).or_default() += 1;
        *st.agents.entry(agent_name(&s.agent)).or_default() += 1;
        if let Some(f) = s.finished_at {
            durations.push((f - s.created_at).num_seconds().max(0));
        }
    }
    for h in history {
        if let Some(o) = h["outcome"].as_str() {
            *st.outcomes.entry(o.to_string()).or_default() += 1;
        }
        if let Some(a) = h["agent"].as_str() {
            *st.agents.entry(agent_name(a)).or_default() += 1;
        }
        let parse = |k: &str| {
            h[k].as_str()
                .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
        };
        if let (Some(c), Some(f)) = (parse("created_at"), parse("finished_at")) {
            durations.push((f - c).num_seconds().max(0));
        }
    }
    if !durations.is_empty() {
        st.avg_run_secs = Some(durations.iter().sum::<i64>() / durations.len() as i64);
    }
    st
}

fn fmt_duration(secs: i64) -> String {
    match secs {
        0..=59 => format!("{secs}s"),
        60..=3599 => format!("{}m {}s", secs / 60, secs % 60),
        _ => format!("{}h {}m", secs / 3600, (secs % 3600) / 60),
    }
}

pub fn stats(json_out: bool) -> Result<()> {
    let env = Env::load()?;
    crate::session::refresh_liveness(&env)?;
    let st = compute_stats(&env.store.sessions()?, &env.store.history()?);
    if json_out {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "active": st.active,
                "outcomes": st.outcomes,
                "agents": st.agents,
                "avg_run_seconds": st.avg_run_secs,
            }))?
        );
        return Ok(());
    }
    let fmt_map = |m: &BTreeMap<String, usize>| {
        if m.is_empty() {
            "-".to_string()
        } else {
            m.iter()
                .map(|(k, v)| format!("{k} {v}"))
                .collect::<Vec<_>>()
                .join(", ")
        }
    };
    let active: BTreeMap<String, usize> =
        st.active.iter().map(|(k, v)| (k.to_string(), *v)).collect();
    println!("  {:<10} {}", "active", fmt_map(&active));
    println!("  {:<10} {}", "closed", fmt_map(&st.outcomes));
    println!("  {:<10} {}", "agents", fmt_map(&st.agents));
    println!(
        "  {:<10} {}",
        "avg run",
        st.avg_run_secs
            .map(fmt_duration)
            .unwrap_or_else(|| "-".into())
    );
    Ok(())
}

pub fn export(output: Option<PathBuf>) -> Result<()> {
    let env = Env::load()?;
    let doc = json!({
        "sessions": env.store.sessions()?,
        "history": env.store.history()?,
    });
    let text = serde_json::to_string_pretty(&doc)?;
    match output {
        Some(p) => {
            std::fs::write(&p, text + "\n")?;
            ui::ok(format!("wrote {}", p.display()));
        }
        None => println!("{text}"),
    }
    Ok(())
}

pub fn config(cmd: ConfigCmd) -> Result<()> {
    let cwd = std::env::current_dir()?;
    let root = crate::git::main_root(&cwd).ok();
    match cmd {
        ConfigCmd::Show => {
            let cfg = Config::load(root.as_deref(), &cwd)?;
            println!("{}", serde_json::to_string_pretty(&cfg)?);
            Ok(())
        }
        ConfigCmd::Path => {
            for p in Config::layer_paths(root.as_deref(), &cwd) {
                let mark = if p.exists() { "found  " } else { "absent " };
                println!("  {mark} {}", p.display());
            }
            Ok(())
        }
        ConfigCmd::Init { force } => {
            let path = gmux_home().join("config.json");
            if path.exists() && !force {
                bail!(
                    "{} already exists (use --force to overwrite)",
                    path.display()
                );
            }
            std::fs::create_dir_all(gmux_home())?;
            std::fs::write(&path, SAMPLE_CONFIG)?;
            ui::ok(format!("wrote {}", path.display()));
            Ok(())
        }
        ConfigCmd::Check => {
            let cfg = Config::load(root.as_deref(), &cwd)?;
            let mut problems = 0;
            for ev in hooks::unknown_events(&cfg) {
                ui::warn(format!(
                    "hook event '{ev}' is unknown (valid: {})",
                    hooks::EVENTS.join(", ")
                ));
                problems += 1;
            }
            for (name, cmd) in cfg
                .agents
                .iter()
                .chain(cfg.default_agent.iter().map(|a| (a, a)))
            {
                let first = cmd.split_whitespace().next().unwrap_or("");
                if !first.is_empty() && !first.contains(['=', '$']) && which(first).is_none() {
                    ui::warn(format!("agent '{name}': '{first}' is not on PATH"));
                    problems += 1;
                }
            }
            if cfg.resolve_agent(None).is_err() {
                // Not an error: `-A <agent>` works without any default.
                ui::tag(
                    "note",
                    "no default agent set; pass -A <agent> when launching",
                );
            }
            if problems == 0 {
                ui::ok("configuration is valid");
                Ok(())
            } else {
                bail!("{problems} problem(s) found")
            }
        }
    }
}

pub fn completions(shell: clap_complete::Shell) -> Result<()> {
    let mut cmd = Cli::command();
    clap_complete::generate(shell, &mut cmd, "gmux", &mut std::io::stdout());
    Ok(())
}

#[allow(dead_code)]
fn _status_is_used(_: Status) {}

pub fn prompts() -> Result<()> {
    let cwd = std::env::current_dir()?;
    let root = crate::git::main_root(&cwd).ok();
    let list = crate::prompts::list(root.as_deref());
    if list.is_empty() {
        println!("  No templates. Create .gmux/prompts/<name>.md using {{{{placeholders}}}}.");
        return Ok(());
    }
    for (name, path) in list {
        println!("  {name:<20} {}", path.display());
    }
    Ok(())
}

pub fn agents() -> Result<()> {
    let env = crate::session::Env::load()?;
    let mut rows: Vec<Vec<ui::Cell>> = Vec::new();
    let mut names: Vec<String> = crate::config::BUILTIN_AGENTS
        .iter()
        .map(|s| s.to_string())
        .collect();
    for k in env.cfg.agents.keys() {
        if !names.contains(k) {
            names.push(k.clone());
        }
    }
    for n in names {
        let cmd = env.cfg.resolve_agent(Some(&n))?;
        let prog = cmd.split_whitespace().next().unwrap_or("").to_string();
        let found = crate::util::which(&prog).is_some();
        rows.push(vec![
            ui::Cell::plain(n.clone()),
            if found {
                ui::Cell::colored("installed", ui::Color::Green)
            } else {
                ui::Cell::colored("not found", ui::Color::Yellow)
            },
            ui::Cell::plain(cmd),
            ui::Cell::plain(env.cfg.resume_command(&prog)),
        ]);
    }
    print!(
        "{}",
        ui::table(&["NAME", "STATE", "COMMAND", "RESUME"], &rows)
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::sample;

    #[test]
    fn stats_aggregate() {
        let mut a = sample("a-1", "a");
        a.status = Status::Done;
        a.agent = "/usr/bin/claude --x".into();
        let b = sample("b-1", "b");
        let hist = vec![
            json!({"outcome": "merged", "agent": "codex", "created_at": "2026-01-01T00:00:00Z", "finished_at": "2026-01-01T00:10:00Z"}),
            json!({"outcome": "discarded", "agent": "codex"}),
        ];
        let st = compute_stats(&[a, b], &hist);
        assert_eq!(st.active["done"], 1);
        assert_eq!(st.active["running"], 1);
        assert_eq!(st.outcomes["merged"], 1);
        assert_eq!(st.agents["codex"], 2);
        assert_eq!(st.agents["claude"], 1);
        assert_eq!(st.avg_run_secs, Some(600));
    }

    #[test]
    fn durations() {
        assert_eq!(fmt_duration(59), "59s");
        assert_eq!(fmt_duration(125), "2m 5s");
        assert_eq!(fmt_duration(7260), "2h 1m");
    }
}

pub fn prompts() -> Result<()> {
    let cwd = std::env::current_dir()?;
    let root = crate::git::main_root(&cwd).ok();
    let list = crate::prompts::list(root.as_deref());
    if list.is_empty() {
        println!("  No templates. Create .gmux/prompts/<name>.md using {{{{placeholders}}}}.");
        return Ok(());
    }
    for (name, path) in list {
        println!("  {name:<20} {}", path.display());
    }
    Ok(())
}

pub fn agents() -> Result<()> {
    let env = crate::session::Env::load()?;
    let mut rows: Vec<Vec<ui::Cell>> = Vec::new();
    let mut names: Vec<String> = crate::config::BUILTIN_AGENTS
        .iter()
        .map(|s| s.to_string())
        .collect();
    for k in env.cfg.agents.keys() {
        if !names.contains(k) {
            names.push(k.clone());
        }
    }
    for n in names {
        let cmd = env.cfg.resolve_agent(Some(&n))?;
        let prog = cmd.split_whitespace().next().unwrap_or("").to_string();
        let found = crate::util::which(&prog).is_some();
        rows.push(vec![
            ui::Cell::plain(n.clone()),
            if found {
                ui::Cell::colored("installed", ui::Color::Green)
            } else {
                ui::Cell::colored("not found", ui::Color::Yellow)
            },
            ui::Cell::plain(cmd),
            ui::Cell::plain(env.cfg.resume_command(&prog)),
        ]);
    }
    print!(
        "{}",
        ui::table(&["NAME", "STATE", "COMMAND", "RESUME"], &rows)
    );
    Ok(())
}
