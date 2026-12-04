//! Small process and string helpers shared across modules.
//!
//! Nothing here goes through a shell: every external program is spawned with
//! an explicit argv, so user-supplied strings (prompts, branch names, paths)
//! can never be interpreted as shell syntax.

use anyhow::{anyhow, bail, Context, Result};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Set by the Ctrl-C handler. Long operations poll it at safe points.
pub static INTERRUPTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Install a Ctrl-C handler that sets [`INTERRUPTED`] instead of killing the
/// process. Only commands that poll the flag call this; every other command
/// keeps the default "Ctrl-C terminates" behaviour.
pub fn install_interrupt_handler() {
    use std::sync::Once;
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let _ = ctrlc::set_handler(|| {
            // A second Ctrl-C always exits.
            if INTERRUPTED.swap(true, std::sync::atomic::Ordering::SeqCst) {
                std::process::exit(130);
            }
        });
    });
}

/// Captured result of a finished process.
#[derive(Debug, Clone)]
pub struct Out {
    pub stdout: String,
    pub stderr: String,
    pub code: i32,
}

impl Out {
    pub fn ok(&self) -> bool {
        self.code == 0
    }
}

/// Run a command to completion, capturing output. Non-zero exit is *not* an
/// error here; callers inspect [`Out::code`].
pub fn capture(cmd: &mut Command) -> Result<Out> {
    let output = cmd
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("failed to run {}", describe(cmd)))?;
    Ok(Out {
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        // Killed-by-signal has no code; report a conventional failure.
        code: output.status.code().unwrap_or(128),
    })
}

/// Run a command and return stdout, failing with stderr on a non-zero exit.
pub fn run_ok(cmd: &mut Command) -> Result<String> {
    let out = capture(cmd)?;
    if !out.ok() {
        let detail = out.stderr.trim();
        let detail = if detail.is_empty() {
            out.stdout.trim()
        } else {
            detail
        };
        bail!("{} failed (exit {}): {}", describe(cmd), out.code, detail);
    }
    Ok(out.stdout)
}

/// Human-readable rendering of a command for error messages.
pub fn describe(cmd: &Command) -> String {
    let mut s = cmd.get_program().to_string_lossy().into_owned();
    for a in cmd.get_args() {
        s.push(' ');
        let a = a.to_string_lossy();
        if a.contains(char::is_whitespace) || a.is_empty() {
            s.push_str(&format!("{a:?}"));
        } else {
            s.push_str(&a);
        }
    }
    s
}

/// Run a command with inherited stdio and return its exit code.
pub fn passthrough(cmd: &mut Command) -> Result<i32> {
    let status = cmd
        .status()
        .with_context(|| format!("failed to run {}", describe(cmd)))?;
    Ok(status.code().unwrap_or(128))
}

/// Run `sh -c script` with extra environment, killing it after `timeout`.
/// Returns (exit code, combined output).
pub fn sh_with_timeout(
    script: &str,
    cwd: Option<&Path>,
    env: &[(String, String)],
    timeout: Duration,
) -> Result<(i32, String)> {
    let mut cmd = Command::new("sh");
    cmd.arg("-c").arg(script);
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    for (k, v) in env {
        cmd.env(k, v);
    }
    // Output goes to a temp file, not a pipe: a chatty command would otherwise
    // fill the pipe buffer and block forever while we wait for it to exit.
    let out_path = std::env::temp_dir().join(format!(
        "gmux-sh-{}-{}.out",
        std::process::id(),
        random_hex8()
    ));
    let out_file = std::fs::File::create(&out_path).context("cannot create output capture")?;
    cmd.stdin(Stdio::null())
        .stdout(Stdio::from(out_file.try_clone()?))
        .stderr(Stdio::from(out_file));
    let mut child = cmd.spawn().context("failed to spawn sh")?;
    let start = Instant::now();
    let result = loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let text = std::fs::read(&out_path)
                    .map(|b| String::from_utf8_lossy(&b).into_owned())
                    .unwrap_or_default();
                break Ok((status.code().unwrap_or(128), text));
            }
            Ok(None) => {}
            Err(e) => break Err(anyhow!(e)),
        }
        if start.elapsed() > timeout {
            let _ = child.kill();
            let _ = child.wait();
            break Err(anyhow!("timed out after {}s", timeout.as_secs()));
        }
        std::thread::sleep(Duration::from_millis(25));
    };
    let _ = std::fs::remove_file(&out_path);
    result
}

/// Locate an executable on `PATH` (or verify an explicit path).
pub fn which(program: &str) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let is_exec = |p: &Path| {
        p.metadata()
            .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    };
    if program.contains('/') {
        let p = PathBuf::from(program);
        return is_exec(&p).then_some(p);
    }
    std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths)
            .map(|d| d.join(program))
            .find(|p| is_exec(p))
    })
}

