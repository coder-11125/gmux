//! Multi-session orchestration: batch files, overlap detection, and
//! comparing / picking between agents that raced on the same task.

use crate::commands::launch::{finish_after_wait, read_prompt, resolve_needs};
use crate::git;
use crate::session::{self, Action, Env, FinishOpts, LaunchOpts};
use crate::store::{Session, Status};
use crate::ui::{self, Cell, Color};
use crate::util::{install_interrupt_handler, parse_duration};
use anyhow::{anyhow, bail, Context, Result};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

// ---------------------------------------------------------------------------
// Batch files
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum OneOrMany {
    One(String),
    Many(Vec<String>),
}

impl OneOrMany {
    fn into_vec(self) -> Vec<String> {
        match self {
            OneOrMany::One(s) => vec![s],
            OneOrMany::Many(v) => v,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default)]
pub struct TaskSpec {
    pub name: Option<String>,
    pub prompt: Option<String>,
    pub prompt_file: Option<String>,
    pub template: Option<String>,
    pub vars: BTreeMap<String, String>,
    pub agent: Option<OneOrMany>,
    pub agents: Option<usize>,
    pub panes: Option<bool>,
    pub needs: Vec<String>,
    pub then: Vec<String>,
    pub timeout: Option<String>,
    pub max_cost: Option<f64>,
    pub base: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
pub struct BatchFile {
    pub defaults: TaskSpec,
    #[serde(rename = "task")]
    pub tasks: Vec<TaskSpec>,
}

pub fn parse_batch(text: &str) -> Result<BatchFile> {
    toml::from_str(text).context("invalid batch file")
}

/// A task after defaults are applied and everything has been checked.
#[derive(Debug)]
pub struct Planned {
    pub name: String,
    pub prompt: String,
    pub agents: Vec<String>,
    pub count: usize,
    pub panes: bool,
    pub needs: Vec<String>,
    pub then: Vec<String>,
    pub timeout: Option<u64>,
    pub max_cost: Option<f64>,
    pub base: Option<String>,
}

/// Validate a batch and expand it into launch plans. Nothing is started.
pub fn plan_batch(b: BatchFile, dir: &Path, repo_root: Option<&Path>) -> Result<Vec<Planned>> {
    if b.tasks.is_empty() {
        bail!("the batch file has no [[task]] entries");
    }
    let mut seen: Vec<String> = Vec::new();
    let mut out = Vec::new();
    for (i, t) in b.tasks.iter().enumerate() {
        let name = t
            .name
            .clone()
            .ok_or_else(|| anyhow!("task #{} has no name", i + 1))?;
        crate::util::validate_name(&name)?;
        if seen.contains(&name) {
            bail!("task name '{name}' is used twice");
        }
        for n in &t.needs {
            if !seen.contains(n) {
                bail!("task '{name}' needs '{n}', which must be defined earlier in the file");
            }
        }
        let d = &b.defaults;
        let prompt = if let Some(tpl) = t.template.clone().or_else(|| d.template.clone()) {
            let mut vars = d.vars.clone();
            vars.extend(t.vars.clone());
            let body = crate::prompts::load(repo_root, &tpl)?;
            let mut p = crate::prompts::render(&body, &vars)?;
            if let Some(extra) = &t.prompt {
                p.push_str("\n\n");
                p.push_str(extra);
            }
            p
        } else if let Some(p) = &t.prompt {
            p.clone()
        } else if let Some(f) = &t.prompt_file {
            std::fs::read_to_string(dir.join(f))
                .with_context(|| format!("task '{name}': cannot read prompt_file {f}"))?
                .trim()
                .to_string()
        } else if let Some(p) = &d.prompt {
            p.clone()
        } else {
            bail!("task '{name}' has no prompt, prompt_file or template");
        };
        let agents = t
            .agent
            .clone()
            .or_else(|| d.agent.clone())
            .map(OneOrMany::into_vec)
            .unwrap_or_default();
        let count = t.agents.or(d.agents).unwrap_or_else(|| agents.len().max(1));
        let timeout = t
            .timeout
            .as_deref()
            .or(d.timeout.as_deref())
            .map(parse_duration)
            .transpose()?;
        let then = if t.then.is_empty() {
            d.then.clone()
        } else {
            t.then.clone()
        };
        out.push(Planned {
            name: name.clone(),
            prompt,
            agents,
            count,
            panes: t.panes.or(d.panes).unwrap_or(false),
            needs: t.needs.clone(),
            then,
            timeout,
            max_cost: t.max_cost.or(d.max_cost),
            base: t.base.clone().or_else(|| d.base.clone()),
        });
        seen.push(name);
    }
    Ok(out)
}

pub fn batch(
    file: PathBuf,
    wait: bool,
    auto_merge: bool,
    max_parallel: Option<usize>,
) -> Result<()> {
    let wait = wait || auto_merge;
    if wait {
        install_interrupt_handler();
    }
    let text = if file.as_os_str() == "-" {
        read_prompt(Some("-".into()), None)?
    } else {
        std::fs::read_to_string(&file).with_context(|| format!("cannot read {}", file.display()))?
    };
    let cwd = std::env::current_dir()?;
    let root = git::main_root(&cwd).ok();
    let dir = file.parent().map(Path::to_path_buf).unwrap_or(cwd.clone());
    let plan = plan_batch(parse_batch(&text)?, &dir, root.as_deref())?;
    let env = Env::load()?;

    let mut by_name: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut all_ids: Vec<String> = Vec::new();
    for t in &plan {
        let mut needs: Vec<String> = Vec::new();
        for n in &t.needs {
            needs.extend(by_name.get(n).cloned().unwrap_or_default());
        }
        let opts = LaunchOpts {
            name: t.name.clone(),
            prompt: t.prompt.clone(),
            agents: t.agents.clone(),
            count: t.count,
            panes: t.panes,
            base: t.base.clone(),
            no_provision: false,
            timeout: t.timeout,
            max_cost: t.max_cost,
            needs,
            then: t.then.clone(),
            max_parallel,
            sparse: Vec::new(),
            sandbox: None,
        };
        let sessions = session::launch(&env, &opts)
            .with_context(|| format!("task '{}' could not be launched", t.name))?;
        let ids: Vec<String> = sessions.iter().map(|s| s.id.clone()).collect();
        all_ids.extend(ids.clone());
        by_name.insert(t.name.clone(), ids);
    }
    ui::ok(format!(
        "launched {} session(s) from {} task(s)",
        all_ids.len(),
        plan.len()
    ));
    if !wait {
        println!("  hint     gmux list · gmux watch · gmux finish <task> --merge");
        return Ok(());
    }
    ui::tag("wait", "until every task finishes (Ctrl-C stops waiting)");
    if !session::wait_for(&env, &all_ids)? {
        ui::tag("detach", "stopped waiting; sessions keep running");
        return Ok(());
    }
    finish_after_wait(&env, &all_ids, auto_merge)
}

// ---------------------------------------------------------------------------
// Overlap
// ---------------------------------------------------------------------------

/// Files a session has touched relative to its base (committed, uncommitted, untracked).
pub fn changed_files(s: &Session) -> BTreeSet<String> {
    let mut set = BTreeSet::new();
    if !s.worktree.is_dir() {
        return set;
    }
    if let Some(t) = git::try_out(&s.worktree, &["diff", "--name-only", &s.base_commit]) {
        set.extend(t.lines().filter(|l| !l.is_empty()).map(str::to_string));
    }
    if let Some(t) = git::try_out(&s.worktree, &["ls-files", "--others", "--exclude-standard"]) {
        set.extend(t.lines().filter(|l| !l.is_empty()).map(str::to_string));
    }
    set
}

/// Files touched by more than one of `sessions`: file → session ids.
pub fn overlaps(sessions: &[Session]) -> BTreeMap<String, Vec<String>> {
    let mut by_file: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for s in sessions {
        for f in changed_files(s) {
            by_file.entry(f).or_default().push(s.id.clone());
        }
    }
    by_file.retain(|_, v| v.len() > 1);
    by_file
}

pub fn overlap(json: bool) -> Result<()> {
    let env = Env::load()?;
    session::refresh_liveness(&env)?;
    let live: Vec<Session> = env
        .store
        .sessions()?
        .into_iter()
        .filter(|s| s.status != Status::Queued)
        .collect();
    // Only sessions in the same repo can conflict with each other.
    let mut repos: BTreeSet<PathBuf> = BTreeSet::new();
    for s in &live {
        repos.insert(s.repo_root.clone());
    }
    let mut result: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for r in repos {
        let group: Vec<Session> = live.iter().filter(|s| s.repo_root == r).cloned().collect();
        result.extend(overlaps(&group));
    }
    if json {
        println!("{}", serde_json::to_string_pretty(&result)?);
        return Ok(());
    }
    if result.is_empty() {
        ui::ok("no file is being edited by more than one session");
        return Ok(());
    }
    for (file, ids) in &result {
        println!("  {}  {}", ui::paint(Color::Yellow, file), ids.join(", "));
    }
    bail!(
        "{} file(s) are edited by several sessions; expect merge conflicts",
        result.len()
    )
}

// ---------------------------------------------------------------------------
// compare / pick
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DiffStat {
    pub files: usize,
    pub insertions: usize,
    pub deletions: usize,
}

/// Parse `git diff --shortstat` output.
pub fn parse_shortstat(text: &str) -> DiffStat {
    let mut st = DiffStat::default();
    for part in text.split(',') {
        let part = part.trim();
        let n: usize = part
            .split_whitespace()
            .next()
            .and_then(|x| x.parse().ok())
            .unwrap_or(0);
        if part.contains("file") {
            st.files = n;
        } else if part.contains("insertion") {
            st.insertions = n;
        } else if part.contains("deletion") {
            st.deletions = n;
        }
    }
    st
}

pub fn diff_stat(s: &Session) -> DiffStat {
    if !s.worktree.is_dir() {
        return DiffStat::default();
    }
    // Make new files visible to the diff without staging their content.
    let _ = git::raw(&s.worktree, &["add", "-N", "."]);
    git::try_out(&s.worktree, &["diff", "--shortstat", &s.base_commit])
        .map(|t| parse_shortstat(&t))
        .unwrap_or_default()
}

fn group_of(env: &Env, query: &str) -> Result<Vec<Session>> {
    session::refresh_liveness(env)?;
    let g = env.store.resolve_group(query)?;
    if g.len() < 2 {
        bail!("'{query}' is a single session; compare/pick need several (launch with -a N or -A x -A y)");
    }
    Ok(g)
}

pub fn compare(query: &str, run_verify: bool) -> Result<()> {
    let env = Env::load()?;
    let group = group_of(&env, query)?;
    let mut rows: Vec<Vec<Cell>> = Vec::new();
    for s in &group {
        let sum = session::summarize(s);
        let st = diff_stat(s);
        let cfg = env.cfg_for(s);
        let verified = if run_verify && !cfg.verify.is_empty() && s.status != Status::Running {
            let ok = crate::verify::run(&cfg, s)?.ok;
            env.store.update(&s.id, |r| r.verified = Some(ok))?;
            Some(ok)
        } else {
            s.verified
        };
        rows.push(vec![
            Cell::plain(s.id.clone()),
            Cell::colored(
                s.status.label(),
                crate::commands::sessions::status_color(s.status),
            ),
            Cell::plain(crate::commands::sessions::agent_label(&s.agent)),
            Cell::plain(sum.commits.to_string()),
            Cell::plain(st.files.to_string()),
            Cell::plain(format!("+{} -{}", st.insertions, st.deletions)),
            match verified {
                Some(true) => Cell::colored("pass", Color::Green),
                Some(false) => Cell::colored("FAIL", Color::Red),
                None => Cell::plain("-"),
            },
            Cell::plain(s.cost_usd.map(|c| format!("${c:.2}")).unwrap_or("-".into())),
            Cell::plain(match (s.started_at, s.finished_at) {
                (Some(a), Some(b)) => {
                    crate::commands::misc::fmt_duration((b - a).num_seconds().max(0))
                }
                _ => "-".into(),
            }),
        ]);
    }
    print!(
        "{}",
        ui::table(
            &["ID", "STATUS", "AGENT", "COMMITS", "FILES", "LINES", "VERIFY", "COST", "TIME"],
            &rows
        )
    );
    println!(
        "\n  pick one: gmux pick {query} <id>   (or --best to take the first that passes verify)"
    );
    Ok(())
}

/// Choose the winner: sessions that finished, ranked by passing verify then smallest diff.
pub fn rank_best(cands: &[(Session, Option<bool>, DiffStat)]) -> Option<String> {
    let mut v: Vec<&(Session, Option<bool>, DiffStat)> = cands
        .iter()
        .filter(|(s, ok, _)| s.status == Status::Done && *ok == Some(true))
        .collect();
    v.sort_by_key(|(s, _, d)| (d.insertions + d.deletions, s.id.clone()));
    v.first().map(|(s, _, _)| s.id.clone())
}

pub fn pick(
    query: &str,
    chosen: Option<&str>,
    best: bool,
    yes: bool,
    no_verify: bool,
) -> Result<()> {
    let env = Env::load()?;
    let group = group_of(&env, query)?;
    let winner: Session = match (chosen, best) {
        (Some(id), _) => group
            .iter()
            .find(|s| s.id == id || s.id.starts_with(id))
            .cloned()
            .ok_or_else(|| anyhow!("'{id}' is not part of '{query}'"))?,
        (None, true) => {
            let cfg = env.cfg_for(&group[0]);
            if cfg.verify.is_empty() {
                bail!("--best ranks by the verify gate, but no \"verify\" commands are configured; choose an id instead");
            }
            let mut cands = Vec::new();
            for s in &group {
                let ok = if s.status == Status::Done {
                    Some(crate::verify::run(&cfg, s)?.ok)
                } else {
                    None
                };
                cands.push((s.clone(), ok, diff_stat(s)));
            }
            let id = rank_best(&cands).ok_or_else(|| {
                anyhow!("no finished session passes verification; nothing to pick")
            })?;
            group
                .iter()
                .find(|s| s.id == id)
                .cloned()
                .expect("winner is in the group")
        }
        (None, false) => {
            if !ui::is_interactive() {
                bail!("say which to keep: gmux pick {query} <id> (or --best)");
            }
            for (i, s) in group.iter().enumerate() {
                println!("  [{}] {}  ({})", i + 1, s.id, s.status.label());
            }
            let ans = ui::prompt("  which one wins? number: ")?;
            let n: usize = ans.trim().parse().unwrap_or(0);
            group
                .get(n.wrapping_sub(1))
                .cloned()
                .ok_or_else(|| anyhow!("no such choice"))?
        }
    };
    let losers: Vec<Session> = group
        .iter()
        .filter(|s| s.id != winner.id)
        .cloned()
        .collect();
    ui::tag(
        "pick",
        format!(
            "{} wins; {} other(s) will be discarded",
            winner.id,
            losers.len()
        ),
    );
    if !ui::confirm(
        &format!(
            "Merge {} and discard {} other session(s)?",
            winner.id,
            losers.len()
        ),
        false,
        yes,
    )? {
        bail!("cancelled; nothing changed");
    }
    let merge = FinishOpts {
        action: Action::Merge,
        verify: !no_verify,
        yes: true,
        ..FinishOpts::default()
    };
    session::finish(&env, &winner, &merge)?;
    let discard = FinishOpts {
        action: Action::Discard,
        force: true,
        yes: true,
        ..FinishOpts::default()
    };
    for l in &losers {
        session::finish(&env, l, &discard)?;
    }
    let _ = resolve_needs;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::sample;

    #[test]
    fn shortstat_parsing() {
        assert_eq!(
            parse_shortstat(" 3 files changed, 10 insertions(+), 2 deletions(-)"),
            DiffStat {
                files: 3,
                insertions: 10,
                deletions: 2
            }
        );
        assert_eq!(
            parse_shortstat(" 1 file changed, 1 insertion(+)"),
            DiffStat {
                files: 1,
                insertions: 1,
                deletions: 0
            }
        );
        assert_eq!(parse_shortstat(""), DiffStat::default());
    }

    #[test]
    fn batch_planning_validates() {
        let ok = parse_batch(
            r#"
            [defaults]
            agent = "claude"
            timeout = "10m"
            [[task]]
            name = "a"
            prompt = "do a"
            [[task]]
            name = "b"
            prompt = "do b"
            needs = ["a"]
            agent = ["claude", "codex"]
            "#,
        )
        .unwrap();
        let plan = plan_batch(ok, Path::new("."), None).unwrap();
        assert_eq!(plan.len(), 2);
        assert_eq!(plan[0].agents, vec!["claude"]);
        assert_eq!(plan[0].timeout, Some(600));
        assert_eq!(plan[1].count, 2, "one instance per listed agent");

        let bad_order = parse_batch(
            "[[task]]\nname='a'\nprompt='x'\nneeds=['b']\n[[task]]\nname='b'\nprompt='y'",
        )
        .unwrap();
        assert!(plan_batch(bad_order, Path::new("."), None).is_err());
        let dup =
            parse_batch("[[task]]\nname='a'\nprompt='x'\n[[task]]\nname='a'\nprompt='y'").unwrap();
        assert!(plan_batch(dup, Path::new("."), None).is_err());
        let noprompt = parse_batch("[[task]]\nname='a'").unwrap();
        assert!(plan_batch(noprompt, Path::new("."), None).is_err());
        assert!(plan_batch(BatchFile::default(), Path::new("."), None).is_err());
    }

    #[test]
    fn best_prefers_verified_then_smallest() {
        let mut a = sample("a-1", "a");
        let mut b = sample("a-2", "a");
        let mut c = sample("a-3", "a");
        for s in [&mut a, &mut b, &mut c] {
            s.status = Status::Done;
        }
        let big = DiffStat {
            files: 5,
            insertions: 100,
            deletions: 0,
        };
        let small = DiffStat {
            files: 1,
            insertions: 3,
            deletions: 0,
        };
        let cands = vec![
            (a, Some(true), big),
            (b, Some(true), small.clone()),
            (c, Some(false), DiffStat::default()),
        ];
        assert_eq!(rank_best(&cands).as_deref(), Some("a-2"));
        let none = vec![(sample("z", "z"), Some(false), small)];
        assert_eq!(rank_best(&none), None);
    }
}
