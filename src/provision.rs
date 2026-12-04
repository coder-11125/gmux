//! Prepare a fresh worktree: copy untracked config files (`.env` and friends),
//! then run user-defined setup commands.
//!
//! Unlike the old implementation this never guesses at a package manager;
//! dependency installs belong in `provision.commands` or `.gmux/provision.sh`.

use crate::config::Config;
use crate::ui;
use crate::util::sh_with_timeout;
use anyhow::{bail, Context, Result};
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

const SETUP_TIMEOUT: Duration = Duration::from_secs(600);

/// Expand `patterns` (globs relative to `root`) into relative file paths.
/// Patterns that escape the repo (`..`, absolute) are rejected.
pub fn expand_patterns(
    root: &Path,
    patterns: &[String],
    ignore: &[String],
) -> Result<Vec<PathBuf>> {
    let mut found: Vec<PathBuf> = Vec::new();
    let ignore_pats: Vec<glob::Pattern> = ignore
        .iter()
        .filter_map(|p| glob::Pattern::new(p).ok())
        .collect();
    for pat in patterns {
        let p = Path::new(pat);
        if p.is_absolute() || p.components().any(|c| matches!(c, Component::ParentDir)) {
            bail!("provision pattern '{pat}' must be relative and stay inside the repository");
        }
        let full = root.join(pat);
        let full = full.to_string_lossy();
        for entry in glob::glob(&full).with_context(|| format!("bad provision pattern '{pat}'"))? {
            let Ok(path) = entry else { continue };
            if !path.is_file() {
                continue;
            }
            let Ok(rel) = path.strip_prefix(root) else {
                continue;
            };
            let rel_s = rel.to_string_lossy();
            if ignore_pats.iter().any(|ip| ip.matches(&rel_s)) {
                continue;
            }
            if !found.iter().any(|f| f == rel) {
                found.push(rel.to_path_buf());
            }
        }
    }
    found.sort();
    Ok(found)
}

/// Read `.gmuxignore` (one glob per line, `#` comments).
pub fn read_ignore(root: &Path) -> Vec<String> {
    std::fs::read_to_string(root.join(".gmuxignore"))
        .map(|t| {
            t.lines()
                .map(str::trim)
                .filter(|l| !l.is_empty() && !l.starts_with('#'))
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

pub fn provision(cfg: &Config, repo_root: &Path, worktree: &Path) -> Result<()> {
    let ignore = read_ignore(repo_root);
    for rel in expand_patterns(repo_root, &cfg.provision.copy, &ignore)? {
        let dst = worktree.join(&rel);
        // Never clobber a file the checkout already provides (tracked files).
        if dst.exists() {
            continue;
        }
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::copy(repo_root.join(&rel), &dst)
            .with_context(|| format!("cannot copy {}", rel.display()))?;
        ui::tag("copy", rel.display().to_string());
    }

    let env = vec![
        (
            "GMUX_REPO_ROOT".to_string(),
            repo_root.display().to_string(),
        ),
        ("GMUX_WORKTREE".to_string(), worktree.display().to_string()),
    ];
    for command in &cfg.provision.commands {
        ui::tag("setup", command);
        run_setup(command, worktree, &env)?;
    }

    let script = repo_root.join(".gmux").join("provision.sh");
    if cfg.provision.script && script.is_file() {
        ui::tag("setup", ".gmux/provision.sh");
        let cmd = format!(
            "sh {} {}",
            crate::util::sh_quote(&script.display().to_string()),
            crate::util::sh_quote(&worktree.display().to_string())
        );
        run_setup(&cmd, worktree, &env)?;
    }
    Ok(())
}

fn run_setup(command: &str, cwd: &Path, env: &[(String, String)]) -> Result<()> {
    let (code, out) = sh_with_timeout(command, Some(cwd), env, SETUP_TIMEOUT)
        .with_context(|| format!("setup command '{command}' did not complete"))?;
    if code != 0 {
        bail!(
            "setup command '{command}' failed (exit {code}):\n{}",
            out.trim()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn globs_expand_and_ignore() {
        let d = tempfile::tempdir().unwrap();
        for f in [".env", ".env.local", "other.txt", "sub/.env"] {
            let p = d.path().join(f);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, "x").unwrap();
        }
        let got = expand_patterns(
            d.path(),
            &[".env".into(), ".env.*".into(), "**/.env".into()],
            &[],
        )
        .unwrap();
        let names: Vec<String> = got.iter().map(|p| p.display().to_string()).collect();
        assert_eq!(names, vec![".env", ".env.local", "sub/.env"]);

        let got = expand_patterns(d.path(), &[".env*".into()], &[".env.local".into()]).unwrap();
        assert_eq!(got, vec![PathBuf::from(".env")]);
    }

    #[test]
    fn escaping_patterns_rejected() {
        let d = tempfile::tempdir().unwrap();
        assert!(expand_patterns(d.path(), &["../secret".into()], &[]).is_err());
        assert!(expand_patterns(d.path(), &["/etc/passwd".into()], &[]).is_err());
    }

    #[test]
    fn provision_copies_runs_and_does_not_clobber() {
        let repo = tempfile::tempdir().unwrap();
        let wt = tempfile::tempdir().unwrap();
        std::fs::write(repo.path().join(".env"), "SECRET=1").unwrap();
        std::fs::write(repo.path().join(".env.local"), "L=1").unwrap();
        std::fs::write(wt.path().join(".env.local"), "tracked").unwrap();
        let mut cfg = Config::default();
        cfg.provision.commands = vec!["echo ok > ran.txt".into()];
        provision(&cfg, repo.path(), wt.path()).unwrap();
        assert_eq!(
            std::fs::read_to_string(wt.path().join(".env")).unwrap(),
            "SECRET=1"
        );
        assert_eq!(
            std::fs::read_to_string(wt.path().join(".env.local")).unwrap(),
            "tracked"
        );
        assert!(wt.path().join("ran.txt").exists());
    }

    #[test]
    fn failing_setup_is_an_error() {
        let repo = tempfile::tempdir().unwrap();
        let wt = tempfile::tempdir().unwrap();
        let mut cfg = Config::default();
        cfg.provision.commands = vec!["echo boom >&2; exit 4".into()];
        let err = provision(&cfg, repo.path(), wt.path())
            .unwrap_err()
            .to_string();
        assert!(err.contains("exit 4") && err.contains("boom"), "{err}");
    }
}
