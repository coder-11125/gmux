//! End-to-end tests: the real `gmux` binary against real git repositories and a
//! private tmux server (`tmux -L <unique socket>`), so a developer's own tmux
//! is never touched.

use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

static COUNTER: AtomicU32 = AtomicU32::new(0);

const SCRIPTS: &[(&str, &str)] = &[
    ("ok.sh", "#!/bin/sh\nprintf '%s' \"$1\" > agent-output.txt\ngit add -A && git commit -qm 'agent work'\n"),
    ("dirty.sh", "#!/bin/sh\nprintf '%s' \"$1\" > agent-output.txt\n"),
    ("fail.sh", "#!/bin/sh\necho partial > partial.txt\nexit 3\n"),
    ("sleep.sh", "#!/bin/sh\necho \"agent-started $1\"\nsleep 300\n"),
    ("conflict.sh", "#!/bin/sh\necho agent-version > file.txt\ngit add -A && git commit -qm 'agent edit'\n"),
    ("two.sh", "#!/bin/sh\necho 1 > a.txt; git add -A; git commit -qm one\necho 2 > b.txt; git add -A; git commit -qm two\n"),
    ("both.sh", "#!/bin/sh\necho c > committed.txt; git add -A; git commit -qm c\necho u >> file.txt\n"),
    ("needscopy.sh", "#!/bin/sh\ncp agent-output.txt copied.txt\ngit add -A && git commit -qm copied\n"),
    ("leak.sh", "#!/bin/sh\necho 'key = \"AKIAIOSFODNN7EXAMPLE\"' > cfg.txt\ngit add -A && git commit -qm leak\n"),
    ("port.sh", "#!/bin/sh\nprintf '%s' \"$GMUX_PORT\" > port.txt\n"),
    ("escape.sh", "#!/bin/sh\necho inside > inside.txt\necho hacked > \"$1\"\n"),
    ("fixer.sh", "#!/bin/sh\nprintf GOOD > agent-output.txt\ngit add -A && git commit -qm fixed\n"),
    ("ask.sh", "#!/bin/sh\necho 'Do you want to proceed? (y/n)'\nsleep 300\n"),
    ("costly.sh", "#!/bin/sh\necho 'Total cost: $9.99'\nsleep 300\n"),
    ("echoer.sh", "#!/bin/sh\nwhile read l; do echo \"got:$l\"; done\n"),
];

/// Agent scripts are created once per test run and executed once up front.
/// (Some macOS versions take ~3s to run a freshly written script the first
/// time; doing it once, in parallel, keeps the suite fast and deterministic.)
fn script_dir() -> &'static Path {
    use std::os::unix::fs::PermissionsExt;
    static DIR: std::sync::OnceLock<(tempfile::TempDir, PathBuf)> = std::sync::OnceLock::new();
    &DIR.get_or_init(|| {
        let td = tempfile::tempdir().unwrap();
        let dir = std::fs::canonicalize(td.path()).unwrap();
        for (name, body) in SCRIPTS {
            let p = dir.join(name);
            std::fs::write(&p, body).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let warm: Vec<_> = SCRIPTS
            .iter()
            .map(|(name, _)| {
                let p = dir.join(name);
                std::thread::spawn(move || {
                    // Run in a throwaway dir with stdin closed; output is irrelevant.
                    let scratch = tempfile::tempdir().unwrap();
                    Command::new(&p)
                        .arg("warm")
                        .current_dir(scratch.path())
                        .stdin(std::process::Stdio::null())
                        .output_with_timeout();
                })
            })
            .collect();
        for h in warm {
            let _ = h.join();
        }
        (td, dir)
    })
    .1
}

trait OutputWithTimeout {
    fn output_with_timeout(&mut self);
}
impl OutputWithTimeout for Command {
    /// Spawn, wait up to 2s (long-running scripts like sleep.sh are killed).
    fn output_with_timeout(&mut self) {
        let mut child = match self
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
        {
            Ok(c) => c,
            Err(_) => return,
        };
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(2) {
            if let Ok(Some(_)) = child.try_wait() {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = child.kill();
        let _ = child.wait();
    }
}

struct Fx {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    repo: PathBuf,
    home: PathBuf,
    socket: String,
}

fn sh(dir: &Path, script: &str) {
    let ok = Command::new("sh")
        .current_dir(dir)
        .args(["-c", script])
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@t")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@t")
        .status()
        .unwrap()
        .success();
    assert!(ok, "script failed: {script}");
}

impl Fx {
    fn new() -> Fx {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let repo = root.join("proj");
        let home = root.join("home");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        let socket = format!(
            "gmuxtest-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::SeqCst)
        );
        sh(
            &repo,
            "git init -q -b main && echo base > file.txt && git add -A && git commit -qm init",
        );
        Fx {
            _tmp: tmp,
            root,
            repo,
            home,
            socket,
        }
    }

    fn script_in_root(&self, name: &str, body: &str) {
        use std::os::unix::fs::PermissionsExt;
        let p = self.root.join(name);
        std::fs::write(&p, body).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn agent(&self, name: &str) -> String {
        script_dir().join(name).display().to_string()
    }

    fn cmd_in(&self, dir: &Path) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_gmux"));
        c.current_dir(dir)
            .env("GMUX_HOME", self.home.join(".gmux"))
            .env("HOME", &self.home)
            .env("GMUX_TMUX_SOCKET", &self.socket)
            .env("NO_COLOR", "1")
            .env(
                "PATH",
                format!(
                    "{}:{}",
                    self.root.join("bin").display(),
                    std::env::var("PATH").unwrap_or_default()
                ),
            )
            .env("GMUX_NO_NOTIFY", "1")
            .env("GMUX_NO_SUPERVISE", "1")
            .env("SHELL", "/bin/sh")
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .env_remove("TMUX");
        c
    }

    fn gmux(&self, args: &[&str]) -> Output {
        self.cmd_in(&self.repo).args(args).output().unwrap()
    }

    fn gmux_ok(&self, args: &[&str]) -> String {
        let o = self.gmux(args);
        assert!(
            o.status.success(),
            "gmux {args:?} failed:\nstdout: {}\nstderr: {}",
            out(&o),
            err(&o)
        );
        out(&o)
    }

    fn sessions(&self) -> Vec<Value> {
        let o = self.gmux(&["list", "--json"]);
        assert!(o.status.success(), "{}", err(&o));
        serde_json::from_str::<Value>(&out(&o))
            .unwrap()
            .as_array()
            .unwrap()
            .clone()
    }

    fn wait_status(&self, id_prefix: &str, want: &str) -> Value {
        let deadline = Instant::now() + Duration::from_secs(90);
        loop {
            if let Some(s) = self
                .sessions()
                .into_iter()
                .find(|s| s["id"].as_str().unwrap().starts_with(id_prefix))
            {
                if s["status"] == want {
                    return s;
                }
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {id_prefix} to be {want}: {:?}",
                self.sessions()
            );
            std::thread::sleep(Duration::from_millis(250));
        }
    }

    fn git(&self, dir: &Path, args: &[&str]) -> String {
        let o = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(o.status.success(), "git {args:?}: {}", err(&o));
        out(&o).trim().to_string()
    }

