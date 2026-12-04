//! User-defined shell hooks fired on lifecycle events.
//!
//! Context is passed through environment variables (never spliced into the
//! command text), so `${SESSION_NAME}` in a hook behaves like any shell
//! variable and a hostile branch or session name cannot inject commands.

use crate::config::Config;
use crate::store::Session;
use crate::ui;
use crate::util::sh_with_timeout;
use std::path::Path;
use std::time::Duration;

pub const EVENTS: &[&str] = &[
    "session-start",
    "session-end",
    "session-merge",
    "session-discard",
    "session-waiting",
    "pane-create",
    "pane-kill",
    "window-create",
    "window-kill",
    "git-commit",
    "git-merge",
];

const HOOK_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Default, Clone)]
pub struct Context {
    pub session_id: String,
    pub session_name: String,
    pub worktree: String,
    pub branch: String,
    pub repo_root: String,
    pub pane_id: String,
    pub window_id: String,
    pub extra: Vec<(String, String)>,
}

impl Context {
    pub fn for_session(s: &Session) -> Context {
        Context {
            session_id: s.id.clone(),
            session_name: s.name.clone(),
            worktree: s.worktree.display().to_string(),
            branch: s.branch.clone(),
            repo_root: s.repo_root.display().to_string(),
            pane_id: s.pane_id.clone(),
            window_id: s.window_id.clone(),
            extra: Vec::new(),
        }
    }

    pub fn env(&self, event: &str) -> Vec<(String, String)> {
        let mut v = vec![
            ("GMUX_EVENT".to_string(), event.to_string()),
            ("SESSION_ID".to_string(), self.session_id.clone()),
            ("SESSION_NAME".to_string(), self.session_name.clone()),
            ("WORKTREE_PATH".to_string(), self.worktree.clone()),
            ("BRANCH_NAME".to_string(), self.branch.clone()),
            ("REPO_ROOT".to_string(), self.repo_root.clone()),
            ("PANE_ID".to_string(), self.pane_id.clone()),
            ("WINDOW_ID".to_string(), self.window_id.clone()),
        ];
        v.extend(self.extra.iter().cloned());
        v
    }
}

/// Run every hook registered for `event`. Failures are reported but never
/// abort the surrounding operation.
pub fn fire(cfg: &Config, event: &str, ctx: &Context) {
    let cwd = (!ctx.worktree.is_empty() && Path::new(&ctx.worktree).is_dir())
        .then(|| Path::new(&ctx.worktree));
    let env = ctx.env(event);
    for h in cfg.hooks.iter().filter(|h| h.event == event) {
        match sh_with_timeout(&h.command, cwd, &env, HOOK_TIMEOUT) {
            Ok((0, _)) => {}
            Ok((code, out)) => ui::warn(format!(
                "hook '{event}' exited {code}: {}",
                out.trim().lines().last().unwrap_or("")
            )),
            Err(e) => ui::warn(format!("hook '{event}' failed: {e}")),
        }
    }
}

/// Names in `cfg.hooks` that match no known event (likely typos).
pub fn unknown_events(cfg: &Config) -> Vec<String> {
    cfg.hooks
        .iter()
        .filter(|h| !EVENTS.contains(&h.event.as_str()))
        .map(|h| h.event.clone())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::HookSpec;

    #[test]
    fn hook_receives_env_and_not_injection() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out.txt");
        let mut cfg = Config::default();
        cfg.hooks.push(HookSpec {
            event: "session-start".into(),
            command: format!(
                "printf '%s' \"$SESSION_NAME\" > {}",
                crate::util::sh_quote(&out.display().to_string())
            ),
        });
        let ctx = Context {
            session_name: "x'; touch pwned; echo '".into(),
            ..Default::default()
        };
        fire(&cfg, "session-start", &ctx);
        assert_eq!(
            std::fs::read_to_string(&out).unwrap(),
            "x'; touch pwned; echo '"
        );
        assert!(!std::path::Path::new("pwned").exists());
    }

    #[test]
    fn only_matching_events_fire() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("m");
        let mut cfg = Config::default();
        cfg.hooks.push(HookSpec {
            event: "git-commit".into(),
            command: format!("touch {}", marker.display()),
        });
        fire(&cfg, "session-start", &Context::default());
        assert!(!marker.exists());
        fire(&cfg, "git-commit", &Context::default());
        assert!(marker.exists());
    }

    #[test]
    fn typo_detection() {
        let mut cfg = Config::default();
        cfg.hooks.push(HookSpec {
            event: "sesion-start".into(),
            command: "true".into(),
        });
        cfg.hooks.push(HookSpec {
            event: "git-merge".into(),
            command: "true".into(),
        });
        assert_eq!(unknown_events(&cfg), vec!["sesion-start".to_string()]);
    }
}
