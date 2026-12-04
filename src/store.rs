//! Persistent session state.
//!
//! State lives in `<gmux home>/sessions.json`. Every read-modify-write happens
//! under an exclusive `flock` on a sibling lock file. The kernel releases the
//! lock when the process dies, so a crashed gmux can never leave a stale lock
//! behind (the old PID-file scheme could). Writes go to a temp file that is
//! fsynced and renamed into place, so readers never see a torn file.

use crate::config::gmux_home;
use crate::ui;
use anyhow::{anyhow, bail, Context, Result};
use chrono::{DateTime, Utc};
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::PathBuf;

pub const STATE_VERSION: u32 = 2;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    /// The agent process is still running.
    Running,
    /// The agent exited with status 0.
    Done,
    /// The agent exited non-zero.
    Failed,
    /// The tmux pane vanished before the agent reported an exit.
    Lost,
    /// Created (worktree exists) but the agent has not started yet: waiting
    /// for a free slot (`max_parallel`) or for the sessions it `needs`.
    Queued,
}

impl Status {
    pub fn label(self) -> &'static str {
        match self {
            Status::Running => "running",
            Status::Done => "done",
            Status::Failed => "failed",
            Status::Lost => "lost",
            Status::Queued => "queued",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Session {
    /// Unique id, e.g. `fix-auth-a1b2c3d4`. Also the suffix of branch/worktree.
    pub id: String,
    /// User-chosen name; several sessions (`-a N`) share one name.
    pub name: String,
    pub branch: String,
    pub base_branch: String,
    pub base_commit: String,
    pub repo_root: PathBuf,
    pub worktree: PathBuf,
    pub tmux_session: String,
    pub window_id: String,
    pub pane_id: String,
    pub agent: String,
    pub prompt: String,
    pub status: Status,
    pub exit_code: Option<i32>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub finished_at: Option<DateTime<Utc>>,
    /// When the agent process was actually started (differs from `created_at` when queued).
    #[serde(default)]
    pub started_at: Option<DateTime<Utc>>,
    /// The agent looks like it is waiting for the human (prompt or idle).
    #[serde(default)]
    pub waiting: bool,
    /// Hash of the last pane capture, for idle detection.
    #[serde(default)]
    pub last_hash: u64,
    #[serde(default)]
    pub last_activity: Option<DateTime<Utc>>,
    #[serde(default)]
    pub cost_usd: Option<f64>,
    #[serde(default)]
    pub timeout_secs: Option<u64>,
    #[serde(default)]
    pub max_cost: Option<f64>,
    /// Result of the last `verify` run.
    #[serde(default)]
    pub verified: Option<bool>,
    /// Session ids that must be `done` before this one starts.
    #[serde(default)]
    pub needs: Vec<String>,
    /// Agent commands to run in the same worktree after this one succeeds.
    #[serde(default)]
    pub then: Vec<String>,
    /// Pipeline stage that is currently running (0 = the first agent).
    #[serde(default)]
    pub stage: usize,
    /// Dev-server port reserved for this session.
    #[serde(default)]
    pub port: Option<u16>,
    /// Use the sandbox profile when starting the agent.
    #[serde(default)]
    pub sandbox: bool,
    /// Why the session ended abnormally ("timeout", "budget").
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub last_checkpoint: Option<DateTime<Utc>>,
    /// Concurrency cap this session was launched under.
    #[serde(default)]
    pub max_parallel: Option<usize>,
    /// Group label shared by best-of-N launches.
    #[serde(default)]
    pub group: Option<String>,
}

impl Default for Session {
    fn default() -> Self {
        let now = Utc::now();
        Session {
            id: String::new(),
            name: String::new(),
            branch: String::new(),
            base_branch: String::new(),
            base_commit: String::new(),
            repo_root: PathBuf::new(),
            worktree: PathBuf::new(),
            tmux_session: String::new(),
            window_id: String::new(),
            pane_id: String::new(),
            agent: String::new(),
            prompt: String::new(),
            status: Status::Running,
            exit_code: None,
            created_at: now,
            updated_at: now,
            finished_at: None,
            started_at: None,
            waiting: false,
            last_hash: 0,
            last_activity: None,
            cost_usd: None,
            timeout_secs: None,
            max_cost: None,
            verified: None,
            needs: Vec::new(),
            then: Vec::new(),
            stage: 0,
            port: None,
            sandbox: false,
            reason: None,
            last_checkpoint: None,
            max_parallel: None,
            group: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct State {
    #[serde(default)]
    pub version: u32,
    #[serde(default)]
    pub sessions: Vec<Session>,
}

pub struct Store {
    dir: PathBuf,
}

impl Store {
    pub fn open() -> Result<Store> {
        Self::at(gmux_home())
    }

    pub fn at(dir: PathBuf) -> Result<Store> {
        std::fs::create_dir_all(&dir)
            .with_context(|| format!("cannot create state directory {}", dir.display()))?;
        Ok(Store { dir })
    }

    pub fn dir(&self) -> &PathBuf {
        &self.dir
    }

    fn state_path(&self) -> PathBuf {
        self.dir.join("sessions.json")
    }

    fn lock(&self, exclusive: bool) -> Result<File> {
        let f = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .read(true)
            .open(self.dir.join("sessions.lock"))
            .context("cannot open state lock file")?;
        // Explicit trait calls: newer std has inherent `File::lock_shared`
        // that would otherwise shadow fs2 and raise the minimum Rust version.
        if exclusive {
            FileExt::lock_exclusive(&f)
        } else {
            FileExt::lock_shared(&f)
        }
        .context("cannot lock state file")?;
        Ok(f)
    }

    /// Read state. A file that does not parse (for example one written by the
    /// pre-Rust version of gmux) is moved aside and replaced by empty state —
    /// never deleted.
    fn read_unlocked(&self) -> Result<State> {
        let path = self.state_path();
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(State::default()),
            Err(e) => return Err(e).with_context(|| format!("cannot read {}", path.display())),
        };
        if text.trim().is_empty() {
            return Ok(State::default());
        }
        match serde_json::from_str::<State>(&text) {
            Ok(s) if s.version == STATE_VERSION => Ok(s),
            _ => {
                let backup = self.dir.join(format!(
                    "sessions.json.bak-{}",
                    Utc::now().format("%Y%m%d%H%M%S")
                ));
                std::fs::rename(&path, &backup)
                    .with_context(|| format!("cannot move aside {}", path.display()))?;
                ui::warn(format!(
                    "{} was not in the current format; moved to {}",
                    path.display(),
                    backup.display()
                ));
                Ok(State::default())
            }
        }
    }

    fn write_unlocked(&self, state: &State) -> Result<()> {
        let path = self.state_path();
        let tmp = self
            .dir
            .join(format!("sessions.json.tmp.{}", std::process::id()));
        let mut data = serde_json::to_vec_pretty(state)?;
        data.push(b'\n');
        {
            let mut f =
                File::create(&tmp).with_context(|| format!("cannot write {}", tmp.display()))?;
            f.write_all(&data)?;
            f.sync_all()?;
        }
        std::fs::rename(&tmp, &path).with_context(|| format!("cannot replace {}", path.display()))
    }

    pub fn load(&self) -> Result<State> {
        let _g = self.lock(false)?;
        self.read_unlocked()
    }

    pub fn sessions(&self) -> Result<Vec<Session>> {
        Ok(self.load()?.sessions)
    }

    /// Run `f` with the state under an exclusive lock and persist the result.
    pub fn modify<T>(&self, f: impl FnOnce(&mut State) -> Result<T>) -> Result<T> {
        let _g = self.lock(true)?;
        let mut state = self.read_unlocked()?;
        state.version = STATE_VERSION;
        let out = f(&mut state)?;
        self.write_unlocked(&state)?;
        Ok(out)
    }

    pub fn insert(&self, s: Session) -> Result<()> {
        self.modify(|st| {
            if st.sessions.iter().any(|x| x.id == s.id) {
                bail!("session '{}' already exists", s.id);
            }
            st.sessions.push(s);
            Ok(())
        })
    }

    /// Apply `f` to the session `id`; errors if it does not exist.
    pub fn update(&self, id: &str, f: impl FnOnce(&mut Session)) -> Result<Session> {
        self.modify(|st| {
            let s = st
                .sessions
                .iter_mut()
                .find(|s| s.id == id)
                .ok_or_else(|| anyhow!("no such session '{id}'"))?;
            f(s);
            s.updated_at = Utc::now();
            Ok(s.clone())
        })
    }

    pub fn remove(&self, id: &str) -> Result<Option<Session>> {
        self.modify(|st| {
            let pos = st.sessions.iter().position(|s| s.id == id);
            Ok(pos.map(|i| st.sessions.remove(i)))
        })
    }

    pub fn get(&self, id: &str) -> Result<Option<Session>> {
        Ok(self.sessions()?.into_iter().find(|s| s.id == id))
    }

    /// Resolve a user query to exactly one session: exact id, then unique name,
    /// then unique id prefix.
    pub fn resolve(&self, query: &str) -> Result<Session> {
        let all = self.sessions()?;
        pick_one(&all, query)
    }

    /// Resolve a query to every matching session (exact id, or a shared name).
    pub fn resolve_group(&self, query: &str) -> Result<Vec<Session>> {
        let all = self.sessions()?;
        pick_group(&all, query)
    }

    pub fn log_dir(&self) -> PathBuf {
        self.dir.join("logs")
    }

    /// Append a finished session to `history.jsonl` (used by `gmux stats`).
    pub fn append_history(&self, s: &Session, outcome: &str) -> Result<()> {
        let mut rec = serde_json::to_value(s)?;
        rec["outcome"] = outcome.into();
        rec["closed_at"] = Utc::now().to_rfc3339().into();
        let _g = self.lock(true)?;
        let mut f = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.dir.join("history.jsonl"))?;
        writeln!(f, "{}", serde_json::to_string(&rec)?)?;
        Ok(())
    }

    pub fn history(&self) -> Result<Vec<serde_json::Value>> {
        let _g = self.lock(false)?;
        let text = match std::fs::read_to_string(self.dir.join("history.jsonl")) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e.into()),
        };
        Ok(text
            .lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect())
    }
}

pub fn pick_one(all: &[Session], query: &str) -> Result<Session> {
    if let Some(s) = all.iter().find(|s| s.id == query) {
        return Ok(s.clone());
    }
    let by_name: Vec<&Session> = all.iter().filter(|s| s.name == query).collect();
    if by_name.len() == 1 {
        return Ok(by_name[0].clone());
    }
    if by_name.len() > 1 {
        bail!(
            "'{query}' matches {} sessions ({}); use a full id",
            by_name.len(),
            by_name
                .iter()
                .map(|s| s.id.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    let by_prefix: Vec<&Session> = all.iter().filter(|s| s.id.starts_with(query)).collect();
    match by_prefix.len() {
        0 => bail!("no session matches '{query}' (try `gmux list`)"),
        1 => Ok(by_prefix[0].clone()),
        n => bail!(
            "'{query}' is ambiguous ({n} matches: {})",
            by_prefix
                .iter()
                .map(|s| s.id.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

pub fn pick_group(all: &[Session], query: &str) -> Result<Vec<Session>> {
    if let Some(s) = all.iter().find(|s| s.id == query) {
        return Ok(vec![s.clone()]);
    }
    let by_name: Vec<Session> = all.iter().filter(|s| s.name == query).cloned().collect();
    if !by_name.is_empty() {
        return Ok(by_name);
    }
    pick_one(all, query).map(|s| vec![s])
}

#[cfg(test)]
pub fn sample(id: &str, name: &str) -> Session {
    Session {
        id: id.into(),
        name: name.into(),
        branch: format!("gmux-{id}"),
        base_branch: "main".into(),
        base_commit: "0".repeat(40),
        repo_root: "/repo".into(),
        worktree: format!("/wt/gmux-{id}").into(),
        tmux_session: "gmux".into(),
        window_id: "@1".into(),
        pane_id: "%1".into(),
        agent: "echo".into(),
        prompt: "p".into(),
        ..Session::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (tempfile::TempDir, Store) {
        let d = tempfile::tempdir().unwrap();
        let s = Store::at(d.path().to_path_buf()).unwrap();
        (d, s)
    }

    #[test]
    fn insert_get_update_remove() {
        let (_d, s) = store();
        s.insert(sample("a-1", "a")).unwrap();
        assert!(
            s.insert(sample("a-1", "a")).is_err(),
            "duplicate ids rejected"
        );
        assert_eq!(s.get("a-1").unwrap().unwrap().status, Status::Running);
        let u = s
            .update("a-1", |x| {
                x.status = Status::Done;
                x.exit_code = Some(0);
            })
            .unwrap();
        assert_eq!(u.status, Status::Done);
        assert!(s.update("nope", |_| {}).is_err());
        assert!(s.remove("a-1").unwrap().is_some());
        assert!(s.remove("a-1").unwrap().is_none());
    }

    #[test]
    fn resolve_rules() {
        let all = vec![
            sample("fix-aaaa1111", "fix"),
            sample("fix-bbbb2222", "fix"),
            sample("solo-cccc3333", "solo"),
        ];
        assert_eq!(pick_one(&all, "solo").unwrap().id, "solo-cccc3333");
        assert_eq!(pick_one(&all, "solo-cc").unwrap().id, "solo-cccc3333");
        assert_eq!(pick_one(&all, "fix-aaaa1111").unwrap().id, "fix-aaaa1111");
        assert!(
            pick_one(&all, "fix").is_err(),
            "shared name is ambiguous for single-target commands"
        );
        assert!(pick_one(&all, "zzz").is_err());
        assert_eq!(pick_group(&all, "fix").unwrap().len(), 2);
        assert_eq!(pick_group(&all, "fix-aaaa1111").unwrap().len(), 1);
    }

    #[test]
    fn legacy_file_is_moved_aside_not_deleted() {
        let (d, s) = store();
        std::fs::write(
            d.path().join("sessions.json"),
            r#"{"sessions": {"old": {"x": 1}}}"#,
        )
        .unwrap();
        assert!(s.sessions().unwrap().is_empty());
        let backups: Vec<_> = std::fs::read_dir(d.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with("sessions.json.bak-")
            })
            .collect();
        assert_eq!(backups.len(), 1);
        assert!(std::fs::read_to_string(backups[0].path())
            .unwrap()
            .contains("old"));
    }

    #[test]
    fn concurrent_writers_do_not_lose_updates() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().to_path_buf();
        let handles: Vec<_> = (0..8)
            .map(|i| {
                let p = path.clone();
                std::thread::spawn(move || {
                    let s = Store::at(p).unwrap();
                    for j in 0..10 {
                        s.insert(sample(&format!("t{i}-{j}"), "t")).unwrap();
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        let s = Store::at(path).unwrap();
        assert_eq!(s.sessions().unwrap().len(), 80);
    }

    #[test]
    fn history_roundtrip() {
        let (_d, s) = store();
        s.append_history(&sample("h-1", "h"), "merged").unwrap();
        let h = s.history().unwrap();
        assert_eq!(h.len(), 1);
        assert_eq!(h[0]["outcome"], "merged");
    }
}
