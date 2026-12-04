//! Prompt templates: `.gmux/prompts/<name>.md` in the repo or `~/.gmux/prompts/`.
//! Placeholders look like `{{issue}}` and are filled from `--var issue=123`.

use crate::config::gmux_home;
use anyhow::{bail, Result};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

fn dirs(repo_root: Option<&Path>) -> Vec<PathBuf> {
    let mut v = Vec::new();
    if let Some(r) = repo_root {
        v.push(r.join(".gmux").join("prompts"));
    }
    v.push(gmux_home().join("prompts"));
    v
}

pub fn load(repo_root: Option<&Path>, name: &str) -> Result<String> {
    if name.is_empty() || name.contains(['/', '\\']) || name.starts_with('.') {
        bail!("invalid template name '{name}'");
    }
    for d in dirs(repo_root) {
        let p = d.join(format!("{name}.md"));
        if p.is_file() {
            return Ok(std::fs::read_to_string(&p)?);
        }
    }
    bail!("no prompt template '{name}' (looked in .gmux/prompts and ~/.gmux/prompts; see `gmux prompts`)")
}

/// Available templates as (name, path).
pub fn list(repo_root: Option<&Path>) -> Vec<(String, PathBuf)> {
    let mut out: Vec<(String, PathBuf)> = Vec::new();
    for d in dirs(repo_root) {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in rd.flatten() {
            let p = e.path();
            if p.extension().and_then(|x| x.to_str()) == Some("md") {
                if let Some(stem) = p.file_stem().and_then(|x| x.to_str()) {
                    if !out.iter().any(|(n, _)| n == stem) {
                        out.push((stem.to_string(), p));
                    }
                }
            }
        }
    }
    out.sort();
    out
}

pub fn parse_vars(items: &[String]) -> Result<BTreeMap<String, String>> {
    let mut m = BTreeMap::new();
    for it in items {
        let Some((k, v)) = it.split_once('=') else {
            bail!("--var expects key=value, got '{it}'");
        };
        m.insert(k.trim().to_string(), v.to_string());
    }
    Ok(m)
}

/// Fill `{{key}}` placeholders. Any placeholder without a value is an error.
pub fn render(text: &str, vars: &BTreeMap<String, String>) -> Result<String> {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    let mut missing: Vec<String> = Vec::new();
    while let Some(i) = rest.find("{{") {
        out.push_str(&rest[..i]);
        let after = &rest[i + 2..];
        match after.find("}}") {
            Some(j) => {
                let key = after[..j].trim();
                match vars.get(key) {
                    Some(v) => out.push_str(v),
                    None => {
                        if !missing.contains(&key.to_string()) {
                            missing.push(key.to_string());
                        }
                    }
                }
                rest = &after[j + 2..];
            }
            None => {
                out.push_str("{{");
                rest = after;
            }
        }
    }
    out.push_str(rest);
    if !missing.is_empty() {
        bail!(
            "template needs values for: {} (pass --var key=value)",
            missing.join(", ")
        );
    }
    Ok(out.trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_fills_and_reports_missing() {
        let vars = parse_vars(&["issue=42".into(), "who=me=you".into()]).unwrap();
        assert_eq!(
            render("Fix {{ issue }} for {{who}}.", &vars).unwrap(),
            "Fix 42 for me=you."
        );
        let e = render("{{a}} {{b}} {{a}}", &vars).unwrap_err().to_string();
        assert!(e.contains("a, b"), "{e}");
        assert_eq!(render("no {{ close", &vars).unwrap(), "no {{ close");
        assert!(parse_vars(&["bad".into()]).is_err());
    }

    #[test]
    fn rejects_path_tricks() {
        assert!(load(None, "../x").is_err());
        assert!(load(None, "").is_err());
    }
}