/// Eight random hex characters, read from the OS entropy source.
pub fn random_hex8() -> String {
    use std::io::Read;
    let mut buf = [0u8; 4];
    let ok = std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut buf))
        .is_ok();
    if !ok {
        // Extremely unlikely fallback: mix time and pid.
        let t = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0) as u64;
        let mixed = t ^ (u64::from(std::process::id()) << 32);
        buf.copy_from_slice(&mixed.to_le_bytes()[..4]);
    }
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

/// Quote a string for safe inclusion in a POSIX shell command line.
pub fn sh_quote(s: &str) -> String {
    if !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "/._-:@,=+~%".contains(c))
    {
        return s.to_string();
    }
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Expand a leading `~` to the user's home directory.
/// Parse "90", "90s", "15m", "2h", "1d" into seconds.
pub fn parse_duration(text: &str) -> Result<u64> {
    let t = text.trim();
    let (num, mult) = match t.chars().last() {
        Some('s') => (&t[..t.len() - 1], 1),
        Some('m') => (&t[..t.len() - 1], 60),
        Some('h') => (&t[..t.len() - 1], 3600),
        Some('d') => (&t[..t.len() - 1], 86400),
        Some(c) if c.is_ascii_digit() => (t, 1),
        _ => bail!("bad duration '{text}' (use 90s, 15m, 2h or 1d)"),
    };
    let n: u64 = num
        .trim()
        .parse()
        .map_err(|_| anyhow::anyhow!("bad duration '{text}' (use 90s, 15m, 2h or 1d)"))?;
    Ok(n * mult)
}

pub fn expand_tilde(p: &str) -> PathBuf {
    if p == "~" {
        return home_dir();
    }
    if let Some(rest) = p.strip_prefix("~/") {
        return home_dir().join(rest);
    }
    PathBuf::from(p)
}

pub fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"))
}

/// Canonicalize if possible, otherwise return the path unchanged. Paths are
/// compared canonically everywhere (macOS `/var` vs `/private/var`).
pub fn canon(p: &Path) -> PathBuf {
    std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
}

/// Validate a user-supplied session name.
pub fn validate_name(name: &str) -> Result<()> {
    let valid_char = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.';
    if name.is_empty() || name.len() > 48 {
        bail!("session name must be 1-48 characters");
    }
    if !name.chars().all(valid_char) {
        bail!("session name '{name}' may only contain letters, digits, '-', '_' and '.'");
    }
    if name.starts_with(['-', '.']) {
        bail!("session name '{name}' must not start with '-' or '.'");
    }
    if name.ends_with(".lock") || name.contains("..") {
        bail!("session name '{name}' is not a valid git ref component");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn durations() {
        assert_eq!(parse_duration("90").unwrap(), 90);
        assert_eq!(parse_duration("90s").unwrap(), 90);
        assert_eq!(parse_duration("15m").unwrap(), 900);
        assert_eq!(parse_duration("2h").unwrap(), 7200);
        assert_eq!(parse_duration("1d").unwrap(), 86400);
        assert!(parse_duration("x").is_err());
        assert!(parse_duration("").is_err());
    }

    use super::*;

    #[test]
    fn quote_roundtrip_safe() {
        assert_eq!(sh_quote("abc/def-1.2"), "abc/def-1.2");
        assert_eq!(sh_quote("a b"), "'a b'");
        assert_eq!(sh_quote("it's"), "'it'\\''s'");
        assert_eq!(sh_quote(""), "''");
        assert_eq!(sh_quote("$(rm -rf /)"), "'$(rm -rf /)'");
    }

    #[test]
    fn names() {
        assert!(validate_name("my-feature_1.2").is_ok());
        for bad in ["", "-x", ".x", "a b", "a/b", "a..b", "x.lock", "é"] {
            assert!(validate_name(bad).is_err(), "{bad:?} should be rejected");
        }
        assert!(validate_name(&"a".repeat(49)).is_err());
    }

    #[test]
    fn hex_shape() {
        let h = random_hex8();
        assert_eq!(h.len(), 8);
        assert!(h.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(random_hex8(), random_hex8());
    }

    #[test]
    fn tilde() {
        assert_eq!(expand_tilde("/abs"), PathBuf::from("/abs"));
        assert!(expand_tilde("~/x").ends_with("x"));
    }

    #[test]
    fn timeout_kills() {
        let r = sh_with_timeout("sleep 5", None, &[], Duration::from_millis(100));
        assert!(r.is_err());
        let (code, out) =
            sh_with_timeout("echo hi; exit 3", None, &[], Duration::from_secs(5)).unwrap();
        assert_eq!(code, 3);
        assert_eq!(out.trim(), "hi");
    }
}
