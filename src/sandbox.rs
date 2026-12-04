//! Run agents inside an OS sandbox that confines *writes* to the session's
//! worktree (plus the repository's `.git`, temp dirs and the agent's own
//! config directories). Network stays on by default because agents need their
//! API; `sandbox.network = false` turns it off.
//!
//! Backends: macOS Seatbelt (`sandbox-exec`), Linux `bwrap`, or `docker`.
//! Whatever the backend, gmux writes a small launcher script per session; the
//! pane wrapper runs it with the agent command in `$GMUX_AGENT` (never
//! interpolated into any script text).

use crate::config::Sandbox;
use crate::store::Session;
use crate::util::{canon, home_dir, sh_quote, which};
use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};

/// Directories agents commonly need to write to, relative to `$HOME`.
pub const DEFAULT_HOME_WRITABLE: &[&str] = &[
    ".claude",
    ".claude.json",
    ".codex",
    ".gemini",
    ".config",
    ".cache",
    ".npm",
    ".local",
    ".cargo",
    ".aider",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Backend {
    Seatbelt,
    Bwrap,
    Docker,
}

pub fn detect(cfg: &Sandbox) -> Result<Backend> {
    let want = cfg.mode.as_deref().unwrap_or("auto");
    let pick = |b: Backend, tool: &str| -> Result<Backend> {
        if which(tool).is_none() {
            bail!("sandbox mode '{want}' needs `{tool}`, which was not found on PATH");
        }
        Ok(b)
    };
    match want {
        "seatbelt" => pick(Backend::Seatbelt, "sandbox-exec"),
        "bwrap" => pick(Backend::Bwrap, "bwrap"),
        "docker" => pick(Backend::Docker, "docker"),
        "auto" => {
            if cfg!(target_os = "macos") && which("sandbox-exec").is_some() {
                Ok(Backend::Seatbelt)
            } else if which("bwrap").is_some() {
                Ok(Backend::Bwrap)
            } else {
                bail!("no sandbox available: install bubblewrap (Linux) or use sandbox.mode = \"docker\"")
            }
        }
        other => bail!("unknown sandbox mode '{other}' (use auto, seatbelt, bwrap or docker)"),
    }
}

fn sbpl_str(p: &Path) -> String {
    let s = p
        .display()
        .to_string()
        .replace('\\', "\\\\")
        .replace('"', "\\\"");
    format!("\"{s}\"")
}

/// Seatbelt profile: everything allowed except writes, which are allowed only
/// where listed. The main checkout is explicitly protected.
pub fn seatbelt_profile(
    worktree: &Path,
    repo_root: &Path,
    writable: &[PathBuf],
    network: bool,
) -> String {
    let mut p = String::from("(version 1)\n(allow default)\n(deny file-write*)\n");
    let mut base: Vec<PathBuf> = vec![
        PathBuf::from("/dev"),
        PathBuf::from("/tmp"),
        PathBuf::from("/private/tmp"),
        PathBuf::from("/private/var/folders"),
    ];
    base.extend(writable.iter().cloned());
    p.push_str("(allow file-write*\n");
    for w in &base {
        p.push_str(&format!("  (subpath {})\n", sbpl_str(w)));
    }
    p.push_str(")\n");
    // Later rules win: protect the main checkout, then re-open what the agent needs.
    p.push_str(&format!(
        "(deny file-write* (subpath {}))\n",
        sbpl_str(repo_root)
    ));
    p.push_str(&format!(
        "(allow file-write* (subpath {}) (subpath {}))\n",
        sbpl_str(worktree),
        sbpl_str(&repo_root.join(".git"))
    ));
    if !network {
        p.push_str("(deny network*)\n(allow network* (remote ip \"localhost:*\"))\n");
    }
    p
}

pub fn bwrap_args(
    worktree: &Path,
    repo_root: &Path,
    writable: &[PathBuf],
    network: bool,
) -> Vec<String> {
    let mut a: Vec<String> = [
        "--ro-bind",
        "/",
        "/",
        "--dev-bind",
        "/dev",
        "/dev",
        "--proc",
        "/proc",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    let mut rw: Vec<PathBuf> = vec![
        PathBuf::from("/tmp"),
        worktree.to_path_buf(),
        repo_root.join(".git"),
    ];
    rw.extend(writable.iter().filter(|p| p.exists()).cloned());
    for p in rw {
        let s = p.display().to_string();
        a.extend(["--bind".to_string(), s.clone(), s]);
    }
    if !network {
        a.push("--unshare-net".into());
    }
    a.push("--die-with-parent".into());
    a
}

pub fn docker_args(
    worktree: &Path,
    repo_root: &Path,
    writable: &[PathBuf],
    network: bool,
    image: &str,
) -> Vec<String> {
    let mut a: Vec<String> = ["run", "--rm", "-it"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let mut mounts: Vec<PathBuf> = vec![worktree.to_path_buf(), repo_root.join(".git")];
    mounts.extend(writable.iter().filter(|p| p.exists()).cloned());
    for m in mounts {
        let s = m.display().to_string();
        a.extend(["-v".to_string(), format!("{s}:{s}")]);
    }
    a.extend(["-w".to_string(), worktree.display().to_string()]);
    a.extend([
        "-e".into(),
        "GMUX_PROMPT".into(),
        "-e".into(),
        "GMUX_PORT".into(),
    ]);
    if !network {
        a.extend(["--network".into(), "none".into()]);
    }
    a.push(image.to_string());
    a
}

fn writable_paths(cfg: &Sandbox) -> Vec<PathBuf> {
    let home = home_dir();
    let mut v: Vec<PathBuf> = DEFAULT_HOME_WRITABLE.iter().map(|d| home.join(d)).collect();
    for w in &cfg.writable {
        v.push(crate::util::expand_tilde(w));
    }
    v.into_iter()
        .map(|p| if p.exists() { canon(&p) } else { p })
        .collect()
}

/// Write the launcher for `s` and return its path. The launcher runs
/// `$GMUX_AGENT` (an `sh` script) inside the sandbox.
pub fn write_launcher(dir: &Path, s: &Session, cfg: &Sandbox) -> Result<PathBuf> {
    let backend = detect(cfg)?;
    std::fs::create_dir_all(dir).context("cannot create sandbox directory")?;
    let writable = writable_paths(cfg);
    let repo = canon(&s.repo_root);
    let script = match backend {
        Backend::Seatbelt => {
            let profile = dir.join(format!("{}.sb", s.id));
            std::fs::write(
                &profile,
                seatbelt_profile(&s.worktree, &repo, &writable, cfg.network),
            )?;
            format!(
                "exec sandbox-exec -f {} sh -c \"$GMUX_AGENT\"\n",
                sh_quote(&profile.display().to_string())
            )
        }
        Backend::Bwrap => {
            let args: Vec<String> = bwrap_args(&s.worktree, &repo, &writable, cfg.network)
                .iter()
                .map(|a| sh_quote(a))
                .collect();
            format!(
                "cd {} && exec bwrap {} sh -c \"$GMUX_AGENT\"\n",
                sh_quote(&s.worktree.display().to_string()),
                args.join(" ")
            )
        }
        Backend::Docker => {
            let image = cfg.image.clone().unwrap_or_else(|| "ubuntu:24.04".into());
            let args: Vec<String> = docker_args(&s.worktree, &repo, &writable, cfg.network, &image)
                .iter()
                .map(|a| sh_quote(a))
                .collect();
            format!("exec docker {} sh -c \"$GMUX_AGENT\"\n", args.join(" "))
        }
    };
    let path = dir.join(format!("{}.sh", s.id));
    std::fs::write(&path, format!("#!/bin/sh\n{script}"))?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seatbelt_protects_main_checkout_and_allows_worktree() {
        let p = seatbelt_profile(
            Path::new("/w/gmux-a"),
            Path::new("/src/proj"),
            &[PathBuf::from("/home/u/.claude")],
            false,
        );
        let deny = p
            .find("(deny file-write* (subpath \"/src/proj\"))")
            .unwrap();
        let allow = p.find("(subpath \"/w/gmux-a\")").unwrap();
        assert!(deny < allow, "later allow must come after the deny");
        assert!(p.contains("/home/u/.claude") && p.contains("/src/proj/.git"));
        assert!(p.contains("(deny network*)"));
        let open = seatbelt_profile(Path::new("/w"), Path::new("/r"), &[], true);
        assert!(!open.contains("network"));
    }

    #[test]
    fn paths_are_escaped() {
        let p = seatbelt_profile(Path::new("/w/\"x\\y"), Path::new("/r"), &[], true);
        assert!(p.contains("\\\"x\\\\y"));
    }

    #[test]
    fn bwrap_and_docker_args() {
        let a = bwrap_args(Path::new("/w"), Path::new("/r"), &[], false);
        assert!(a.windows(3).any(|w| w == ["--bind", "/w", "/w"]));
        assert!(a.contains(&"--unshare-net".to_string()));
        let d = docker_args(Path::new("/w"), Path::new("/r"), &[], false, "img");
        assert!(d.contains(&"/w:/w".to_string()) && d.contains(&"img".to_string()));
        assert!(d.windows(2).any(|w| w == ["--network", "none"]));
    }

    #[test]
    fn unknown_mode_is_rejected() {
        let c = Sandbox {
            mode: Some("nope".into()),
            ..Sandbox::default()
        };
        assert!(detect(&c).is_err());
    }
}
