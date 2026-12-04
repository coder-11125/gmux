//! Typed wrapper around the `tmux` CLI.
//!
//! * Every call passes an explicit argv — no shell interpolation anywhere.
//! * Windows/panes are always addressed by id (`@N` / `%N`), never by name or
//!   index, so renames and reorderings can't redirect a command.
//! * `GMUX_TMUX_SOCKET` selects a private tmux server (`tmux -L <name>`); the
//!   test-suite uses it to stay away from the developer's real tmux.

use crate::util::{capture, passthrough, run_ok};
use anyhow::{anyhow, bail, Context, Result};
use std::process::Command;

/// Field separator for `-F` formats. Plain ASCII because tmux escapes control
/// characters in format output.
const SEP: &str = "|~|";

pub const MIN_VERSION: (u32, u32) = (3, 2);

#[derive(Debug, Clone)]
pub struct Tmux {
    socket: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowInfo {
    pub session: String,
    pub id: String,
    pub index: u32,
    pub name: String,
    pub layout: String,
    pub panes: u32,
    pub active: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaneInfo {
    pub id: String,
    pub window_id: String,
    pub index: u32,
    pub width: u32,
    pub height: u32,
    pub command: String,
    pub path: String,
    pub title: String,
    pub active: bool,
    pub dead: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dir {
    Up,
    Down,
    Left,
    Right,
}

impl Dir {
    fn flag(self) -> &'static str {
        match self {
            Dir::Up => "-U",
            Dir::Down => "-D",
            Dir::Left => "-L",
            Dir::Right => "-R",
        }
    }
}

impl Tmux {
    pub fn from_env() -> Self {
        let socket = std::env::var("GMUX_TMUX_SOCKET")
            .ok()
            .filter(|s| !s.is_empty());
        Tmux { socket }
    }

    pub fn with_socket(name: &str) -> Self {
        Tmux {
            socket: Some(name.to_string()),
        }
    }

    fn cmd(&self) -> Command {
        let mut c = Command::new("tmux");
        if let Some(s) = &self.socket {
            c.arg("-L").arg(s);
        }
        // Never let a user's TMUX env point a private-socket call elsewhere.
        if self.socket.is_some() {
            c.env_remove("TMUX");
        }
        c
    }

    /// Run an arbitrary tmux subcommand and return its stdout.
    pub fn exec(&self, args: &[&str]) -> Result<String> {
        run_ok(self.cmd().args(args))
    }

    /// Environment variable assignments a child gmux needs to reach the same server.
    pub fn child_env(&self) -> Vec<(String, String)> {
        self.socket
            .iter()
            .map(|s| ("GMUX_TMUX_SOCKET".to_string(), s.clone()))
            .collect()
    }

    /// True when the current process runs inside the tmux server we talk to.
    pub fn inside(&self) -> bool {
        self.socket.is_none()
            && std::env::var_os("TMUX")
                .map(|v| !v.is_empty())
                .unwrap_or(false)
    }

    pub fn version() -> Result<(u32, u32)> {
        let o = capture(Command::new("tmux").arg("-V")).context("tmux is not installed")?;
        crate::git::parse_version(&o.stdout)
            .with_context(|| format!("cannot parse tmux version from {:?}", o.stdout))
    }

    pub fn server_running(&self) -> bool {
        capture(self.cmd().args(["list-sessions"]))
            .map(|o| o.ok())
            .unwrap_or(false)
    }

    pub fn has_session(&self, name: &str) -> bool {
        capture(
            self.cmd()
                .args(["has-session", "-t"])
                .arg(format!("={name}")),
        )
        .map(|o| o.ok())
        .unwrap_or(false)
    }

    /// Name of the session the current client is attached to (inside tmux only).
    pub fn current_session(&self) -> Option<String> {
        if !self.inside() {
            return None;
        }
        self.exec(&["display-message", "-p", "#{session_name}"])
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    }

    pub fn current_pane(&self) -> Result<String> {
        if !self.inside() {
            bail!("not inside tmux");
        }
        Ok(self
            .exec(&["display-message", "-p", "#{pane_id}"])?
            .trim()
            .to_string())
    }

    pub fn current_window(&self) -> Result<String> {
        if !self.inside() {
            bail!("not inside tmux");
        }
        Ok(self
            .exec(&["display-message", "-p", "#{window_id}"])?
            .trim()
            .to_string())
    }

    /// Ensure a detached session exists (used when gmux runs outside tmux).
    pub fn ensure_session(&self, name: &str, dir: &std::path::Path) -> Result<()> {
        if self.has_session(name) {
            return Ok(());
        }
        run_ok(
            self.cmd()
                .args(["new-session", "-d", "-s", name, "-c"])
                .arg(dir),
        )
        .map(|_| ())
    }

    /// Create a window running `argv` directly (no shell) with extra env.
    /// Returns `(window_id, pane_id)`.
    pub fn new_window(
        &self,
        session: &str,
        dir: &std::path::Path,
        name: &str,
        env: &[(String, String)],
        argv: &[String],
    ) -> Result<(String, String)> {
        let mut c = self.cmd();
        c.args(["new-window", "-d", "-P", "-F"])
            .arg(format!("#{{window_id}}{SEP}#{{pane_id}}"))
            .arg("-t")
            .arg(format!("={session}:"))
            .arg("-c")
            .arg(dir)
            .arg("-n")
            .arg(name);
        for (k, v) in env {
            c.arg("-e").arg(format!("{k}={v}"));
        }
        if !argv.is_empty() {
            c.arg("--").args(argv);
        }
        let out = run_ok(&mut c)?;
        parse_pair(&out)
    }

    /// Split an existing pane, running `argv` in the new pane. Returns the new pane id.
    pub fn split_window(
        &self,
        target_pane: &str,
        dir: &std::path::Path,
        horizontal: bool,
        size: Option<&str>,
        env: &[(String, String)],
        argv: &[String],
    ) -> Result<String> {
        let mut c = self.cmd();
        c.args(["split-window", "-d", "-P", "-F", "#{pane_id}"])
            .arg(if horizontal { "-h" } else { "-v" })
            .arg("-t")
            .arg(target_pane)
            .arg("-c")
            .arg(dir);
        if let Some(sz) = size {
            c.arg("-l").arg(sz);
        }
        for (k, v) in env {
            c.arg("-e").arg(format!("{k}={v}"));
        }
        if !argv.is_empty() {
            c.arg("--").args(argv);
        }
        Ok(run_ok(&mut c)?.trim().to_string())
    }

    /// Replace whatever runs in a pane with `argv` (same pane id, same window).
    pub fn respawn_pane(
        &self,
        pane_id: &str,
        dir: &std::path::Path,
        env: &[(String, String)],
        argv: &[String],
    ) -> Result<()> {
        let mut c = self.cmd();
        c.args(["respawn-pane", "-k", "-t", pane_id, "-c"]).arg(dir);
        for (k, v) in env {
            c.arg("-e").arg(format!("{k}={v}"));
        }
        if !argv.is_empty() {
            c.arg("--").args(argv);
        }
        run_ok(&mut c).map(|_| ())
    }

    pub fn pane_exists(&self, pane_id: &str) -> bool {
        self.all_pane_ids()
            .map(|v| v.iter().any(|p| p == pane_id))
            .unwrap_or(false)
    }

    /// Every live pane id on the server (empty when no server is running).
    pub fn all_pane_ids(&self) -> Result<Vec<String>> {
        let o = capture(self.cmd().args(["list-panes", "-a", "-F", "#{pane_id}"]))?;
        if !o.ok() {
            return Ok(Vec::new());
        }
        Ok(o.stdout.lines().map(str::to_string).collect())
    }

    pub fn window_exists(&self, window_id: &str) -> bool {
        capture(
            self.cmd()
                .args(["display-message", "-p", "-t", window_id, "#{window_id}"]),
        )
        .map(|o| o.ok() && o.stdout.trim() == window_id)
        .unwrap_or(false)
    }

    pub fn list_windows(&self, session: Option<&str>) -> Result<Vec<WindowInfo>> {
        let fmt = format!(
            "#{{session_name}}{SEP}#{{window_id}}{SEP}#{{window_index}}{SEP}#{{window_name}}{SEP}#{{window_layout}}{SEP}#{{window_panes}}{SEP}#{{window_active}}"
        );
        let mut c = self.cmd();
        match session {
            Some(s) => c.args(["list-windows", "-t"]).arg(format!("={s}")),
            None => c.args(["list-windows", "-a"]),
        };
        c.arg("-F").arg(&fmt);
        let o = capture(&mut c)?;
        if !o.ok() {
            return Ok(Vec::new());
        }
        Ok(o.stdout.lines().filter_map(parse_window).collect())
    }

    pub fn list_panes(&self, window_id: Option<&str>) -> Result<Vec<PaneInfo>> {
        let fmt = format!(
            "#{{pane_id}}{SEP}#{{window_id}}{SEP}#{{pane_index}}{SEP}#{{pane_width}}{SEP}#{{pane_height}}{SEP}#{{pane_current_command}}{SEP}#{{pane_current_path}}{SEP}#{{pane_title}}{SEP}#{{pane_active}}{SEP}#{{pane_dead}}"
        );
        let mut c = self.cmd();
        match window_id {
            Some(w) => c.args(["list-panes", "-t", w]),
            None => c.args(["list-panes", "-a"]),
        };
        c.arg("-F").arg(&fmt);
        let o = capture(&mut c)?;
        if !o.ok() {
            return Ok(Vec::new());
        }
        Ok(o.stdout.lines().filter_map(parse_pane).collect())
    }

    pub fn kill_window(&self, window_id: &str) -> Result<()> {
        self.exec(&["kill-window", "-t", window_id]).map(|_| ())
    }

    pub fn kill_pane(&self, pane_id: &str) -> Result<()> {
        self.exec(&["kill-pane", "-t", pane_id]).map(|_| ())
    }

    pub fn rename_window(&self, window_id: &str, name: &str) -> Result<()> {
        self.exec(&["rename-window", "-t", window_id, name])
            .map(|_| ())
    }

    pub fn rename_session(&self, session: &str, name: &str) -> Result<()> {
        self.exec(&["rename-session", "-t", &format!("={session}"), name])
            .map(|_| ())
    }

    pub fn set_pane_title(&self, pane_id: &str, title: &str) -> Result<()> {
        self.exec(&["select-pane", "-t", pane_id, "-T", title])
            .map(|_| ())
    }

    pub fn select_window(&self, window_id: &str) -> Result<()> {
        self.exec(&["select-window", "-t", window_id]).map(|_| ())
    }

    pub fn select_pane(&self, pane_id: &str) -> Result<()> {
        self.exec(&["select-pane", "-t", pane_id]).map(|_| ())
    }

    pub fn select_pane_dir(&self, dir: Dir) -> Result<()> {
        self.exec(&["select-pane", dir.flag()]).map(|_| ())
    }

    pub fn select_layout(&self, window_id: &str, layout: &str) -> Result<()> {
        self.exec(&["select-layout", "-t", window_id, layout])
            .map(|_| ())
    }

    pub fn swap_windows(&self, a: &str, b: &str) -> Result<()> {
        self.exec(&["swap-window", "-s", a, "-t", b]).map(|_| ())
    }

    pub fn swap_panes(&self, a: &str, b: &str) -> Result<()> {
        self.exec(&["swap-pane", "-s", a, "-t", b]).map(|_| ())
    }

    pub fn resize_pane(&self, pane_id: &str, dir: Dir, amount: u32) -> Result<()> {
        self.exec(&[
            "resize-pane",
            "-t",
            pane_id,
            dir.flag(),
            &amount.to_string(),
        ])
        .map(|_| ())
    }

    pub fn zoom_pane(&self, pane_id: &str) -> Result<()> {
        self.exec(&["resize-pane", "-t", pane_id, "-Z"]).map(|_| ())
    }

    /// Move a pane into its own window; returns the new window id.
    pub fn break_pane(&self, pane_id: &str, name: Option<&str>) -> Result<String> {
        let mut c = self.cmd();
        c.args([
            "break-pane",
            "-d",
            "-P",
            "-F",
            "#{window_id}",
            "-s",
            pane_id,
        ]);
        if let Some(n) = name {
            c.arg("-n").arg(n);
        }
        Ok(run_ok(&mut c)?.trim().to_string())
    }

    pub fn join_pane(&self, src: &str, dst: &str, horizontal: bool) -> Result<()> {
        self.exec(&[
            "join-pane",
            "-d",
            if horizontal { "-h" } else { "-v" },
            "-s",
            src,
            "-t",
            dst,
        ])
        .map(|_| ())
    }

    pub fn set_synchronize(&self, window_id: &str, on: bool) -> Result<()> {
        self.exec(&[
            "set-window-option",
            "-t",
            window_id,
            "synchronize-panes",
            if on { "on" } else { "off" },
        ])
        .map(|_| ())
    }

    /// Type literal text into a pane, optionally followed by Enter.
    pub fn send_text(&self, pane_id: &str, text: &str, enter: bool) -> Result<()> {
        // `-l` sends the text literally (no key-name interpretation);
        // `--` stops a leading '-' in the text being parsed as a flag.
        run_ok(
            self.cmd()
                .args(["send-keys", "-t", pane_id, "-l", "--", text]),
        )?;
        if enter {
            self.exec(&["send-keys", "-t", pane_id, "Enter"])?;
        }
        Ok(())
    }

    pub fn capture_pane(&self, pane_id: &str, lines: u32) -> Result<String> {
        let start = format!("-{lines}");
        self.exec(&["capture-pane", "-p", "-J", "-t", pane_id, "-S", &start])
    }

    /// Pipe everything the pane prints to `shell_command` (appending).
    pub fn pipe_pane(&self, pane_id: &str, shell_command: &str) -> Result<()> {
        self.exec(&["pipe-pane", "-o", "-t", pane_id, shell_command])
            .map(|_| ())
    }

    pub fn set_option(&self, global: bool, name: &str, value: &str) -> Result<()> {
        let mut c = self.cmd();
        c.arg("set-option");
        if global {
            c.arg("-g");
        }
        c.arg(name).arg(value);
        run_ok(&mut c).map(|_| ())
    }

    pub fn bind_key(&self, key: &str, command: &[String]) -> Result<()> {
        run_ok(self.cmd().args(["bind-key", key]).args(command)).map(|_| ())
    }

    pub fn display_popup(&self, argv: &[String], width: &str, height: &str) -> Result<()> {
        if !self.inside() {
            bail!("popups need a tmux client; run inside tmux");
        }
        let status = self
            .cmd()
            .args(["display-popup", "-E", "-w", width, "-h", height])
            .args(argv)
            .status()?;
        if !status.success() {
            return Err(anyhow!("display-popup failed"));
        }
        Ok(())
    }

    pub fn detach_client(&self, session: Option<&str>) -> Result<()> {
        let mut c = self.cmd();
        c.arg("detach-client");
        if let Some(s) = session {
            c.arg("-s").arg(format!("={s}"));
        }
        run_ok(&mut c).map(|_| ())
    }

    /// Attach the terminal to `session`, focusing `window_id` first.
    pub fn attach(&self, session: &str, window_id: Option<&str>, read_only: bool) -> Result<()> {
        if let Some(w) = window_id {
            let _ = self.select_window(w);
        }
        let target = format!("={session}");
        let code = if self.inside() {
            passthrough(self.cmd().args(["switch-client", "-t"]).arg(&target))?
        } else {
            let mut c = self.cmd();
            c.args(["attach-session", "-t"]).arg(&target);
            if read_only {
                c.arg("-r");
            }
            passthrough(&mut c)?
        };
        if code != 0 {
            bail!("tmux could not attach to session '{session}'");
        }
        Ok(())
    }

    pub fn kill_server(&self) {
        let _ = capture(self.cmd().arg("kill-server"));
    }
}

fn parse_pair(s: &str) -> Result<(String, String)> {
    let line = s.trim();
    let (a, b) = line
        .split_once(SEP)
        .ok_or_else(|| anyhow!("unexpected tmux output: {line:?}"))?;
    Ok((a.to_string(), b.to_string()))
}

pub fn parse_window(line: &str) -> Option<WindowInfo> {
    let f: Vec<&str> = line.split(SEP).collect();
    if f.len() != 7 {
        return None;
    }
    Some(WindowInfo {
        session: f[0].to_string(),
        id: f[1].to_string(),
        index: f[2].parse().ok()?,
        name: f[3].to_string(),
        layout: f[4].to_string(),
        panes: f[5].parse().ok()?,
        active: f[6] == "1",
    })
}

pub fn parse_pane(line: &str) -> Option<PaneInfo> {
    let f: Vec<&str> = line.split(SEP).collect();
    if f.len() != 10 {
        return None;
    }
    Some(PaneInfo {
        id: f[0].to_string(),
        window_id: f[1].to_string(),
        index: f[2].parse().ok()?,
        width: f[3].parse().ok()?,
        height: f[4].parse().ok()?,
        command: f[5].to_string(),
        path: f[6].to_string(),
        title: f[7].to_string(),
        active: f[8] == "1",
        dead: f[9] == "1",
    })
}

pub const LAYOUTS: &[&str] = &[
    "even-horizontal",
    "even-vertical",
    "main-horizontal",
    "main-vertical",
    "tiled",
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_window_line() {
        let w = parse_window("work|~|@3|~|1|~|editor|~|b25f,80x24,0,0,3|~|2|~|1").unwrap();
        assert_eq!(w.id, "@3");
        assert_eq!(w.index, 1);
        assert_eq!(w.panes, 2);
        assert!(w.active);
        assert!(parse_window("garbage").is_none());
    }

    #[test]
    fn parses_pane_line() {
        let p = parse_pane("%7|~|@3|~|0|~|80|~|24|~|zsh|~|/tmp|~|title|~|0|~|0").unwrap();
        assert_eq!(p.id, "%7");
        assert_eq!((p.width, p.height), (80, 24));
        assert_eq!(p.command, "zsh");
        assert!(!p.active && !p.dead);
    }

    #[test]
    fn pair_parsing() {
        assert_eq!(parse_pair("@1|~|%2\n").unwrap(), ("@1".into(), "%2".into()));
        assert!(parse_pair("nope").is_err());
    }

    #[test]
    fn socket_env_is_passed_to_children() {
        let t = Tmux::with_socket("x");
        assert_eq!(
            t.child_env(),
            vec![("GMUX_TMUX_SOCKET".to_string(), "x".to_string())]
        );
        assert!(!t.inside());
    }
}
