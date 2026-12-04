//! `gmux init` (project setup wizard), `gmux config schema`, `gmux man`.

use crate::config::Config;
use crate::git;
use crate::ui;
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::path::Path;

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Detected {
    pub kind: &'static str,
    pub verify: Vec<String>,
    pub share: Vec<String>,
    pub setup: Vec<String>,
}

/// Look at the project root and guess sensible verify/share/setup commands.
pub fn detect_project(root: &Path, is_ignored: &dyn Fn(&str) -> bool) -> Detected {
    let has = |f: &str| root.join(f).exists();
    let mut d = Detected::default();
    if has("Cargo.toml") {
        d.kind = "rust";
        d.verify = vec!["cargo test".into()];
        d.share = vec!["target".into()];
    } else if has("package.json") {
        d.kind = "node";
        let pkg = std::fs::read_to_string(root.join("package.json")).unwrap_or_default();
        let runner = if has("pnpm-lock.yaml") {
            "pnpm"
        } else if has("yarn.lock") {
            "yarn"
        } else if has("bun.lock") || has("bun.lockb") {
            "bun"
        } else {
            "npm"
        };
        if pkg.contains("\"test\"") {
            d.verify = vec![format!("{runner} test")];
        }
        d.share = vec!["node_modules".into()];
        d.setup = vec![match runner {
            "npm" => "npm ci".to_string(),
            "yarn" => "yarn install --frozen-lockfile".to_string(),
            r => format!("{r} install"),
        }];
    } else if has("pyproject.toml") || has("requirements.txt") {
        d.kind = "python";
        d.verify = vec!["python -m pytest -q".into()];
        d.share = vec![".venv".into()];
    } else if has("go.mod") {
        d.kind = "go";
        d.verify = vec!["go test ./...".into()];
    }
    // Only share directories that exist and that .gitignore covers.
    d.share.retain(|p| root.join(p).exists() && is_ignored(p));
    d
}

pub fn build_config(agent: Option<&str>, d: &Detected) -> Value {
    let mut c = json!({});
    if let Some(a) = agent.filter(|a| !a.is_empty()) {
        c["default_agent"] = json!(a);
    }
    if !d.verify.is_empty() {
        c["verify"] = json!(d.verify);
    }
    let mut prov = json!({});
    if !d.share.is_empty() {
        prov["share"] = json!(d.share);
    }
    if !d.setup.is_empty() {
        prov["commands"] = json!(d.setup);
    }
    if prov.as_object().is_some_and(|o| !o.is_empty()) {
        c["provision"] = prov;
    }
    c
}

pub fn run(yes: bool, print: bool, force: bool) -> Result<()> {
    let cwd = std::env::current_dir()?;
    let root = git::main_root(&cwd).context("run `gmux init` inside a git repository")?;
    let ignored = |p: &str| {
        git::raw(&root, &["check-ignore", "-q", p])
            .map(|o| o.ok())
            .unwrap_or(false)
    };
    let mut d = detect_project(&root, &ignored);
    let mut agent: Option<String> = None;
    if !yes && !print && ui::is_interactive() {
        let a = ui::prompt(
            "  default agent (claude, codex, gemini, aider, or a command; blank = none) › ",
        )?;
        if !a.is_empty() {
            agent = Some(a);
        }
        if !d.verify.is_empty() {
            let v = ui::prompt(&format!(
                "  verify command before merging [{}] (blank = keep, '-' = none) › ",
                d.verify.join(" && ")
            ))?;
            match v.as_str() {
                "" => {}
                "-" => d.verify.clear(),
                other => d.verify = vec![other.to_string()],
            }
        }
    } else if !yes && !print {
        bail!("`gmux init` asks questions; pass --yes to accept the detected defaults, or --print to preview");
    }
    let cfg = build_config(agent.as_deref(), &d);
    let text = serde_json::to_string_pretty(&cfg)? + "\n";
    if print {
        print!("{text}");
        return Ok(());
    }
    let dir = root.join(".gmux");
    let path = dir.join("config.json");
    if path.exists() && !force {
        bail!(
            "{} already exists (use --force to overwrite)",
            path.display()
        );
    }
    std::fs::create_dir_all(&dir)?;
    std::fs::write(&path, &text)?;
    ui::ok(format!(
        "wrote {} ({} project detected)",
        path.display(),
        if d.kind.is_empty() { "no" } else { d.kind }
    ));
    println!("  hint     commit .gmux/config.json so the team shares it; `gmux config check` validates it");
    Ok(())
}