    fn tmux(&self, args: &[&str]) -> String {
        let o = Command::new("tmux")
            .args(["-L", &self.socket])
            .args(args)
            .output()
            .unwrap();
        out(&o)
    }
}

impl Drop for Fx {
    fn drop(&mut self) {
        let _ = Command::new("tmux")
            .args(["-L", &self.socket, "kill-server"])
            .output();
    }
}

fn out(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}
fn err(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

fn id_of(s: &Value) -> String {
    s["id"].as_str().unwrap().to_string()
}

// ---------------------------------------------------------------------------

#[test]
fn launch_records_exit_and_merge_lands_the_work() {
    let fx = Fx::new();
    // A prompt designed to break naive shell quoting / inject commands.
    let prompt = "it's \"tricky\" $(touch pwned) `touch pwned2` ; echo $HOME \\ done";
    fx.gmux_ok(&["demo", prompt, "-A", &fx.agent("ok.sh")]);

    let s = fx.wait_status("demo-", "done");
    assert_eq!(s["exit_code"], 0);
    assert_eq!(s["commits_ahead"], 1);
    let wt = PathBuf::from(s["worktree"].as_str().unwrap());
    assert_eq!(
        std::fs::read_to_string(wt.join("agent-output.txt")).unwrap(),
        prompt,
        "prompt must arrive byte-for-byte"
    );
    assert!(
        !wt.join("pwned").exists()
            && !wt.join("pwned2").exists()
            && !fx.repo.join("pwned").exists()
    );

    // Worktree lives next to the repo, not inside it.
    assert_eq!(wt.parent().unwrap(), fx.root.join("worktrees").join("proj"));

    fx.gmux_ok(&["finish", "demo", "--merge"]);
    assert_eq!(
        std::fs::read_to_string(fx.repo.join("agent-output.txt")).unwrap(),
        prompt
    );
    assert!(!wt.exists(), "worktree removed");
    assert_eq!(
        fx.git(&fx.repo, &["branch", "--list", "gmux-*"]),
        "",
        "branch removed"
    );
    assert!(fx.sessions().is_empty(), "record removed");
    assert_eq!(fx.git(&fx.repo, &["status", "--porcelain"]), "");
}

#[test]
fn uncommitted_agent_work_is_committed_not_lost() {
    let fx = Fx::new();
    fx.gmux_ok(&["dirty", "write it", "-A", &fx.agent("dirty.sh")]);
    let s = fx.wait_status("dirty-", "done");
    assert_eq!(s["dirty"], true);
    assert_eq!(s["commits_ahead"], 0);
    fx.gmux_ok(&["finish", "dirty", "--merge"]);
    assert_eq!(
        std::fs::read_to_string(fx.repo.join("agent-output.txt")).unwrap(),
        "write it"
    );
    assert!(
        fx.git(&fx.repo, &["log", "--format=%s", "-1"])
            .starts_with("gmux:")
            || fx
                .git(&fx.repo, &["log", "--format=%s", "-2"])
                .contains("gmux:")
    );
}

#[test]
fn no_commit_flag_refuses_instead_of_losing_work() {
    let fx = Fx::new();
    fx.gmux_ok(&["nc", "x", "-A", &fx.agent("dirty.sh")]);
    fx.wait_status("nc-", "done");
    let o = fx.gmux(&["finish", "nc", "--merge", "--no-commit"]);
    assert!(!o.status.success());
    assert!(err(&o).contains("uncommitted"), "{}", err(&o));
    assert_eq!(fx.sessions().len(), 1, "session untouched");
}

#[test]
fn failed_agent_is_recorded_and_not_auto_merged() {
    let fx = Fx::new();
    let o = fx
        .cmd_in(&fx.repo)
        .args([
            "bad",
            "go",
            "-A",
            &fx.agent("fail.sh"),
            "--wait",
            "--auto-merge",
        ])
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", err(&o));
    assert!(err(&o).contains("not auto-merging"), "{}", err(&o));
    let s = &fx.sessions()[0];
    assert_eq!(s["status"], "failed");
    assert_eq!(s["exit_code"], 3);
    assert!(!fx.repo.join("partial.txt").exists());
}

#[test]
fn wait_with_auto_merge_merges_successful_agents() {
    let fx = Fx::new();
    let o = fx
        .cmd_in(&fx.repo)
        .args([
            "auto",
            "hello",
            "-A",
            &fx.agent("ok.sh"),
            "--wait",
            "--auto-merge",
        ])
        .output()
        .unwrap();
    assert!(
        o.status.success(),
        "stdout: {}\nstderr: {}",
        out(&o),
        err(&o)
    );
    assert_eq!(
        std::fs::read_to_string(fx.repo.join("agent-output.txt")).unwrap(),
        "hello"
    );
    assert!(fx.sessions().is_empty());
}

#[test]
fn conflicting_merge_is_aborted_and_leaves_main_untouched() {
    let fx = Fx::new();
    fx.gmux_ok(&["cf", "x", "-A", &fx.agent("conflict.sh")]);
    fx.wait_status("cf-", "done");
    // Meanwhile the base branch changes the same line.
    sh(
        &fx.repo,
        "echo main-version > file.txt && git commit -qam 'main edit'",
    );
    let head_before = fx.git(&fx.repo, &["rev-parse", "HEAD"]);

    let o = fx.gmux(&["finish", "cf", "--merge"]);
    assert!(!o.status.success());
    assert!(
        err(&o).contains("conflict") && err(&o).contains("file.txt"),
        "{}",
        err(&o)
    );
    assert_eq!(fx.git(&fx.repo, &["rev-parse", "HEAD"]), head_before);
    assert_eq!(
        fx.git(&fx.repo, &["status", "--porcelain"]),
        "",
        "no half-finished merge left behind"
    );
    assert!(!fx.repo.join(".git/MERGE_HEAD").exists());
    assert_eq!(fx.sessions().len(), 1, "session kept so nothing is lost");
}

#[test]
fn merge_refuses_when_target_has_uncommitted_changes() {
    let fx = Fx::new();
    fx.gmux_ok(&["m", "x", "-A", &fx.agent("ok.sh")]);
    fx.wait_status("m-", "done");
    std::fs::write(fx.repo.join("file.txt"), "local edit").unwrap();
    let o = fx.gmux(&["finish", "m", "--merge"]);
    assert!(!o.status.success());
    assert!(err(&o).contains("uncommitted"), "{}", err(&o));
    assert_eq!(
        std::fs::read_to_string(fx.repo.join("file.txt")).unwrap(),
        "local edit"
    );
}

#[test]
fn squash_merge_produces_one_commit() {
    let fx = Fx::new();
    fx.gmux_ok(&["sq", "x", "-A", &fx.agent("two.sh")]);
    fx.wait_status("sq-", "done");
    let before = fx.git(&fx.repo, &["rev-list", "--count", "HEAD"]);
    fx.gmux_ok(&["finish", "sq", "--squash"]);
    let after = fx.git(&fx.repo, &["rev-list", "--count", "HEAD"]);
    assert_eq!(
        before.parse::<u32>().unwrap() + 1,
        after.parse::<u32>().unwrap()
    );
    assert!(fx.repo.join("a.txt").exists() && fx.repo.join("b.txt").exists());
}

#[test]
fn kill_discards_everything() {
    let fx = Fx::new();
    fx.gmux_ok(&["k", "x", "-A", &fx.agent("sleep.sh")]);
    let s = fx.wait_status("k-", "running");
    let wt = PathBuf::from(s["worktree"].as_str().unwrap());
    assert!(wt.exists());
    fx.gmux_ok(&["kill", "k", "-y"]);
    assert!(!wt.exists());
    assert_eq!(fx.git(&fx.repo, &["branch", "--list", "gmux-*"]), "");
    assert!(fx.sessions().is_empty());
    assert!(!fx
        .tmux(&["list-panes", "-a", "-F", "#{pane_id}"])
        .contains(s["pane_id"].as_str().unwrap()));
}

#[test]
fn kill_without_confirmation_fails_closed_when_not_interactive() {
    let fx = Fx::new();
    fx.gmux_ok(&["safe", "x", "-A", &fx.agent("sleep.sh")]);
    fx.wait_status("safe-", "running");
    let o = fx.gmux(&["kill", "safe"]);
    assert!(
        !o.status.success(),
        "must not delete without --yes when stdin is not a terminal"
    );
    assert_eq!(fx.sessions().len(), 1);
}

#[test]
fn running_agent_cannot_be_finished_without_force() {
    let fx = Fx::new();
    fx.gmux_ok(&["r", "x", "-A", &fx.agent("sleep.sh")]);
    fx.wait_status("r-", "running");
    let o = fx.gmux(&["finish", "r", "--merge"]);
    assert!(!o.status.success());
    assert!(err(&o).contains("still running"), "{}", err(&o));
}

#[test]
fn panes_mode_puts_all_agents_in_one_window() {
    let fx = Fx::new();
    fx.gmux_ok(&["multi", "x", "-A", &fx.agent("sleep.sh"), "-a", "3", "-p"]);
    let sessions = fx.sessions();
    assert_eq!(sessions.len(), 3);
    let windows: std::collections::HashSet<_> = sessions
        .iter()
        .map(|s| s["window_id"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(windows.len(), 1, "one shared window");
    let panes: std::collections::HashSet<_> = sessions
        .iter()
        .map(|s| s["pane_id"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(panes.len(), 3, "three distinct panes");
    let branches: std::collections::HashSet<_> = sessions
        .iter()
        .map(|s| s["branch"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(branches.len(), 3, "three distinct branches");
    let listed = fx.gmux_ok(&[
        "pane",
        "list",
        "--window",
        sessions[0]["window_id"].as_str().unwrap(),
    ]);
    assert_eq!(listed.lines().count(), 4, "header + 3 panes:\n{listed}");

    // Killing one agent in a shared window must not close the others.
    let first = id_of(&sessions[0]);
    fx.gmux_ok(&["kill", &first, "-y"]);
    assert_eq!(fx.sessions().len(), 2);
    assert!(fx.sessions().iter().all(|s| s["status"] == "running"));
}

#[test]
fn separate_windows_mode_and_group_selectors() {
    let fx = Fx::new();
    fx.gmux_ok(&["grp", "x", "-A", &fx.agent("ok.sh"), "-a", "2"]);
    fx.wait_status("grp-", "done");
    let s = fx.sessions();
    assert_eq!(s.len(), 2);
    assert_ne!(s[0]["window_id"], s[1]["window_id"]);
    // A shared name is ambiguous for single-target commands…
    let o = fx.gmux(&["status", "grp"]);
    assert!(
        !o.status.success() && err(&o).contains("matches 2"),
        "{}",
        err(&o)
    );
    // …but fine for group operations.
    fx.gmux_ok(&["finish", "grp", "--discard", "-y"]);
    assert!(fx.sessions().is_empty());
}

#[test]
fn launching_from_a_subdirectory_still_uses_the_repo_root() {
    let fx = Fx::new();
    let sub = fx.repo.join("deep/er");
    std::fs::create_dir_all(&sub).unwrap();
    let o = fx
        .cmd_in(&sub)
        .args(["sub", "x", "-A", &fx.agent("ok.sh")])
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", err(&o));
    let s = fx.wait_status("sub-", "done");
    let wt = PathBuf::from(s["worktree"].as_str().unwrap());
    assert_eq!(wt.parent().unwrap(), fx.root.join("worktrees").join("proj"));
    assert!(!fx.repo.join("deep/worktrees").exists());
}

#[test]
fn doctor_detects_and_repairs_a_vanished_pane() {
    let fx = Fx::new();
    fx.gmux_ok(&["dz", "x", "-A", &fx.agent("sleep.sh")]);
    let s = fx.wait_status("dz-", "running");
    fx.tmux(&["kill-window", "-t", s["window_id"].as_str().unwrap()]);
    let o = fx.gmux(&["doctor", "--json"]);
    assert!(!o.status.success());
    let issues: Value = serde_json::from_str(&out(&o)).unwrap();
    assert!(
        issues
            .as_array()
            .unwrap()
            .iter()
            .any(|i| i["kind"] == "pane-missing"),
        "{issues}"
    );
    let o = fx.gmux(&["doctor", "--fix"]);
    assert!(o.status.success(), "{}{}", out(&o), err(&o));
    assert_eq!(fx.sessions()[0]["status"], "lost");
    // The work is still recoverable.
    fx.gmux_ok(&["finish", "dz", "--discard", "-y"]);
}

#[test]
fn doctor_reports_orphan_branches_without_deleting_them() {
    let fx = Fx::new();
    sh(&fx.repo, "git branch gmux-stray");
    let o = fx.gmux(&["doctor"]);
    assert!(!o.status.success());
    assert!(
        out(&o).contains("orphan-branch") && out(&o).contains("gmux-stray"),
        "{}",
        out(&o)
    );
    let o = fx.gmux(&["doctor", "--fix"]);
    assert!(!o.status.success(), "orphans need a human decision");
    assert!(fx
        .git(&fx.repo, &["branch", "--list", "gmux-stray"])
        .contains("gmux-stray"));
}

#[test]
fn diff_shows_committed_and_uncommitted_changes() {
    let fx = Fx::new();
    fx.gmux_ok(&["df", "x", "-A", &fx.agent("both.sh")]);
    fx.wait_status("df-", "done");
    let names = fx.gmux_ok(&["diff", "df", "--no-pager", "--name-only"]);
    assert!(
        names.contains("committed.txt") && names.contains("file.txt"),
        "{names}"
    );
}

#[test]
fn send_and_log_reach_the_agent_pane() {
    let fx = Fx::new();
    fx.gmux_ok(&["chat", "x", "-A", &fx.agent("echoer.sh")]);
    fx.wait_status("chat-", "running");
    std::thread::sleep(Duration::from_millis(400));
    fx.gmux_ok(&["send", "chat", "- hello -world"]);
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let log = fx.gmux_ok(&["log", "chat"]);
        if log.contains("got:- hello -world") {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "log never showed the reply:\n{log}"
        );
        std::thread::sleep(Duration::from_millis(200));
    }
}

#[test]
fn prompt_from_file_and_stdin() {
    let fx = Fx::new();
    std::fs::write(fx.root.join("p.txt"), "from a file\n").unwrap();
    fx.gmux_ok(&[
        "pf",
        "-f",
        fx.root.join("p.txt").to_str().unwrap(),
        "-A",
        &fx.agent("ok.sh"),
    ]);
    let s = fx.wait_status("pf-", "done");
    assert_eq!(
        std::fs::read_to_string(
            PathBuf::from(s["worktree"].as_str().unwrap()).join("agent-output.txt")
        )
        .unwrap(),
        "from a file"
    );

    use std::io::Write;
    let mut child = fx
        .cmd_in(&fx.repo)
        .args(["ps", "-", "-A", &fx.agent("ok.sh")])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"from stdin\n")
        .unwrap();
    assert!(child.wait_with_output().unwrap().status.success());
    let s = fx.wait_status("ps-", "done");
    assert_eq!(
        std::fs::read_to_string(
            PathBuf::from(s["worktree"].as_str().unwrap()).join("agent-output.txt")
        )
        .unwrap(),
        "from stdin"
    );
}

#[test]
fn bad_input_is_rejected_before_anything_is_created() {
    let fx = Fx::new();
    for (args, needle) in [
        (vec!["bad/name", "p", "-A", "true"], "may only contain"),
        (vec!["ok", "   ", "-A", "true"], "prompt is empty"),
        (vec!["ok", "p"], "no agent configured"),
        (
            vec!["ok", "p", "-A", "true", "-a", "99"],
            "between 1 and 32",
        ),
    ] {
        let o = fx.gmux(&args);
        assert!(!o.status.success(), "{args:?}");
        assert!(err(&o).contains(needle), "{args:?}: {}", err(&o));
    }
    assert!(fx.sessions().is_empty());
    assert!(!fx.root.join("worktrees").exists());
    assert_eq!(fx.git(&fx.repo, &["worktree", "list"]).lines().count(), 1);
}

#[test]
fn not_a_git_repo_is_a_clear_error() {
    let fx = Fx::new();
    let plain = fx.root.join("plain");
    std::fs::create_dir_all(&plain).unwrap();
    let o = fx
        .cmd_in(&plain)
        .args(["x", "p", "-A", "true"])
        .output()
        .unwrap();
    assert!(!o.status.success());
    assert!(err(&o).contains("not a git repository"), "{}", err(&o));
}

#[test]
fn named_agent_presets_and_gmuxrc_layers() {
    let fx = Fx::new();
    std::fs::write(
        fx.repo.join(".gmuxrc"),
        format!(
            r#"{{"default_agent": "bot", "agents": {{"bot": "{}"}}}}"#,
            fx.agent("ok.sh")
        ),
    )
    .unwrap();
    fx.gmux_ok(&["preset", "via rc"]);
    let s = fx.wait_status("preset-", "done");
    assert_eq!(s["agent"], fx.agent("ok.sh"));

    std::fs::write(fx.repo.join(".gmuxrc"), "{ not json").unwrap();
    let o = fx.gmux(&["list"]);
    assert!(!o.status.success());
    assert!(
        err(&o).contains(".gmuxrc"),
        "malformed config must be reported, not ignored: {}",
        err(&o)
    );
}

#[test]
fn hooks_fire_with_context_in_env() {
    let fx = Fx::new();
    let marker = fx.root.join("hook.out");
    std::fs::create_dir_all(fx.repo.join(".gmux")).unwrap();
    std::fs::write(
        fx.repo.join(".gmux/config.json"),
        format!(
            r#"{{"hooks": [{{"event": "session-end", "command": "echo \"$SESSION_NAME:$EXIT_CODE\" >> {}"}}]}}"#,
            marker.display()
        ),
    )
    .unwrap();
    fx.gmux_ok(&["hk", "x", "-A", &fx.agent("fail.sh")]);
    fx.wait_status("hk-", "failed");
    assert_eq!(std::fs::read_to_string(&marker).unwrap().trim(), "hk:3");
}

#[test]
fn provisioning_copies_env_files_into_worktrees() {
    let fx = Fx::new();
    std::fs::write(fx.repo.join(".env"), "SECRET=1").unwrap();
    sh(
        &fx.repo,
        "echo .env > .gitignore && git add .gitignore && git commit -qm ignore",
    );
    fx.gmux_ok(&["pv", "x", "-A", &fx.agent("ok.sh")]);
    let s = fx.wait_status("pv-", "done");
    assert_eq!(
        std::fs::read_to_string(PathBuf::from(s["worktree"].as_str().unwrap()).join(".env"))
            .unwrap(),
        "SECRET=1"
    );
}

#[test]
fn rename_changes_the_name_not_the_identity() {
    let fx = Fx::new();
    fx.gmux_ok(&["old", "x", "-A", &fx.agent("sleep.sh")]);
    let s = fx.wait_status("old-", "running");
    fx.gmux_ok(&["rename", "old", "newname"]);
    let s2 = &fx.sessions()[0];
    assert_eq!(s2["name"], "newname");
    assert_eq!(s2["id"], s["id"]);
    assert!(fx
        .tmux(&["list-windows", "-a", "-F", "#{window_name}"])
        .contains("newname"));
}

#[test]
fn status_line_and_misc_commands_work() {
    let fx = Fx::new();
    fx.gmux_ok(&["sl", "x", "-A", &fx.agent("sleep.sh")]);
    fx.wait_status("sl-", "running");
    let line = fx.gmux_ok(&["status-line", fx.repo.to_str().unwrap()]);
    assert!(line.contains("●1") && line.contains("main"), "{line}");
    assert!(fx.gmux_ok(&["completions", "bash"]).contains("gmux"));
    assert!(fx.gmux_ok(&["tmux-conf"]).contains("set -g mouse on"));
    assert!(fx.gmux_ok(&["config", "path"]).contains(".gmuxrc"));
    assert!(fx.gmux_ok(&["stats", "--json"]).contains("\"running\""));
    let status = fx.gmux_ok(&["status", "sl"]);
    assert!(status.contains("running"), "{status}");
    let ex = fx.gmux_ok(&["export"]);
    assert!(
        serde_json::from_str::<Value>(&ex).unwrap()["sessions"]
            .as_array()
            .unwrap()
            .len()
            == 1
    );
}

#[test]
fn window_and_pane_commands_manage_tmux() {
    let fx = Fx::new();
    fx.gmux_ok(&["w", "x", "-A", &fx.agent("sleep.sh")]);
    let s = fx.wait_status("w-", "running");
    let win = s["window_id"].as_str().unwrap().to_string();
    let pane = s["pane_id"].as_str().unwrap().to_string();

    fx.gmux_ok(&["window", "create", "extra"]);
    let list = fx.gmux_ok(&["window", "list"]);
    assert!(list.contains("extra") && list.contains(&win), "{list}");

    fx.gmux_ok(&["pane", "split", "--target", &pane]);
    assert_eq!(
        fx.gmux_ok(&["pane", "list", "--window", &win])
            .lines()
            .count(),
        3
    );
    fx.gmux_ok(&["window", "layout", "tiled", "--window", &win]);
    fx.gmux_ok(&["pane", "sync", "on", "--window", &win]);
    fx.gmux_ok(&["pane", "title", &pane, "agent-pane"]);
    let cap = fx.gmux_ok(&["pane", "capture", &pane]);
    assert!(cap.contains("agent-started"), "{cap}");

    let o = fx.gmux(&["window", "layout", "bogus", "--window", &win]);
    assert!(!o.status.success() && err(&o).contains("unknown layout"));
    let o = fx.gmux(&["pane", "resize", "sideways", "3", "--target", &pane]);
    assert!(!o.status.success());

    fx.gmux_ok(&["kill", "--window", &win]);
    fx.gmux_ok(&["doctor", "--fix"]);
}

// ----------------------------- plain git helpers -----------------------------

#[test]
fn git_status_commit_stash_branch_flow() {
    let fx = Fx::new();
    std::fs::write(fx.repo.join("new.txt"), "n").unwrap();
    std::fs::write(fx.repo.join("file.txt"), "changed").unwrap();
    let short = fx.gmux_ok(&["git", "status", "--short"]);
    assert!(
        short.starts_with("main*") && short.contains("?1") && short.contains("~1"),
        "{short}"
    );
    assert!(fx.gmux_ok(&["git", "status"]).contains("1 unstaged"));

    fx.gmux_ok(&["git", "stash", "push", "-m", "wip", "-u"]);
    assert_eq!(fx.git(&fx.repo, &["status", "--porcelain"]), "");
    assert!(fx.gmux_ok(&["git", "stash", "list"]).contains("wip"));
    fx.gmux_ok(&["git", "stash", "pop"]);
    assert!(fx.repo.join("new.txt").exists());

    fx.gmux_ok(&["git", "commit", "-a", "-m", "via gmux"]);
    assert_eq!(fx.git(&fx.repo, &["log", "-1", "--format=%s"]), "via gmux");
    fx.gmux_ok(&["git", "branch", "feature-x"]);
    assert_eq!(
        fx.git(&fx.repo, &["rev-parse", "--abbrev-ref", "HEAD"]),
        "feature-x"
    );
    assert!(fx.gmux_ok(&["git", "log", "-n", "1"]).contains("via gmux"));
    assert!(fx
        .gmux_ok(&["git", "blame", "file.txt"])
        .contains("changed"));
}

#[test]
fn git_conflicts_and_resolve_both_sides() {
    let fx = Fx::new();
    sh(&fx.repo, "git checkout -q -b other && printf 'top\\ntheirs\\nbottom\\n' > f.txt && git add -A && git commit -qm other && git checkout -q main && printf 'top\\nours\\nbottom\\n' > f.txt && git add -A && git commit -qm main-side");
    let o = fx.gmux(&["git", "merge", "other"]);
    assert!(!o.status.success());
    assert!(err(&o).contains("f.txt"), "{}", err(&o));
    let c = fx.gmux_ok(&["git", "conflicts"]);
    assert!(
        c.contains("f.txt") && c.contains("ours 1 line(s) / theirs 1 line(s)"),
        "{c}"
    );

    fx.gmux_ok(&["git", "resolve", "f.txt", "--take", "both"]);
    assert_eq!(
        std::fs::read_to_string(fx.repo.join("f.txt")).unwrap(),
        "top\nours\ntheirs\nbottom\n"
    );
    assert!(fx.gmux_ok(&["git", "conflicts"]).contains("no conflicts"));
    sh(&fx.repo, "git commit -qm merged");
    assert_eq!(fx.git(&fx.repo, &["status", "--porcelain"]), "");

    let o = fx.gmux(&["git", "resolve", "f.txt", "--take", "ours"]);
    assert!(!o.status.success() && err(&o).contains("no conflict markers"));
    let o = fx.gmux(&["git", "resolve", "../x", "--take", "ours"]);
    assert!(!o.status.success());
}

#[test]
fn git_sync_rebases_a_session_onto_moved_base() {
    let fx = Fx::new();
    fx.gmux_ok(&["sy", "x", "-A", &fx.agent("ok.sh")]);
    fx.wait_status("sy-", "done");
    sh(
        &fx.repo,
        "echo more > more.txt && git add -A && git commit -qm 'base moved'",
    );
    fx.gmux_ok(&["git", "-s", "sy", "sync"]);
    let s = &fx.sessions()[0];
    let wt = PathBuf::from(s["worktree"].as_str().unwrap());
    assert!(
        wt.join("more.txt").exists(),
        "worktree picked up the new base commit"
    );
    assert!(wt.join("agent-output.txt").exists());
}

#[test]
fn git_prune_branches_only_removes_merged_unused_ones() {
    let fx = Fx::new();
    sh(&fx.repo, "git branch gmux-merged && git checkout -q -b gmux-unmerged && echo u > u.txt && git add -A && git commit -qm u && git checkout -q main");
    fx.gmux_ok(&["git", "prune-branches"]);
    let left = fx.git(&fx.repo, &["branch", "--list", "gmux-*"]);
    assert!(
        !left.contains("gmux-merged") && left.contains("gmux-unmerged"),
        "{left}"
    );
}

#[test]
fn completions_and_help_work_without_a_repo_or_tmux() {
    let fx = Fx::new();
    let plain = fx.root.join("nowhere");
    std::fs::create_dir_all(&plain).unwrap();
    for shell in ["bash", "zsh", "fish"] {
        let o = fx
            .cmd_in(&plain)
            .args(["completions", shell])
            .output()
            .unwrap();
        assert!(o.status.success() && !o.stdout.is_empty(), "{shell}");
    }
    let o = fx.cmd_in(&plain).output().unwrap();
    assert!(o.status.success() && out(&o).contains("Usage"));
    let o = fx.cmd_in(&plain).arg("--version").output().unwrap();
    assert!(out(&o).contains(env!("CARGO_PKG_VERSION")));
}

// ------------------------- regressions from the old design -------------------------

#[test]
fn ctrl_c_while_waiting_never_destroys_running_agents() {
    // The TypeScript version ran `git worktree remove --force` on SIGINT, which
    // wiped uncommitted agent work. Interrupting `--wait` must only stop waiting.
    let fx = Fx::new();
    fx.script_in_root(
        "work-then-sleep.sh",
        "#!/bin/sh\necho precious > precious.txt\nsleep 300\n",
    );
    let child = fx
        .cmd_in(&fx.repo)
        .args([
            "ci",
            "x",
            "-A",
            &fx.root.join("work-then-sleep.sh").display().to_string(),
            "--wait",
        ])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let s = fx.wait_status("ci-", "running");
    let wt = PathBuf::from(s["worktree"].as_str().unwrap());
    let deadline = Instant::now() + Duration::from_secs(60);
    while !wt.join("precious.txt").exists() {
        assert!(Instant::now() < deadline, "agent never wrote its file");
        std::thread::sleep(Duration::from_millis(200));
    }

    let rc = unsafe { libc::kill(child.id() as i32, libc::SIGINT) };
    assert_eq!(rc, 0);
    let o = child.wait_with_output().unwrap();
    assert!(
        o.status.success(),
        "interrupted wait exits cleanly: {}",
        err(&o)
    );
    assert!(
        out(&o).contains("still running"),
        "tells the user the agent lives on: {}",
        out(&o)
    );

    assert!(wt.join("precious.txt").exists(), "work survived Ctrl-C");
    let after = &fx.sessions()[0];
    assert_eq!(after["status"], "running", "agent still running");
    assert!(fx
        .tmux(&["list-panes", "-a", "-F", "#{pane_id}"])
        .contains(s["pane_id"].as_str().unwrap()));
}

#[test]
fn merge_explains_itself_when_base_branch_is_not_checked_out() {
    let fx = Fx::new();
    fx.gmux_ok(&["nb", "x", "-A", &fx.agent("ok.sh")]);
    fx.wait_status("nb-", "done");
    // The user moves the main checkout to another branch; `main` is now checked out nowhere.
    sh(&fx.repo, "git checkout -q -b elsewhere");
    let o = fx.gmux(&["finish", "nb", "--merge"]);
    assert!(!o.status.success());
    assert!(
        err(&o).contains("not checked out"),
        "must not silently merge into the wrong branch: {}",
        err(&o)
    );
    assert_eq!(
        fx.git(&fx.repo, &["rev-parse", "--abbrev-ref", "HEAD"]),
        "elsewhere"
    );
    assert!(!fx.repo.join("agent-output.txt").exists());
    assert_eq!(fx.sessions().len(), 1, "work preserved");
}

#[test]
fn merging_into_a_base_checked_out_in_another_worktree_works() {
    let fx = Fx::new();
    fx.gmux_ok(&["ow", "x", "-A", &fx.agent("ok.sh")]);
    fx.wait_status("ow-", "done");
    // Free `main` in the primary checkout and put it in a separate worktree instead.
    let other = fx.root.join("main-wt");
    sh(
        &fx.repo,
        &format!(
            "git checkout -q -b elsewhere && git worktree add -q {} main",
            other.display()
        ),
    );
    fx.gmux_ok(&["finish", "ow", "--merge"]);
    assert!(
        other.join("agent-output.txt").exists(),
        "merged where main lives"
    );
    assert!(!fx.repo.join("agent-output.txt").exists());
}

#[test]
fn state_file_from_the_old_version_is_preserved_not_destroyed() {
    let fx = Fx::new();
    let state = fx.home.join(".gmux");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::write(
        state.join("sessions.json"),
        r#"{"sessions":{"legacy":{"status":"running"}}}"#,
    )
    .unwrap();
    let o = fx.gmux(&["list"]);
    assert!(o.status.success(), "{}", err(&o));
    assert!(err(&o).contains("moved to"), "{}", err(&o));
    let kept: Vec<_> = std::fs::read_dir(&state)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("sessions.json.bak-")
        })
        .collect();
    assert_eq!(kept.len(), 1);
}

// ---------------------------------------------------------------------------
// Supervision: waiting detection, timeouts, budgets, verify gate
// ---------------------------------------------------------------------------

impl Fx {
    /// Launch with the background supervisor enabled.
    fn gmux_supervised(&self, args: &[&str]) -> Output {
        self.cmd_in(&self.repo)
            .env_remove("GMUX_NO_SUPERVISE")
            .args(args)
            .output()
            .unwrap()
    }

    fn write_repo_config(&self, json: &str) {
        std::fs::create_dir_all(self.repo.join(".gmux")).unwrap();
        std::fs::write(self.repo.join(".gmux/config.json"), json).unwrap();
    }

    fn wait_field(&self, id_prefix: &str, field: &str, want: Value) -> Value {
        let deadline = Instant::now() + Duration::from_secs(90);
        loop {
            if let Some(s) = self
                .sessions()
                .into_iter()
                .find(|s| s["id"].as_str().unwrap().starts_with(id_prefix))
            {
                if s[field] == want {
                    return s;
                }
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {id_prefix}.{field} == {want}: {:?}",
                self.sessions()
            );
            std::thread::sleep(Duration::from_millis(250));
        }
    }
}

#[test]
fn supervisor_flags_an_agent_that_is_waiting_for_you() {
    let fx = Fx::new();
    let o = fx.gmux_supervised(&["needy", "go", "-A", &fx.agent("ask.sh")]);
    assert!(o.status.success(), "{}", err(&o));
    let s = fx.wait_field("needy-", "waiting", Value::Bool(true));
    assert_eq!(s["status"], "running");
    let table = fx.gmux_ok(&["list"]);
    assert!(table.contains("waiting"), "{table}");
}

#[test]
fn supervisor_enforces_timeouts() {
    let fx = Fx::new();
    let o = fx.gmux_supervised(&["slow", "go", "-A", &fx.agent("sleep.sh"), "--timeout", "3s"]);
    assert!(o.status.success(), "{}", err(&o));
    let s = fx.wait_status("slow-", "failed");
    assert_eq!(s["reason"], "timeout");
}

#[test]
fn supervisor_enforces_cost_budget() {
    let fx = Fx::new();
    fx.write_repo_config(r#"{"cost_pattern": "Total cost: \\$([0-9.]+)"}"#);
    let o = fx.gmux_supervised(&[
        "pricey",
        "go",
        "-A",
        &fx.agent("costly.sh"),
        "--max-cost",
        "1",
    ]);
    assert!(o.status.success(), "{}", err(&o));
    let s = fx.wait_status("pricey-", "failed");
    assert_eq!(s["reason"], "budget");
    assert_eq!(s["cost_usd"], 9.99);
}

#[test]
fn verify_gate_blocks_merge_until_checks_pass() {
    let fx = Fx::new();
    fx.write_repo_config(
        r#"{"verify": ["test -f agent-output.txt && grep -q GOOD agent-output.txt"]}"#,
    );
    fx.gmux_ok(&["gate", "BAD", "-A", &fx.agent("ok.sh")]);
    let s = fx.wait_status("gate-", "done");
    let id = id_of(&s);

    let o = fx.gmux(&["finish", &id, "--merge"]);
    assert!(!o.status.success());
    assert!(err(&o).contains("verification failed"), "{}", err(&o));
    assert!(fx.sessions().iter().any(|x| id_of(x) == id), "session kept");
    assert!(!fx.repo.join("agent-output.txt").exists());
    let o = fx.gmux(&["verify", &id]);
    assert!(!o.status.success());

    // --no-verify is the explicit escape hatch.
    fx.gmux_ok(&["finish", &id, "--merge", "--no-verify"]);
    assert!(fx.repo.join("agent-output.txt").exists());
}

#[test]
fn verify_gate_passes_when_checks_pass() {
    let fx = Fx::new();
    fx.write_repo_config(r#"{"verify": ["grep -q GOOD agent-output.txt"]}"#);
    fx.gmux_ok(&["gate2", "GOOD", "-A", &fx.agent("ok.sh")]);
    let s = fx.wait_status("gate2-", "done");
    fx.gmux_ok(&["verify", &id_of(&s)]);
    fx.gmux_ok(&["finish", &id_of(&s), "--merge"]);
    assert_eq!(
        std::fs::read_to_string(fx.repo.join("agent-output.txt")).unwrap(),
        "GOOD"
    );
}

// ---------------------------------------------------------------------------
// Agents: resume, ask, templates, context
// ---------------------------------------------------------------------------

fn agent_output(s: &Value) -> String {
    std::fs::read_to_string(PathBuf::from(s["worktree"].as_str().unwrap()).join("agent-output.txt"))
        .unwrap_or_default()
}

#[test]
fn resume_restarts_a_failed_agent_in_the_same_worktree() {
    let fx = Fx::new();
    fx.gmux_ok(&["flaky", "x", "-A", &fx.agent("fail.sh")]);
    let s = fx.wait_status("flaky-", "failed");
    let id = id_of(&s);
    let wt = s["worktree"].as_str().unwrap().to_string();

    fx.gmux_ok(&["resume", &id, "second try", "-A", &fx.agent("ok.sh")]);
    let s2 = fx.wait_status("flaky-", "done");
    assert_eq!(id_of(&s2), id);
    assert_eq!(s2["worktree"].as_str().unwrap(), wt);
    assert_eq!(agent_output(&s2), "second try");
    assert!(s2["exit_code"] == 0 && s2["reason"].is_null());
    // The earlier agent's partial work is still there.
    assert!(PathBuf::from(&wt).join("partial.txt").exists());

    let o = fx.gmux(&["resume", &id]);
    assert!(
        o.status.success(),
        "a finished session can be resumed again"
    );
}

#[test]
fn resume_refuses_while_the_agent_is_running() {
    let fx = Fx::new();
    fx.gmux_ok(&["busy", "x", "-A", &fx.agent("sleep.sh")]);
    let id = id_of(&fx.sessions()[0]);
    let o = fx.gmux(&["resume", &id]);
    assert!(!o.status.success());
    assert!(err(&o).contains("still running"), "{}", err(&o));
}

#[test]
fn ask_types_into_an_idle_agent_and_resumes_an_exited_one() {
    let fx = Fx::new();
    fx.gmux_ok(&["chat", "x", "-A", &fx.agent("echoer.sh")]);
    let id = id_of(&fx.sessions()[0]);
    fx.gmux_ok(&["ask", &id, "hello there"]);
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if fx.gmux_ok(&["log", &id]).contains("got:hello there") {
            break;
        }
        assert!(Instant::now() < deadline, "agent never saw the text");
        std::thread::sleep(Duration::from_millis(250));
    }

    // An exited agent is resumed with the text as its new prompt.
    fx.gmux_ok(&["kill", &id, "--yes"]);
    fx.gmux_ok(&["done", "x", "-A", &fx.agent("ok.sh")]);
    let s = fx.wait_status("done-", "done");
    fx.gmux_ok(&["ask", &id_of(&s), "next job"]);
    let s = fx.wait_status("done-", "done");
    assert_eq!(agent_output(&s), "next job");
}

#[test]
fn templates_and_context_shape_the_prompt() {
    let fx = Fx::new();
    std::fs::create_dir_all(fx.repo.join(".gmux/prompts")).unwrap();
    std::fs::write(
        fx.repo.join(".gmux/prompts/bugfix.md"),
        "Fix issue {{issue}} in {{area}}.\n",
    )
    .unwrap();
    fx.write_repo_config(r#"{"context": "RULES: be careful."}"#);

    let o = fx.gmux(&[
        "t1",
        "-t",
        "bugfix",
        "--var",
        "issue=7",
        "-A",
        &fx.agent("ok.sh"),
    ]);
    assert!(!o.status.success(), "missing variable must be an error");
    assert!(err(&o).contains("area"), "{}", err(&o));

    fx.gmux_ok(&[
        "t2",
        "-t",
        "bugfix",
        "--var",
        "issue=7",
        "--var",
        "area=auth",
        "-A",
        &fx.agent("ok.sh"),
    ]);
    let s = fx.wait_status("t2-", "done");
    assert_eq!(
        agent_output(&s),
        "RULES: be careful.\n\nFix issue 7 in auth."
    );
    assert!(fx.gmux_ok(&["prompts"]).contains("bugfix"));
}

#[test]
fn agents_lists_presets() {
    let fx = Fx::new();
    let t = fx.gmux_ok(&["agents"]);
    assert!(t.contains("claude") && t.contains("aider"), "{t}");
}

#[test]
fn verify_fix_loop_hands_failures_to_the_agent() {
    let fx = Fx::new();
    fx.write_repo_config(&format!(
        r#"{{"verify": ["grep -q GOOD agent-output.txt"], "resume": {{"ok.sh": "{}"}}}}"#,
        fx.agent("fixer.sh")
    ));
    fx.gmux_ok(&["loop", "BAD", "-A", &fx.agent("ok.sh")]);
    let s = fx.wait_status("loop-", "done");
    assert_eq!(agent_output(&s), "BAD");
    let o = fx.gmux(&["verify", &id_of(&s), "--fix", "2"]);
    assert!(o.status.success(), "{}{}", out(&o), err(&o));
    let s = fx.wait_status("loop-", "done");
    assert_eq!(agent_output(&s), "GOOD");
    assert_eq!(s["verified"], true);
}

// ---------------------------------------------------------------------------
// Orchestration: queue, needs, pipelines, races, overlap, batch
// ---------------------------------------------------------------------------

#[test]
fn max_parallel_queues_and_starts_next_when_a_slot_frees() {
    let fx = Fx::new();
    fx.gmux_ok(&[
        "q",
        "x",
        "-A",
        &fx.agent("sleep.sh"),
        "-a",
        "2",
        "--max-parallel",
        "1",
    ]);
    let all = fx.sessions();
    assert_eq!(all.len(), 2);
    let running: Vec<_> = all.iter().filter(|s| s["status"] == "running").collect();
    let queued: Vec<_> = all.iter().filter(|s| s["status"] == "queued").collect();
    assert_eq!((running.len(), queued.len()), (1, 1), "{all:?}");
    let queued_id = id_of(queued[0]);
    assert!(
        queued[0]["window_id"] == "",
        "queued sessions have no window yet"
    );

    // Discarding the running one frees the slot; the queue advances.
    fx.gmux_ok(&["kill", &id_of(running[0]), "--yes"]);
    let s = fx.wait_status(&queued_id, "running");
    assert!(s["window_id"] != "", "now has a tmux window");
}

#[test]
fn needs_defers_start_and_brings_the_dependency_work_along() {
    let fx = Fx::new();
    fx.gmux_ok(&["first", "A", "-A", &fx.agent("sleep.sh")]);
    fx.gmux_ok(&[
        "second",
        "x",
        "-A",
        &fx.agent("needscopy.sh"),
        "--needs",
        "first",
    ]);
    let second = fx.wait_status("second-", "queued");
    assert_eq!(second["needs"].as_array().unwrap().len(), 1);
    std::thread::sleep(Duration::from_secs(2));
    fx.wait_status("second-", "queued"); // still waiting: first is running

    // Let `first` finish by resuming it with a script that commits a file.
    let first = fx
        .sessions()
        .into_iter()
        .find(|s| id_of(s).starts_with("first-"))
        .unwrap();
    fx.gmux_ok(&["kill", &id_of(&first), "--yes"]);
    // The dependency vanished without being merged: dependents must fail, not hang.
    let s = fx.wait_status("second-", "failed");
    assert_eq!(s["reason"], "dependency-failed");
}

#[test]
fn needs_merges_the_finished_dependency_into_the_dependent() {
    let fx = Fx::new();
    fx.gmux_ok(&["first", "A", "-A", &fx.agent("ok.sh")]);
    fx.wait_status("first-", "done");
    fx.gmux_ok(&[
        "second",
        "x",
        "-A",
        &fx.agent("needscopy.sh"),
        "--needs",
        "first",
    ]);
    let s = fx.wait_status("second-", "done");
    let wt = PathBuf::from(s["worktree"].as_str().unwrap());
    assert_eq!(std::fs::read_to_string(wt.join("copied.txt")).unwrap(), "A");
}

#[test]
fn pipeline_runs_follow_up_stages_in_the_same_worktree() {
    let fx = Fx::new();
    let ok = fx.agent("ok.sh");
    fx.gmux_ok(&[
        "pipe",
        "first task",
        "-A",
        &ok,
        "--then",
        &format!("{ok}::second stage"),
    ]);
    let s = fx.wait_status("pipe-", "done");
    assert_eq!(s["stage"], 1);
    let out = agent_output(&s);
    assert!(out.starts_with("second stage"), "{out}");
    assert!(out.contains("Original task:\nfirst task"), "{out}");
}

#[test]
fn race_compare_and_pick() {
    let fx = Fx::new();
    fx.gmux_ok(&[
        "race",
        "WIN",
        "-A",
        &fx.agent("ok.sh"),
        "-A",
        &fx.agent("dirty.sh"),
    ]);
    let all = fx.sessions();
    assert_eq!(all.len(), 2, "one session per -A");
    for s in &all {
        fx.wait_status(&id_of(s), "done");
    }
    let t = fx.gmux_ok(&["compare", "race"]);
    assert!(t.contains("ok.sh") && t.contains("dirty.sh"), "{t}");

    let winner = all
        .iter()
        .find(|s| s["agent"].as_str().unwrap().ends_with("ok.sh"))
        .unwrap();
    let o = fx.gmux(&["pick", "race", &id_of(winner)]);
    assert!(
        !o.status.success(),
        "pick must confirm; no TTY and no --yes"
    );
    fx.gmux_ok(&["pick", "race", &id_of(winner), "--yes"]);
    assert!(fx.sessions().is_empty(), "winner merged, loser discarded");
    assert_eq!(
        std::fs::read_to_string(fx.repo.join("agent-output.txt")).unwrap(),
        "WIN"
    );
}

#[test]
fn overlap_reports_files_edited_by_several_sessions() {
    let fx = Fx::new();
    fx.gmux_ok(&["ov", "x", "-A", &fx.agent("conflict.sh"), "-a", "2"]);
    for s in fx.sessions() {
        fx.wait_status(&id_of(&s), "done");
    }
    let o = fx.gmux(&["overlap"]);
    assert!(!o.status.success());
    assert!(out(&o).contains("file.txt"), "{}", out(&o));
}

#[test]
fn batch_file_runs_tasks_in_dependency_order() {
    let fx = Fx::new();
    let file = fx.root.join("tasks.toml");
    std::fs::write(
        &file,
        format!(
            r#"
[[task]]
name = "alpha"
prompt = "ALPHA"
agent = "{ok}"

[[task]]
name = "beta"
prompt = "ignored"
agent = "{copy}"
needs = ["alpha"]
"#,
            ok = fx.agent("ok.sh"),
            copy = fx.agent("needscopy.sh")
        ),
    )
    .unwrap();
    let o = fx
        .cmd_in(&fx.repo)
        .args(["batch", file.to_str().unwrap(), "--auto-merge"])
        .output()
        .unwrap();
    assert!(o.status.success(), "{}{}", out(&o), err(&o));
    assert!(fx.sessions().is_empty(), "both merged and cleaned up");
    assert_eq!(
        std::fs::read_to_string(fx.repo.join("agent-output.txt")).unwrap(),
        "ALPHA"
    );
    assert_eq!(
        std::fs::read_to_string(fx.repo.join("copied.txt")).unwrap(),
        "ALPHA"
    );
}

// ---------------------------------------------------------------------------
// Review and landing
// ---------------------------------------------------------------------------

impl Fx {
    /// A fake `gh` that logs its arguments and answers the calls gmux makes.
    fn fake_gh(&self) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let bin = self.root.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let log = self.root.join("gh.log");
        let body = format!(
            "#!/bin/sh\necho \"$@\" >> '{}'\ncase \"$1 $2\" in\n\
             'issue view') echo '{{\"number\":12,\"title\":\"Crash on start\",\"body\":\"It crashes.\"}}';;\n\
             'pr view') echo '{{\"number\":5,\"title\":\"Add thing\",\"body\":\"desc\",\"baseRefName\":\"main\"}}';;\n\
             'pr create') echo https://example.test/pr/1;;\nesac\n",
            log.display()
        );
        let p = bin.join("gh");
        std::fs::write(&p, body).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        // First execution of a fresh script can be slow on some macOS versions.
        let _ = Command::new(&p).arg("warm").output();
        let _ = std::fs::remove_file(&log);
        log
    }

    fn add_remote(&self) -> PathBuf {
        let remote = self.root.join("remote.git");
        sh(&self.root, "git init -q --bare remote.git");
        sh(
            &self.repo,
            &format!(
                "git remote add origin {} && git push -q origin main",
                remote.display()
            ),
        );
        remote
    }
}

#[test]
fn review_lists_and_rejects_files() {
    let fx = Fx::new();
    fx.gmux_ok(&["rv", "x", "-A", &fx.agent("both.sh")]);
    let s = fx.wait_status("rv-", "done");
    let id = id_of(&s);
    let list = fx.gmux_ok(&["review", &id, "--list"]);
    assert!(
        list.contains("committed.txt") && list.contains("file.txt"),
        "{list}"
    );

    fx.gmux_ok(&[
        "review",
        &id,
        "--reject",
        "committed.txt",
        "--reject",
        "file.txt",
    ]);
    let wt = PathBuf::from(s["worktree"].as_str().unwrap());
    assert!(!wt.join("committed.txt").exists(), "added file removed");
    assert_eq!(
        std::fs::read_to_string(wt.join("file.txt")).unwrap(),
        "base\n"
    );
    assert!(fx
        .gmux_ok(&["review", &id, "--list"])
        .contains("no changes"));
    let o = fx.gmux(&["review", &id, "--reject", "nope.txt"]);
    assert!(!o.status.success());
}

#[test]
fn finish_paths_takes_only_the_named_files_and_keeps_the_session() {
    let fx = Fx::new();
    fx.gmux_ok(&["pt", "x", "-A", &fx.agent("both.sh")]);
    let s = fx.wait_status("pt-", "done");
    fx.gmux_ok(&["finish", &id_of(&s), "--paths", "committed.txt"]);
    assert!(fx.repo.join("committed.txt").exists());
    assert_eq!(
        std::fs::read_to_string(fx.repo.join("file.txt")).unwrap(),
        "base\n"
    );
    assert_eq!(fx.sessions().len(), 1, "session kept for further review");
}

#[test]
fn rebase_lands_on_top_of_moved_base_without_merge_commits() {
    let fx = Fx::new();
    fx.gmux_ok(&["rb", "RB", "-A", &fx.agent("ok.sh")]);
    let s = fx.wait_status("rb-", "done");
    sh(
        &fx.repo,
        "echo moved > moved.txt && git add -A && git commit -qm 'base moved'",
    );
    fx.gmux_ok(&["finish", &id_of(&s), "--merge", "--rebase"]);
    assert!(fx.repo.join("moved.txt").exists() && fx.repo.join("agent-output.txt").exists());
    let merges = fx.git(&fx.repo, &["rev-list", "--merges", "--count", "HEAD"]);
    assert_eq!(merges, "0", "rebase + fast-forward leaves linear history");
}

#[test]
fn finish_pr_pushes_and_opens_a_pull_request() {
    let fx = Fx::new();
    let log = fx.fake_gh();
    let remote = fx.add_remote();
    fx.gmux_ok(&[
        "feat",
        "Add the feature\n\nDetails here",
        "-A",
        &fx.agent("ok.sh"),
    ]);
    let s = fx.wait_status("feat-", "done");
    let o = fx.gmux(&["finish", &id_of(&s), "--pr", "--draft"]);
    assert!(o.status.success(), "{}{}", out(&o), err(&o));
    let gh = std::fs::read_to_string(&log).unwrap();
    assert!(gh.contains("pr create"), "{gh}");
    assert!(gh.contains(&format!("--head gmux-{}", id_of(&s))), "{gh}");
    assert!(gh.contains("--title Add the feature"), "{gh}");
    assert!(gh.contains("--draft") && gh.contains("--base main"), "{gh}");
    let refs = fx.git(&remote, &["branch", "--list"]);
    assert!(refs.contains(&format!("gmux-{}", id_of(&s))), "{refs}");
    assert_eq!(fx.sessions().len(), 1, "session stays until the PR lands");
}

#[test]
fn issue_and_review_pr_build_prompts_from_github() {
    let fx = Fx::new();
    fx.fake_gh();
    fx.add_remote();
    fx.gmux_ok(&["issue", "12", "-A", &fx.agent("ok.sh")]);
    let s = fx.wait_status("issue-12-", "done");
    let out_text = agent_output(&s);
    assert!(
        out_text.starts_with("Resolve GitHub issue #12: Crash on start"),
        "{out_text}"
    );

    // A pull request head that exists only on the remote.
    sh(&fx.repo, "git checkout -q -b pr-src && echo pr > pr.txt && git add -A && git commit -qm pr && git push -q origin HEAD:refs/pull/5/head && git checkout -q main");
    fx.gmux_ok(&["review-pr", "5", "-A", &fx.agent("ok.sh")]);
    let s = fx.wait_status("pr-5-", "done");
    assert!(agent_output(&s).starts_with("Review pull request #5: Add thing"));
    assert!(
        PathBuf::from(s["worktree"].as_str().unwrap())
            .join("pr.txt")
            .exists(),
        "the PR's code is checked out in the worktree"
    );
}

// ---------------------------------------------------------------------------
// Git depth: checkpoints, provenance, sparse worktrees, submodules, helpers
// ---------------------------------------------------------------------------

fn wt_of(s: &Value) -> PathBuf {
    PathBuf::from(s["worktree"].as_str().unwrap())
}

#[test]
fn checkpoints_snapshot_without_touching_the_branch_and_undo_is_undoable() {
    let fx = Fx::new();
    fx.gmux_ok(&["ck", "first", "-A", &fx.agent("dirty.sh")]);
    let s = fx.wait_status("ck-", "done");
    let id = id_of(&s);
    let wt = wt_of(&s);
    let head_before = fx.git(&wt, &["rev-parse", "HEAD"]);

    // The agent's exit already took one automatic checkpoint.
    assert!(fx.gmux_ok(&["checkpoints", &id]).contains("agent exited"));
    std::fs::write(wt.join("agent-output.txt"), "second").unwrap();
    std::fs::write(wt.join("extra.txt"), "new file").unwrap();
    fx.gmux_ok(&["checkpoint", &id, "-m", "mid-way"]);
    assert_eq!(
        fx.git(&wt, &["rev-parse", "HEAD"]),
        head_before,
        "branch untouched"
    );
    assert!(fx.git(&wt, &["log", "--oneline"]).lines().count() == 1);

    std::fs::write(wt.join("agent-output.txt"), "third").unwrap();
    std::fs::remove_file(wt.join("extra.txt")).unwrap();
    // Newest checkpoint is "mid-way".
    fx.gmux_ok(&["undo", &id]);
    assert_eq!(
        std::fs::read_to_string(wt.join("agent-output.txt")).unwrap(),
        "second"
    );
    assert!(wt.join("extra.txt").exists(), "deleted file restored");

    // The undo saved the state it replaced ("third"), so it can be undone.
    let list = fx.gmux_ok(&["checkpoints", &id]);
    assert!(list.contains("before undo"), "{list}");
    fx.gmux_ok(&["undo", &id, "1"]);
    assert_eq!(
        std::fs::read_to_string(wt.join("agent-output.txt")).unwrap(),
        "third"
    );
    assert!(!wt.join("extra.txt").exists());
}

#[test]
fn undo_can_rewind_commits_the_agent_made_after_a_checkpoint() {
    let fx = Fx::new();
    fx.gmux_ok(&["rw", "v1", "-A", &fx.agent("dirty.sh")]);
    let s = fx.wait_status("rw-", "done");
    let id = id_of(&s);
    let wt = wt_of(&s);
    let base = s["base_commit"].as_str().unwrap().to_string();
    fx.gmux_ok(&["checkpoint", &id, "-m", "before commit"]);
    sh(&wt, "git add -A && git commit -qm 'agent commit'");
    assert_ne!(fx.git(&wt, &["rev-parse", "HEAD"]), base);
    fx.gmux_ok(&["undo", &id, "1"]);
    assert_eq!(fx.git(&wt, &["rev-parse", "HEAD"]), base, "commit rewound");
    assert_eq!(
        std::fs::read_to_string(wt.join("agent-output.txt")).unwrap(),
        "v1"
    );
}

#[test]
fn checkpoint_refs_are_removed_with_the_session() {
    let fx = Fx::new();
    fx.gmux_ok(&["gone", "x", "-A", &fx.agent("dirty.sh")]);
    let s = fx.wait_status("gone-", "done");
    assert!(!fx
        .git(&fx.repo, &["for-each-ref", "refs/gmux/ckpt/"])
        .is_empty());
    fx.gmux_ok(&["kill", &id_of(&s), "--yes"]);
    assert!(fx
        .git(&fx.repo, &["for-each-ref", "refs/gmux/ckpt/"])
        .is_empty());
}

#[test]
fn provenance_is_recorded_in_notes_and_trailers() {
    let fx = Fx::new();
    fx.gmux_ok(&["prov", "Do the thing", "-A", &fx.agent("ok.sh")]);
    let s = fx.wait_status("prov-", "done");
    fx.gmux_ok(&["finish", &id_of(&s), "--merge"]);
    let note = fx.gmux_ok(&["provenance"]);
    assert!(
        note.contains(&format!("gmux-session: {}", id_of(&s))),
        "{note}"
    );
    assert!(note.contains("gmux-prompt: Do the thing"), "{note}");

    fx.gmux_ok(&["prov2", "x", "-A", &fx.agent("dirty.sh")]);
    let s = fx.wait_status("prov2-", "done");
    fx.gmux_ok(&["finish", &id_of(&s), "--merge"]);
    let msg = fx.git(&fx.repo, &["log", "-1", "--format=%B"]);
    assert!(msg.contains("Gmux-Session: prov2-"), "{msg}");
}

#[test]
fn sparse_worktrees_keep_only_the_requested_directories() {
    let fx = Fx::new();
    sh(
        &fx.repo,
        "mkdir a b && echo a > a/x.txt && echo b > b/y.txt && git add -A && git commit -qm dirs",
    );
    fx.gmux_ok(&["sp", "x", "-A", &fx.agent("dirty.sh"), "--sparse", "a"]);
    let s = fx.wait_status("sp-", "done");
    let wt = wt_of(&s);
    assert!(wt.join("a/x.txt").exists());
    assert!(
        !wt.join("b/y.txt").exists(),
        "b/ is not checked out in the worktree"
    );
    assert!(
        fx.repo.join("b/y.txt").exists(),
        "main checkout is unaffected"
    );
}

#[test]
fn submodules_are_initialised_in_new_worktrees() {
    let fx = Fx::new();
    let sub = fx.root.join("subrepo");
    std::fs::create_dir_all(&sub).unwrap();
    sh(
        &sub,
        "git init -q -b main && echo s > s.txt && git add -A && git commit -qm sub",
    );
    let allow = |c: &mut Command| {
        c.env("GIT_CONFIG_COUNT", "1")
            .env("GIT_CONFIG_KEY_0", "protocol.file.allow")
            .env("GIT_CONFIG_VALUE_0", "always");
    };
    let mut add = Command::new("git");
    add.current_dir(&fx.repo).args([
        "submodule",
        "add",
        "-q",
        sub.to_str().unwrap(),
        "vendor/sub",
    ]);
    allow(&mut add);
    assert!(add.status().unwrap().success());
    sh(&fx.repo, "git commit -qm 'add submodule'");

    let mut c = fx.cmd_in(&fx.repo);
    allow(&mut c);
    let o = c
        .args(["sm", "x", "-A", &fx.agent("dirty.sh")])
        .output()
        .unwrap();
    assert!(o.status.success(), "{}{}", out(&o), err(&o));
    let s = fx.wait_status("sm-", "done");
    assert!(wt_of(&s).join("vendor/sub/s.txt").exists());
}

#[test]
fn git_revert_cherry_pick_and_fixup() {
    let fx = Fx::new();
    sh(&fx.repo, "echo one > one.txt && git add -A && git commit -qm one && echo two > two.txt && git add -A && git commit -qm two");
    fx.gmux_ok(&["git", "revert", "HEAD"]);
    assert!(!fx.repo.join("two.txt").exists());
    assert!(fx
        .git(&fx.repo, &["log", "-1", "--format=%s"])
        .starts_with("Revert"));

    sh(&fx.repo, "git checkout -q -b side && echo s > side.txt && git add -A && git commit -qm side && git checkout -q main");
    let side = fx.git(&fx.repo, &["rev-parse", "side"]);
    fx.gmux_ok(&["git", "cherry-pick", &side]);
    assert!(fx.repo.join("side.txt").exists());

    let one = fx.git(&fx.repo, &["log", "--format=%H", "--grep=^one$"]);
    std::fs::write(fx.repo.join("one.txt"), "one fixed").unwrap();
    sh(&fx.repo, "git add one.txt");
    let before = fx.git(&fx.repo, &["rev-list", "--count", "HEAD"]);
    fx.gmux_ok(&["git", "fixup", &one, "--squash"]);
    let after = fx.git(&fx.repo, &["rev-list", "--count", "HEAD"]);
    assert_eq!(
        before, after,
        "the fixup commit was squashed into its target"
    );
    assert_eq!(
        std::fs::read_to_string(fx.repo.join("one.txt")).unwrap(),
        "one fixed"
    );
}

// ---------------------------------------------------------------------------
// Isolation: secrets, ports, shared caches, gc, sandbox
// ---------------------------------------------------------------------------

#[test]
fn secret_scan_blocks_merge_until_allowed() {
    let fx = Fx::new();
    fx.gmux_ok(&["leaky", "x", "-A", &fx.agent("leak.sh")]);
    let s = fx.wait_status("leaky-", "done");
    let id = id_of(&s);
    let o = fx.gmux(&["finish", &id, "--merge"]);
    assert!(!o.status.success());
    assert!(
        err(&o).contains("AWS access key") && err(&o).contains("cfg.txt:1"),
        "{}",
        err(&o)
    );
    assert!(!err(&o).contains("EXAMPLE"), "findings are redacted");
    assert!(!fx.repo.join("cfg.txt").exists());
    assert!(!fx.gmux(&["scan", &id]).status.success());

    fx.gmux_ok(&["finish", &id, "--merge", "--allow-secrets"]);
    assert!(fx.repo.join("cfg.txt").exists());
}

#[test]
fn every_session_gets_its_own_port() {
    let fx = Fx::new();
    fx.write_repo_config(r#"{"port_base": 41350}"#);
    fx.gmux_ok(&["ports", "x", "-A", &fx.agent("port.sh"), "-a", "2"]);
    let mut seen = Vec::new();
    for s in fx.sessions() {
        let s = fx.wait_status(&id_of(&s), "done");
        let port = s["port"].as_u64().unwrap();
        assert!((41350..43350).contains(&port));
        let written = std::fs::read_to_string(wt_of(&s).join("port.txt")).unwrap();
        assert_eq!(written, port.to_string());
        seen.push(port);
    }
    seen.sort();
    seen.dedup();
    assert_eq!(seen.len(), 2, "ports are distinct");
}

#[test]
fn shared_directories_are_cloned_or_linked_but_only_when_ignored() {
    let fx = Fx::new();
    sh(
        &fx.repo,
        "printf 'deps/\\ndeps2\\n' > .gitignore && git add -A && git commit -qm ignore && \
         mkdir deps deps2 plain && echo lib > deps/lib.txt && echo lib2 > deps2/lib.txt && echo p > plain/p.txt",
    );
    fx.write_repo_config(r#"{"provision": {"share": ["deps", "deps2:symlink", "plain"]}}"#);
    let o = fx.gmux(&["sh", "x", "-A", &fx.agent("dirty.sh")]);
    assert!(o.status.success(), "{}{}", out(&o), err(&o));
    assert!(err(&o).contains("not sharing 'plain'"), "{}", err(&o));
    let s = fx.wait_status("sh-", "done");
    let wt = wt_of(&s);
    assert_eq!(
        std::fs::read_to_string(wt.join("deps/lib.txt")).unwrap(),
        "lib\n"
    );
    assert!(!std::fs::symlink_metadata(wt.join("deps"))
        .unwrap()
        .file_type()
        .is_symlink());
    assert!(std::fs::symlink_metadata(wt.join("deps2"))
        .unwrap()
        .file_type()
        .is_symlink());
    assert!(!wt.join("plain").exists());
    // Shared directories are ignored, so they never end up in the auto-commit.
    fx.gmux_ok(&["finish", &id_of(&s), "--merge"]);
    assert!(fx
        .git(&fx.repo, &["ls-files"])
        .lines()
        .all(|f| !f.starts_with("deps")));
}

#[test]
fn gc_reports_and_prunes_only_what_is_safe() {
    let fx = Fx::new();
    fx.gmux_ok(&["empty", "x", "-A", "true"]);
    fx.wait_status("empty-", "done");
    fx.gmux_ok(&["work", "KEEP", "-A", &fx.agent("ok.sh")]);
    fx.wait_status("work-", "done");
    let logs = fx.home.join(".gmux/logs");
    std::fs::create_dir_all(&logs).unwrap();
    std::fs::write(logs.join("ghost-deadbeef.log"), "old").unwrap();

    let t = fx.gmux_ok(&["gc"]);
    assert!(t.contains("no changes") && t.contains("1 log file"), "{t}");
    assert_eq!(fx.sessions().len(), 2, "gc without --prune removes nothing");

    let o = fx.gmux(&["gc", "--prune"]);
    assert!(!o.status.success(), "needs --yes without a terminal");
    fx.gmux_ok(&["gc", "--prune", "--yes"]);
    let left = fx.sessions();
    assert_eq!(left.len(), 1);
    assert!(
        id_of(&left[0]).starts_with("work-"),
        "unmerged work survives gc"
    );
    assert!(!logs.join("ghost-deadbeef.log").exists());
}

fn seatbelt_usable() -> bool {
    cfg!(target_os = "macos")
        && Command::new("sandbox-exec")
            .args(["-p", "(version 1)(allow default)", "true"])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
}

#[test]
fn sandbox_confines_writes_to_the_worktree() {
    if !seatbelt_usable() {
        eprintln!("skipped: sandbox-exec is not usable here");
        return;
    }
    let fx = Fx::new();
    let outside = fx.repo.join("escaped.txt");
    let outside_s = outside.display().to_string();

    fx.gmux_ok(&["free", &outside_s, "-A", &fx.agent("escape.sh")]);
    fx.wait_status("free-", "done");
    assert!(
        outside.exists(),
        "without a sandbox the agent can write anywhere"
    );
    std::fs::remove_file(&outside).unwrap();

    fx.gmux_ok(&[
        "boxed",
        &outside_s,
        "-A",
        &fx.agent("escape.sh"),
        "--sandbox",
    ]);
    let s = fx.wait_status("boxed-", "failed");
    assert!(
        !outside.exists(),
        "the sandbox blocked the write outside the worktree"
    );
    assert_eq!(
        std::fs::read_to_string(wt_of(&s).join("inside.txt")).unwrap(),
        "inside\n"
    );
    assert_eq!(s["sandbox"], true);
}

#[test]
fn sandbox_flag_fails_early_when_unavailable() {
    let fx = Fx::new();
    fx.write_repo_config(r#"{"sandbox": {"mode": "nonsense"}}"#);
    let o = fx.gmux(&["nb", "x", "-A", "true", "--sandbox"]);
    assert!(!o.status.success());
    assert!(err(&o).contains("unknown sandbox mode"), "{}", err(&o));
    assert!(fx.sessions().is_empty(), "nothing was created");
}

#[test]
fn symlink_share_is_refused_when_the_ignore_pattern_would_not_cover_it() {
    let fx = Fx::new();
    sh(
        &fx.repo,
        "printf 'cache/\\n' > .gitignore && git add -A && git commit -qm ignore && mkdir cache && echo c > cache/c.txt",
    );
    fx.write_repo_config(r#"{"provision": {"share": ["cache:symlink"]}}"#);
    let o = fx.gmux(&["lk", "x", "-A", &fx.agent("dirty.sh")]);
    assert!(o.status.success(), "{}{}", out(&o), err(&o));
    assert!(err(&o).contains("not linking 'cache'"), "{}", err(&o));
    let s = fx.wait_status("lk-", "done");
    assert!(std::fs::symlink_metadata(wt_of(&s).join("cache")).is_err());
}

// ---------------------------------------------------------------------------
// Workflow: tile, restore, path/open/prompt/shell-init, remote
// ---------------------------------------------------------------------------

#[test]
fn tile_shows_every_running_session_in_one_window() {
    let fx = Fx::new();
    fx.gmux_ok(&["t", "x", "-A", &fx.agent("sleep.sh"), "-a", "3"]);
    fx.gmux_ok(&["tile"]);
    let wins = fx.tmux(&["list-windows", "-a", "-F", "#{window_name} #{window_panes}"]);
    assert!(wins.lines().any(|l| l == "gmux-tile 3"), "{wins}");
    // Re-running replaces the window rather than adding another.
    fx.gmux_ok(&["tile"]);
    let wins = fx.tmux(&["list-windows", "-a", "-F", "#{window_name}"]);
    assert_eq!(wins.lines().filter(|l| *l == "gmux-tile").count(), 1);
}

#[test]
fn restore_brings_back_sessions_after_the_tmux_server_dies() {
    let fx = Fx::new();
    fx.gmux_ok(&["rs", "x", "-A", &fx.agent("sleep.sh")]);
    let id = id_of(&fx.sessions()[0]);
    fx.tmux(&["kill-server"]);
    let s = fx.wait_status("rs-", "lost");
    assert_eq!(id_of(&s), id);

    fx.gmux_ok(&["restore", "--all"]);
    let s = fx.wait_status("rs-", "running");
    assert_eq!(id_of(&s), id, "same session, same worktree");
    assert!(fx
        .tmux(&["list-panes", "-a", "-F", "#{pane_id}"])
        .contains(s["pane_id"].as_str().unwrap()));
    let o = fx.gmux(&["restore", "--all"]);
    assert!(out(&o).contains("nothing to restore"));
}

#[test]
fn path_open_prompt_and_shell_init() {
    let fx = Fx::new();
    fx.gmux_ok(&["nav", "x", "-A", &fx.agent("sleep.sh")]);
    let s = fx.sessions().remove(0);
    let wt = wt_of(&s);
    assert_eq!(
        fx.gmux_ok(&["path", &id_of(&s)]).trim(),
        wt.display().to_string()
    );

    fx.script_in_root(
        "ed.sh",
        "#!/bin/sh\nprintf '%s' \"$1\" > \"$(dirname \"$0\")/opened.txt\"\n",
    );
    let ed = fx.root.join("ed.sh");
    let _ = Command::new(&ed).arg("warm").output();
    fx.gmux_ok(&["open", &id_of(&s), "--editor", ed.to_str().unwrap()]);
    assert_eq!(
        std::fs::read_to_string(fx.root.join("opened.txt")).unwrap(),
        wt.display().to_string()
    );

    assert!(fx.gmux_ok(&["prompt"]).starts_with("[gmux ▶1"));
    let init = fx.gmux_ok(&["shell-init", "bash"]);
    assert!(
        init.contains("gcd()") && init.contains("completions bash"),
        "{init}"
    );
    assert!(!fx.gmux(&["shell-init", "tcsh"]).status.success());
    assert!(fx.gmux_ok(&["tmux-conf"]).contains("bind-key J"));
}

#[test]
fn remote_runs_gmux_over_ssh_with_safe_quoting() {
    let fx = Fx::new();
    let bin = fx.root.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let log = fx.root.join("ssh.log");
    {
        use std::os::unix::fs::PermissionsExt;
        let p = bin.join("ssh");
        std::fs::write(
            &p,
            format!(
                "#!/bin/sh\nfor a in \"$@\"; do echo \"arg:$a\" >> '{}'; done\n",
                log.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        let _ = Command::new(&p).output();
        let _ = std::fs::remove_file(&log);
    }
    fx.gmux_ok(&["remote", "me@box", "finish", "x y; rm -rf /", "--merge"]);
    let l = std::fs::read_to_string(&log).unwrap();
    assert!(l.contains("arg:-t") && l.contains("arg:me@box"), "{l}");
    let cmd = l.lines().find(|x| x.contains("gmux")).unwrap();
    assert!(
        cmd.contains("'x y; rm -rf /'"),
        "arguments are quoted for the remote shell: {cmd}"
    );
    assert!(cmd.contains("--merge"));
}

// ---------------------------------------------------------------------------
// Records, init, schema, man pages, MCP
// ---------------------------------------------------------------------------

#[test]
fn history_report_and_replay_outlive_the_session() {
    let fx = Fx::new();
    fx.gmux_ok(&["rec", "Add the widget", "-A", &fx.agent("ok.sh")]);
    let s = fx.wait_status("rec-", "done");
    let id = id_of(&s);

    let report = fx.gmux_ok(&["report", &id]);
    assert!(
        report.contains("# rec") && report.contains("Add the widget"),
        "{report}"
    );
    assert!(
        report.contains("agent-output.txt") && report.contains("1 commit(s)"),
        "{report}"
    );
    let file = fx.root.join("report.md");
    fx.gmux_ok(&["report", &id, "-o", file.to_str().unwrap()]);
    assert!(std::fs::read_to_string(&file).unwrap().contains(&id));

    fx.gmux_ok(&["finish", &id, "--merge"]);
    assert!(fx.sessions().is_empty());
    let h = fx.gmux_ok(&["history"]);
    assert!(h.contains(&id) && h.contains("merged"), "{h}");
    assert!(fx.gmux_ok(&["history", "widget"]).contains(&id));
    assert!(fx
        .gmux_ok(&["history", "nonexistent-term"])
        .contains("No finished"));
    let json: Value = serde_json::from_str(&fx.gmux_ok(&["history", "--json"])).unwrap();
    assert_eq!(json[0]["outcome"], "merged");

    // The recorded log is still readable once the pane and session are gone.
    let replay = fx.gmux_ok(&["replay", &id]);
    let _ = replay; // the ok.sh agent prints nothing; the lookup itself must succeed
    assert!(!fx.gmux(&["replay", "zzz-nope"]).status.success());
}

#[test]
fn init_detects_the_project_and_writes_config() {
    let fx = Fx::new();
    sh(
        &fx.repo,
        "printf '[package]\\nname=\"x\"\\n' > Cargo.toml && printf 'target/\\n' > .gitignore && mkdir target && git add -A && git commit -qm cargo",
    );
    let preview = fx.gmux_ok(&["init", "--print"]);
    assert!(
        preview.contains("cargo test") && preview.contains("\"target\""),
        "{preview}"
    );
    assert!(
        !fx.repo.join(".gmux/config.json").exists(),
        "--print writes nothing"
    );

    let o = fx.gmux(&["init"]);
    assert!(
        !o.status.success(),
        "asks questions: needs a terminal or --yes"
    );
    fx.gmux_ok(&["init", "--yes"]);
    let cfg: Value =
        serde_json::from_str(&std::fs::read_to_string(fx.repo.join(".gmux/config.json")).unwrap())
            .unwrap();
    assert_eq!(cfg["verify"][0], "cargo test");
    assert!(
        !fx.gmux(&["init", "--yes"]).status.success(),
        "refuses to overwrite"
    );
    fx.gmux_ok(&["init", "--yes", "--force"]);
    fx.gmux_ok(&["config", "check"]);
}

#[test]
fn schema_and_man_pages_are_generated() {
    let fx = Fx::new();
    let schema: Value = serde_json::from_str(&fx.gmux_ok(&["config", "schema"])).unwrap();
    assert!(schema["properties"]["verify"].is_object());
    let dir = fx.root.join("man");
    std::fs::create_dir_all(&dir).unwrap();
    fx.gmux_ok(&["man", "--dir", dir.to_str().unwrap()]);
    assert!(dir.join("gmux.1").exists() && dir.join("gmux-finish.1").exists());
    assert!(fx.gmux_ok(&["man"]).contains(".TH gmux"));
}

#[test]
fn mcp_server_drives_gmux_over_stdio() {
    use std::io::{BufRead, BufReader, Write};
    use std::process::Stdio;
    let fx = Fx::new();
    let mut child = fx
        .cmd_in(&fx.repo)
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut reader = BufReader::new(child.stdout.take().unwrap());
    let mut send = |v: &Value| {
        writeln!(stdin, "{v}").unwrap();
        stdin.flush().unwrap();
    };
    let mut recv = || -> Value {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    };
    macro_rules! call {
        ($v:expr $(,)?) => {{
            send(&$v);
            recv()
        }};
    }
    let init = call!(serde_json::json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}));
    assert_eq!(init["result"]["serverInfo"]["name"], "gmux");
    send(&serde_json::json!({"jsonrpc":"2.0","method":"notifications/initialized"}));
    let tools = call!(serde_json::json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}));
    assert!(tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .any(|t| t["name"] == "gmux_launch"));

    let launched = call!(
        serde_json::json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{
        "name":"gmux_launch","arguments":{"name":"viamcp","prompt":"from mcp","agent":fx.agent("ok.sh")}}}),
    );
    assert_eq!(launched["result"]["isError"], false, "{launched}");
    fx.wait_status("viamcp-", "done");

    let list = call!(
        serde_json::json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{
        "name":"gmux_list","arguments":{}}}),
    );
    let text = list["result"]["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("viamcp-"), "{text}");

    let refused = call!(
        serde_json::json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{
        "name":"gmux_finish","arguments":{"session":"viamcp","action":"discard"}}}),
    );
    assert_eq!(refused["result"]["isError"], true);
    assert_eq!(
        fx.sessions().len(),
        1,
        "discard without confirm=true changes nothing"
    );

    let merged = call!(
        serde_json::json!({"jsonrpc":"2.0","id":6,"method":"tools/call","params":{
        "name":"gmux_finish","arguments":{"session":"viamcp","action":"merge"}}}),
    );
    assert_eq!(merged["result"]["isError"], false, "{merged}");
    assert!(fx.sessions().is_empty());
    assert_eq!(
        std::fs::read_to_string(fx.repo.join("agent-output.txt")).unwrap(),
        "from mcp"
    );
    let _ = child.kill();
    let _ = child.wait();
}
