//! `gmux <session> <prompt>`: create worktrees, start agents, optionally wait.

use crate::cli::LaunchArgs;
use crate::session::{self, Action, Env, FinishOpts, LaunchOpts};
use crate::store::Status;
use crate::ui;
use crate::util::{install_interrupt_handler, INTERRUPTED};
use anyhow::{anyhow, bail, Context, Result};
use std::io::Read;
use std::sync::atomic::Ordering;

pub fn read_prompt(prompt: Option<String>, file: Option<std::path::PathBuf>) -> Result<String> {
    match (prompt, file) {
        (Some(p), _) if p == "-" => {
            let mut s = String::new();
            std::io::stdin()
                .read_to_string(&mut s)
                .context("cannot read prompt from stdin")?;
            Ok(s.trim().to_string())
        }
        (Some(p), _) => Ok(p),
        (None, Some(f)) => Ok(std::fs::read_to_string(&f)
            .with_context(|| format!("cannot read prompt file {}", f.display()))?
            .trim()
            .to_string()),
        (None, None) => bail!("missing prompt: gmux <session> <prompt> (or --prompt-file <file>)"),
    }
}

/// Turn `--needs` names/ids into concrete session ids (all instances of a name).
pub fn resolve_needs(env: &Env, needs: &[String]) -> Result<Vec<String>> {
    let mut ids: Vec<String> = Vec::new();
    for n in needs {
        for s in env.store.resolve_group(n)? {
            if !ids.contains(&s.id) {
                ids.push(s.id);
            }
        }
    }
    Ok(ids)
}

pub fn run(a: LaunchArgs) -> Result<()> {
    let name = a
        .session
        .clone()
        .ok_or_else(|| anyhow!("missing session name"))?;
    let prompt = match &a.template {
        Some(t) => {
            let cwd = std::env::current_dir()?;
            let root = crate::git::main_root(&cwd).ok();
            let body = crate::prompts::load(root.as_deref(), t)?;
            let vars = crate::prompts::parse_vars(&a.vars)?;
            let mut p = crate::prompts::render(&body, &vars)?;
            if a.prompt.is_some() || a.prompt_file.is_some() {
                let extra = read_prompt(a.prompt.clone(), a.prompt_file.clone())?;
                p.push_str("\n\n");
                p.push_str(&extra);
            }
            p
        }
        None => read_prompt(a.prompt.clone(), a.prompt_file.clone())?,
    };
    let wait = a.wait || a.auto_merge;
    if wait {
        install_interrupt_handler();
    }
    let env = Env::load()?;
    let opts = LaunchOpts {
        name: name.clone(),
        prompt,
        agents: a.agent.clone(),
        count: a.agents.unwrap_or_else(|| a.agent.len().max(1)),
        panes: a.panes,
        base: a.base.clone(),
        no_provision: a.no_provision,
        timeout: a
            .timeout
            .as_deref()
            .map(crate::util::parse_duration)
            .transpose()?,
        max_cost: a.max_cost,
        needs: resolve_needs(&env, &a.needs)?,
        then: a.then.clone(),
        max_parallel: a.max_parallel,
        sparse: a.sparse.clone(),
        sandbox: if a.sandbox {
            Some(true)
        } else if a.no_sandbox {
            Some(false)
        } else {
            None
        },
    };
    let sessions = session::launch(&env, &opts)?;
    ui::ok(format!(
        "launched {} agent(s) — attach with: gmux attach {name}",
        sessions.len()
    ));
    if !wait {
        println!("  hint     gmux list · gmux diff {name} · gmux finish {name} --merge");
        return Ok(());
    }

    let ids: Vec<String> = sessions.iter().map(|s| s.id.clone()).collect();
    ui::tag(
        "wait",
        "until every agent exits (Ctrl-C stops waiting; agents keep running)",
    );
    if !session::wait_for(&env, &ids)? {
        println!();
        ui::tag(
            "detach",
            format!("stopped waiting; agents are still running. Later: gmux finish {name}"),
        );
        return Ok(());
    }

    finish_after_wait(&env, &ids, a.auto_merge)
}

/// After agents have exited: auto-merge the clean ones, or ask/keep.
pub fn finish_after_wait(env: &Env, ids: &[String], auto_merge: bool) -> Result<()> {
    let mut failures = 0;
    for id in ids {
        if INTERRUPTED.load(Ordering::SeqCst) {
            break;
        }
        let Some(s) = env.store.get(id)? else {
            continue;
        };
        let action = if auto_merge {
            if s.status == Status::Done {
                Action::Merge
            } else {
                ui::warn(format!(
                    "{id} did not finish cleanly ({}); not auto-merging",
                    s.status.label()
                ));
                Action::Keep
            }
        } else if ui::is_interactive() {
            Action::Ask
        } else {
            Action::Keep
        };
        let fo = FinishOpts {
            action,
            ..FinishOpts::default()
        };
        if let Err(e) = session::finish(env, &s, &fo) {
            ui::error(format!("{e:#}"));
            failures += 1;
        }
    }
    if failures > 0 {
        bail!("{failures} session(s) could not be finished; they were left in place");
    }
    Ok(())
}
