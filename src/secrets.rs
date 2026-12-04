//! Pre-merge secret scan over the lines an agent added.

use anyhow::Result;
use regex::Regex;
use std::path::Path;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    pub file: String,
    pub line: usize,
    pub kind: &'static str,
    pub excerpt: String,
}

fn rules() -> Vec<(&'static str, Regex)> {
    [
        ("AWS access key", r"\bAKIA[0-9A-Z]{16}\b"),
        (
            "private key",
            r"-----BEGIN (?:RSA |EC |DSA |OPENSSH |PGP )?PRIVATE KEY-----",
        ),
        ("GitHub token", r"\bgh[pousr]_[A-Za-z0-9]{30,}\b"),
        ("Slack token", r"\bxox[baprs]-[A-Za-z0-9-]{10,}\b"),
        ("API key (sk-)", r"\bsk-[A-Za-z0-9_-]{20,}\b"),
        (
            "hard-coded credential",
            r#"(?i)\b(?:api[_-]?key|secret|token|passwd|password)\b\s*[:=]\s*['"][^'"\s]{12,}['"]"#,
        ),
    ]
    .iter()
    .map(|(k, p)| (*k, Regex::new(p).expect("valid built-in pattern")))
    .collect()
}

/// Names that should never be committed.
pub fn is_secret_file(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    name == ".env"
        || (name.starts_with(".env.") && !name.ends_with(".example") && !name.ends_with(".sample"))
        || name.ends_with(".pem")
        || name == "id_rsa"
        || name == "id_ed25519"
}

fn redact(s: &str) -> String {
    let t: String = s.trim().chars().take(60).collect();
    if t.chars().count() > 12 {
        let head: String = t.chars().take(6).collect();
        format!("{head}…")
    } else {
        "…".to_string()
    }
}

/// Scan unified-diff text (`git diff -U0`) for secrets in added lines.
pub fn scan_diff(diff: &str, allow: &[Regex]) -> Vec<Finding> {
    let rules = rules();
    let mut out = Vec::new();
    let mut file = String::new();
    let mut line = 0usize;
    for l in diff.lines() {
        if let Some(f) = l.strip_prefix("+++ b/") {
            file = f.to_string();
            if is_secret_file(&file) {
                out.push(Finding {
                    file: file.clone(),
                    line: 0,
                    kind: "secret-bearing file",
                    excerpt: String::new(),
                });
            }
        } else if l.starts_with("@@") {
            // @@ -a,b +c,d @@
            line = l
                .split('+')
                .nth(1)
                .and_then(|r| r.split([',', ' ']).next())
                .and_then(|n| n.parse().ok())
                .unwrap_or(0);
        } else if let Some(added) = l.strip_prefix('+') {
            if !l.starts_with("+++") {
                if !allow.iter().any(|a| a.is_match(added)) {
                    for (kind, re) in &rules {
                        if let Some(m) = re.find(added) {
                            out.push(Finding {
                                file: file.clone(),
                                line,
                                kind,
                                excerpt: redact(m.as_str()),
                            });
                            break;
                        }
                    }
                }
                line += 1;
            }
        }
    }
    out
}

/// Scan what `base..head` adds in the repository at `dir`.
pub fn scan_range(dir: &Path, base: &str, head: &str, allow: &[String]) -> Result<Vec<Finding>> {
    let allow: Vec<Regex> = allow.iter().filter_map(|a| Regex::new(a).ok()).collect();
    let diff = crate::git::out(
        dir,
        &["diff", "-U0", "--no-color", &format!("{base}..{head}")],
    )?;
    Ok(scan_diff(&diff, &allow))
}

#[cfg(test)]
mod tests {
    use super::*;

    const DIFF: &str = "\
diff --git a/src/a.rs b/src/a.rs
+++ b/src/a.rs
@@ -1,0 +10,3 @@
+let ok = 1;
+let key = \"AKIAIOSFODNN7EXAMPLE\";
+password = \"hunter2hunter2hunter2\"
diff --git a/.env b/.env
+++ b/.env
@@ -0,0 +1 @@
+X=1
";

    #[test]
    fn finds_secrets_with_line_numbers_and_redaction() {
        let f = scan_diff(DIFF, &[]);
        assert_eq!(f.len(), 3, "{f:?}");
        assert_eq!((f[0].kind, f[0].line), ("AWS access key", 11));
        assert_eq!(f[1].kind, "hard-coded credential");
        assert_eq!(f[2].kind, "secret-bearing file");
        assert!(
            !f[0].excerpt.contains("EXAMPLE"),
            "excerpt must be redacted"
        );
    }

    #[test]
    fn allow_list_and_clean_diffs() {
        let allow = [Regex::new("AKIAIOSFODNN7EXAMPLE").unwrap()];
        assert_eq!(scan_diff(DIFF, &allow).len(), 2);
        assert!(scan_diff("+++ b/x\n@@ -0,0 +1 @@\n+hello world\n", &[]).is_empty());
    }

    #[test]
    fn secret_file_names() {
        assert!(
            is_secret_file("a/.env") && is_secret_file(".env.local") && is_secret_file("k.pem")
        );
        assert!(!is_secret_file(".env.example") && !is_secret_file("env.rs"));
    }
}
