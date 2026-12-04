//! The verify gate: commands that must pass in a session's worktree before
//! its work may be merged.

use crate::config::Config;
use crate::hooks::Context;
use crate::store::Session;
use crate::ui;
use crate::util::sh_with_timeout;
use anyhow::Result;
use std::time::Duration;

const VERIFY_TIMEOUT: Duration = Duration::from_secs(30 * 60);

#[derive(Debug, Clone)]
pub struct Outcome {
    pub ok: bool,
    pub failed_cmd: Option<String>,
    pub output: String,
}

/// Run every verify command in order, stopping at the first failure.
pub fn run(cfg: &Config, s: &Session) -> Result<Outcome> {
    let env = Context::for_session(s).env("verify");
    for cmd in &cfg.verify {
        ui::tag("verify", format!("{}: {cmd}", s.id));
        let (code, out) = match sh_with_timeout(cmd, Some(&s.worktree), &env, VERIFY_TIMEOUT) {
            Ok(r) => r,
            Err(e) => (124, format!("{e}")),
        };
        if code != 0 {
            return Ok(Outcome {
                ok: false,
                failed_cmd: Some(cmd.clone()),
                output: tail(&out, 60),
            });
        }
    }
    Ok(Outcome {
        ok: true,
        failed_cmd: None,
        output: String::new(),
    })
}

pub fn tail(text: &str, n: usize) -> String {
    let lines: Vec<&str> = text.trim_end().lines().collect();
    lines[lines.len().saturating_sub(n)..].join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::sample;

    #[test]
    fn passes_fails_and_stops_at_first_failure() {
        let d = tempfile::tempdir().unwrap();
        let mut s = sample("v-1", "v");
        s.worktree = d.path().to_path_buf();
        let mut cfg = Config {
            verify: vec![
                "true".into(),
                "echo bad >&2; exit 2".into(),
                "touch no".into(),
            ],
            ..Config::default()
        };
        let o = run(&cfg, &s).unwrap();
        assert!(!o.ok);
        assert_eq!(o.failed_cmd.as_deref(), Some("echo bad >&2; exit 2"));
        assert!(o.output.contains("bad"));
        assert!(!d.path().join("no").exists());
        cfg.verify = vec!["true".into()];
        assert!(run(&cfg, &s).unwrap().ok);
    }

    #[test]
    fn large_output_does_not_deadlock() {
        let d = tempfile::tempdir().unwrap();
        let mut s = sample("v-2", "v");
        s.worktree = d.path().to_path_buf();
        let cfg = Config {
            verify: vec!["yes xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx | head -c 500000".into()],
            ..Config::default()
        };
        assert!(run(&cfg, &s).unwrap().ok);
    }
}