/// JSON Schema for configuration files (editors use it for completion).
pub fn schema() -> Value {
    let strings = json!({"type": "array", "items": {"type": "string"}});
    json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "title": "gmux configuration",
        "type": "object",
        "properties": {
            "default_agent": {"type": ["string", "null"], "description": "Agent used when -A is not given"},
            "agents": {"type": "object", "additionalProperties": {"type": "string"}, "description": "Named agent presets; {prompt} marks where the prompt goes"},
            "worktree_dir": {"type": ["string", "null"]},
            "commit_message": {"type": "string"},
            "log_output": {"type": "boolean"},
            "tmux_session": {"type": "string"},
            "mouse": {"type": "boolean"},
            "prefix": {"type": ["string", "null"]},
            "status_bar": {"type": "object", "properties": {
                "enabled": {"type": "boolean"}, "interval": {"type": "integer", "minimum": 1}, "git": {"type": "boolean"}}},
            "keys": {"type": "array", "items": {"type": "object", "required": ["key", "command"], "properties": {
                "key": {"type": "string"}, "command": {"type": "string"}, "description": {"type": "string"}}}},
            "hooks": {"type": "array", "items": {"type": "object", "required": ["event", "command"], "properties": {
                "event": {"type": "string", "enum": crate::hooks::EVENTS}, "command": {"type": "string"}}}},
            "provision": {"type": "object", "properties": {
                "copy": strings, "commands": strings, "script": {"type": "boolean"}, "share": strings}},
            "timeout": {"type": ["string", "null"], "description": "e.g. 30m, 2h"},
            "verify": strings,
            "notify": {"type": "object", "properties": {
                "desktop": {"type": "boolean"}, "ntfy": {"type": ["string", "null"]},
                "webhook": {"type": ["string", "null"]}, "on": strings}},
            "waiting_patterns": strings,
            "idle_minutes": {"type": ["integer", "null"]},
            "supervise": {"type": "boolean"},
            "cost_pattern": {"type": ["string", "null"]},
            "max_cost": {"type": ["number", "null"]},
            "max_parallel": {"type": ["integer", "null"]},
            "resume": {"type": "object", "additionalProperties": {"type": "string"}},
            "sandbox": {"type": "object", "properties": {
                "enabled": {"type": "boolean"}, "mode": {"type": ["string", "null"], "enum": ["auto", "seatbelt", "bwrap", "docker", null]},
                "network": {"type": "boolean"}, "writable": strings, "image": {"type": ["string", "null"]}}},
            "editor": {"type": ["string", "null"]},
            "port_base": {"type": ["integer", "null"]},
            "secret_scan": {"type": "boolean"},
            "secret_allow": strings,
            "checkpoint": {"type": ["string", "null"], "description": "interval like 5m, or off"},
            "provenance": {"type": "boolean"},
            "submodules": {"type": "boolean"},
            "sparse": strings,
            "context": {"type": ["string", "null"]},
            "context_file": {"type": ["string", "null"]}
        },
        "additionalProperties": false
    })
}

pub fn print_schema() -> Result<()> {
    println!("{}", serde_json::to_string_pretty(&schema())?);
    Ok(())
}

/// Write man pages for gmux and every subcommand into `dir`, or print the main page.
pub fn man(dir: Option<&Path>) -> Result<()> {
    use clap::CommandFactory;
    let cmd = crate::cli::Cli::command();
    match dir {
        None => {
            let mut out = Vec::new();
            clap_mangen::Man::new(cmd).render(&mut out)?;
            print!("{}", String::from_utf8_lossy(&out));
        }
        Some(d) => {
            clap_mangen::generate_to(cmd, d)
                .with_context(|| format!("cannot write man pages to {}", d.display()))?;
            ui::ok(format!("man pages written to {}", d.display()));
        }
    }
    Ok(())
}

/// Used by tests to compare the schema against what the config struct emits.
pub fn config_keys() -> Vec<String> {
    serde_json::to_value(Config::default())
        .ok()
        .and_then(|v| v.as_object().map(|o| o.keys().cloned().collect()))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::SAMPLE_CONFIG;

    #[test]
    fn schema_covers_every_config_key_and_the_sample() {
        let sch = schema();
        let props = sch["properties"].as_object().unwrap();
        for k in config_keys() {
            assert!(props.contains_key(&k), "schema is missing config key '{k}'");
        }
        for k in props.keys() {
            assert!(config_keys().contains(k), "schema has unknown key '{k}'");
        }
        let sample: Value = serde_json::from_str(SAMPLE_CONFIG).unwrap();
        for k in sample.as_object().unwrap().keys() {
            assert!(
                props.contains_key(k),
                "sample uses key '{k}' the schema lacks"
            );
        }
    }

    #[test]
    fn detects_projects() {
        let d = tempfile::tempdir().unwrap();
        let always = |_: &str| true;
        std::fs::write(d.path().join("Cargo.toml"), "").unwrap();
        std::fs::create_dir(d.path().join("target")).unwrap();
        let got = detect_project(d.path(), &always);
        assert_eq!(got.kind, "rust");
        assert_eq!(got.verify, vec!["cargo test"]);
        assert_eq!(got.share, vec!["target"]);
        let never = |_: &str| false;
        assert!(
            detect_project(d.path(), &never).share.is_empty(),
            "unignored dirs are not shared"
        );

        let n = tempfile::tempdir().unwrap();
        std::fs::write(n.path().join("package.json"), r#"{"scripts":{"test":"x"}}"#).unwrap();
        std::fs::write(n.path().join("pnpm-lock.yaml"), "").unwrap();
        let got = detect_project(n.path(), &always);
        assert_eq!(
            (got.kind, got.verify),
            ("node", vec!["pnpm test".to_string()])
        );
        assert_eq!(got.setup, vec!["pnpm install"]);
        assert_eq!(
            detect_project(tempfile::tempdir().unwrap().path(), &always),
            Detected::default()
        );
    }

    #[test]
    fn built_config_parses_as_config() {
        let d = Detected {
            kind: "rust",
            verify: vec!["cargo test".into()],
            share: vec!["target".into()],
            setup: vec![],
        };
        let v = build_config(Some("claude"), &d);
        let c: Config = serde_json::from_value(v).unwrap();
        assert_eq!(c.default_agent.as_deref(), Some("claude"));
        assert_eq!(c.verify, vec!["cargo test"]);
        assert_eq!(c.provision.share, vec!["target"]);
    }
}
