//! Layered configuration.
//!
//! Layers, lowest to highest precedence (later layers override earlier ones;
//! objects merge key-by-key, arrays and scalars are replaced):
//!
//! 1. `~/.gmuxrc`
//! 2. `~/.gmux/config.json`
//! 3. `<repo>/.gmuxrc`
//! 4. `<repo>/.gmux/config.json`
//! 5. `<cwd>/.gmuxrc`
//!
//! A malformed layer is a hard error naming the file; it is never silently
//! ignored.

use crate::util::{expand_tilde, home_dir};
use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Directory holding gmux state (`GMUX_HOME` overrides `~/.gmux`).
pub fn gmux_home() -> PathBuf {
    match std::env::var_os("GMUX_HOME") {
        Some(p) if !p.is_empty() => PathBuf::from(p),
        _ => home_dir().join(".gmux"),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct StatusBar {
    pub enabled: bool,
    /// tmux `status-interval` in seconds.
    pub interval: u32,
    pub git: bool,
}

impl Default for StatusBar {
    fn default() -> Self {
        StatusBar {
            enabled: true,
            interval: 5,
            git: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct KeyBinding {
    pub key: String,
    pub command: String,
    #[serde(default)]
    pub description: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HookSpec {
    pub event: String,
    pub command: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Provision {
    /// Files (globs relative to the repo root) copied into each new worktree.
    pub copy: Vec<String>,
    /// Shell commands run inside each new worktree after copying.
    pub commands: Vec<String>,
    /// Run `<repo>/.gmux/provision.sh <worktree>` if present.
    pub script: bool,
    /// Heavy gitignored directories (`node_modules`, `target`, `.venv`) shared
    /// into each worktree as copy-on-write clones. Append `:symlink` to link instead.
    pub share: Vec<String>,
}

impl Default for Provision {
    fn default() -> Self {
        Provision {
            copy: vec![
                ".env".into(),
                ".env.*".into(),
                ".envrc".into(),
                ".tool-versions".into(),
                ".nvmrc".into(),
            ],
            commands: Vec::new(),
            script: true,
            share: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Notify {
    /// Native desktop notification (osascript / notify-send).
    pub desktop: bool,
    /// ntfy topic URL, e.g. `https://ntfy.sh/my-topic`.
    pub ntfy: Option<String>,
    /// Slack/Discord-compatible incoming webhook URL.
    pub webhook: Option<String>,
    /// Events that notify: done, failed, waiting, lost, timeout, budget.
    pub on: Vec<String>,
}

impl Default for Notify {
    fn default() -> Self {
        Notify {
            desktop: true,
            ntfy: None,
            webhook: None,
            on: ["done", "failed", "waiting", "lost", "timeout", "budget"]
                .iter()
                .map(|s| s.to_string())
                .collect(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Sandbox {
    /// Sandbox every agent (also `--sandbox`).
    pub enabled: bool,
    /// `auto` (default), `seatbelt` (macOS), `bwrap` (Linux) or `docker`.
    pub mode: Option<String>,
    /// Allow outbound network (agents need their API; default true).
    pub network: bool,
    /// Extra writable paths, e.g. `~/.my-agent`.
    pub writable: Vec<String>,
    /// Docker image for `mode = "docker"`.
    pub image: Option<String>,
}

impl Default for Sandbox {
    fn default() -> Self {
        Sandbox {
            enabled: false,
            mode: None,
            network: true,
            writable: Vec::new(),
            image: None,
        }
    }
}

pub fn default_waiting_patterns() -> Vec<String> {
    [
        r"(?i)\(y/n\)",
        r"(?i)\[y/n\]",
        r"(?i)do you want to (proceed|continue|make this edit|allow)",
        r"(?i)press enter to continue",
        r"(?i)waiting for (your )?(input|approval|confirmation)",
        r"(?i)allow this (command|action|tool)",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Config {
    /// Agent used when `-A` is not given (`agent` in `.gmuxrc`).
    #[serde(alias = "agent")]
    pub default_agent: Option<String>,
    /// Named agent presets: `{"claude": "claude --dangerously-skip-permissions"}`.
    pub agents: BTreeMap<String, String>,
    /// Where worktrees live. Default: `<repo parent>/worktrees/<repo name>`.
    pub worktree_dir: Option<String>,
    /// Commit message for auto-commits. `{name}` is the session name.
    pub commit_message: String,
    /// Record each agent pane's output under `~/.gmux/logs`.
    pub log_output: bool,
    /// tmux session gmux creates when launched outside tmux.
    pub tmux_session: String,
    pub mouse: bool,
    #[serde(alias = "prefixKey")]
    pub prefix: Option<String>,
    pub status_bar: StatusBar,
    #[serde(alias = "keyBindings")]
    pub keys: Vec<KeyBinding>,
    pub hooks: Vec<HookSpec>,
    pub provision: Provision,
    /// Kill agents that run longer than this ("30m", "2h").
    pub timeout: Option<String>,
    /// Shell commands that must all succeed before a merge (run in the worktree).
    pub verify: Vec<String>,
    pub notify: Notify,
    /// Regexes matched against the tail of a pane to detect "needs the human".
    pub waiting_patterns: Vec<String>,
    /// Also mark an agent as waiting after this many idle minutes.
    pub idle_minutes: Option<u32>,
    /// Run a background supervisor per session (waiting/timeout/cost/checkpoints).
    pub supervise: bool,
    /// Regex with one capture group that extracts USD cost from agent output.
    pub cost_pattern: Option<String>,
    /// Kill an agent whose cost exceeds this many USD.
    pub max_cost: Option<f64>,
    /// At most this many agents run at once; the rest are queued.
    pub max_parallel: Option<usize>,
    /// How to resume an agent, keyed by program name (`claude`) — `{prompt}` allowed.
    pub resume: BTreeMap<String, String>,
    pub sandbox: Sandbox,
    /// Editor for `gmux open` (default: $VISUAL, $EDITOR, then `code`).
    pub editor: Option<String>,
    /// Give each session its own dev-server port starting here (`GMUX_PORT`).
    pub port_base: Option<u16>,
    /// Refuse to merge when the agent's changes contain secrets.
    pub secret_scan: bool,
    /// Regexes of lines the secret scan should ignore.
    pub secret_allow: Vec<String>,
    /// Snapshot each running session's worktree this often ("5m"; "off" disables).
    pub checkpoint: Option<String>,
    /// Record session/agent/prompt in git notes and commit trailers.
    pub provenance: bool,
    /// Initialise submodules in new worktrees.
    pub submodules: bool,
    /// Directories to keep in new worktrees (sparse checkout, cone mode).
    pub sparse: Vec<String>,
    /// Text prepended to every prompt (project rules).
    pub context: Option<String>,
    /// File (relative to the repo root) prepended to every prompt.
    pub context_file: Option<String>,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            default_agent: None,
            agents: BTreeMap::new(),
            worktree_dir: None,
            commit_message: "gmux: {name} agent changes".into(),
            log_output: true,
            tmux_session: "gmux".into(),
            mouse: true,
            prefix: None,
            status_bar: StatusBar::default(),
            keys: Vec::new(),
            hooks: Vec::new(),
            provision: Provision::default(),
            timeout: None,
            verify: Vec::new(),
            notify: Notify::default(),
            waiting_patterns: default_waiting_patterns(),
            idle_minutes: None,
            supervise: true,
            cost_pattern: None,
            max_cost: None,
            max_parallel: None,
            resume: BTreeMap::new(),
            sandbox: Sandbox::default(),
            editor: None,
            port_base: None,
            secret_scan: true,
            secret_allow: Vec::new(),
            checkpoint: Some("5m".into()),
            provenance: true,
            submodules: true,
            sparse: Vec::new(),
            context: None,
            context_file: None,
        }
    }
}

/// Deep-merge `over` into `base`: objects merge, everything else is replaced.
pub fn merge_json(base: &mut Value, over: Value) {
    match (base, over) {
        (Value::Object(b), Value::Object(o)) => {
            for (k, v) in o {
                match b.get_mut(&k) {
                    Some(existing) => merge_json(existing, v),
                    None => {
                        b.insert(k, v);
                    }
                }
            }
        }
        (slot, v) => *slot = v,
    }
}

fn read_layer(path: &Path) -> Result<Option<Value>> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("cannot read {}", path.display())),
    };
    if text.trim().is_empty() {
        return Ok(None);
    }
    let v: Value = serde_json::from_str(&text)
        .with_context(|| format!("invalid JSON in {}", path.display()))?;
    if !v.is_object() {
        bail!("{} must contain a JSON object", path.display());
    }
    Ok(Some(v))
}

impl Config {
    /// Ordered list of files consulted for this working directory.
    pub fn layer_paths(repo_root: Option<&Path>, cwd: &Path) -> Vec<PathBuf> {
        let mut v = vec![home_dir().join(".gmuxrc"), gmux_home().join("config.json")];
        if let Some(root) = repo_root {
            v.push(root.join(".gmuxrc"));
            v.push(root.join(".gmux").join("config.json"));
        }
        v.push(cwd.join(".gmuxrc"));
        v
    }

    pub fn load(repo_root: Option<&Path>, cwd: &Path) -> Result<Config> {
        let mut merged = Value::Object(Default::default());
        for p in Self::layer_paths(repo_root, cwd) {
            if let Some(layer) = read_layer(&p)? {
                merge_json(&mut merged, layer);
            }
        }
        serde_json::from_value(merged).context("invalid gmux configuration")
    }

    /// Turn `-A` input into a concrete agent command. A preset name expands to
    /// its command; anything else is used verbatim.
    pub fn resolve_agent(&self, requested: Option<&str>) -> Result<String> {
        let chosen = requested
            .map(str::to_string)
            .or_else(|| self.default_agent.clone())
            .ok_or_else(|| {
                anyhow!("no agent configured: pass -A <agent> or set \"agent\" in .gmuxrc / ~/.gmux/config.json")
            })?;
        let chosen = chosen.trim();
        if chosen.is_empty() {
            bail!("agent command is empty");
        }
        Ok(self
            .agents
            .get(chosen)
            .cloned()
            .or_else(|| builtin_agent(chosen).map(str::to_string))
            .unwrap_or_else(|| chosen.to_string()))
    }

    /// The command that continues a previous run of `agent` in the same worktree.
    pub fn resume_command(&self, agent: &str) -> String {
        let label = agent
            .split_whitespace()
            .next()
            .and_then(|w| w.rsplit('/').next())
            .unwrap_or("");
        if let Some(r) = self.resume.get(label) {
            return r.clone();
        }
        match label {
            "claude" if !agent.contains("--continue") => format!("{agent} --continue"),
            _ => agent.to_string(),
        }
    }

    /// Project context (inline text and/or file) followed by the prompt.
    /// Seconds between automatic checkpoints, if enabled.
    pub fn checkpoint_secs(&self) -> Option<u64> {
        match self.checkpoint.as_deref() {
            None | Some("off") | Some("") => None,
            Some(t) => crate::util::parse_duration(t).ok(),
        }
    }

    pub fn with_context(&self, repo_root: &Path, prompt: &str) -> String {
        let mut parts: Vec<String> = Vec::new();
        if let Some(f) = &self.context_file {
            let p = expand_tilde(f);
            let p = if p.is_absolute() {
                p
            } else {
                repo_root.join(p)
            };
            if let Ok(t) = std::fs::read_to_string(p) {
                parts.push(t.trim().to_string());
            }
        }
        if let Some(c) = &self.context {
            parts.push(c.trim().to_string());
        }
        parts.push(prompt.to_string());
        parts.retain(|p| !p.is_empty());
        parts.join("\n\n")
    }

    pub fn worktree_base(&self, repo_root: &Path) -> PathBuf {
        if let Some(d) = &self.worktree_dir {
            let p = expand_tilde(d);
            return if p.is_absolute() {
                p
            } else {
                repo_root.join(p)
            };
        }
        let name = repo_root
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "repo".into());
        repo_root
            .parent()
            .unwrap_or(repo_root)
            .join("worktrees")
            .join(name)
    }

    pub fn commit_message_for(&self, name: &str) -> String {
        self.commit_message.replace("{name}", name)
    }
}

/// Presets that work without any configuration. Flags are those of each
/// tool's interactive mode; override them in `agents` if your version differs.
pub fn builtin_agent(name: &str) -> Option<&'static str> {
    match name {
        "claude" => Some("claude"),
        "codex" => Some("codex"),
        "gemini" => Some("gemini -i"),
        "aider" => Some("aider --message {prompt}"),
        _ => None,
    }
}

pub const BUILTIN_AGENTS: &[&str] = &["claude", "codex", "gemini", "aider"];

/// Build the shell snippet that runs `agent` with the prompt taken from
/// `$GMUX_PROMPT`. The prompt is never interpolated into the script text, so it
/// can contain any characters without being interpreted by the shell.
pub fn agent_script(agent: &str) -> String {
    const VAR: &str = "\"$GMUX_PROMPT\"";
    if agent.contains("{prompt}") {
        agent
            .replace("'{prompt}'", VAR)
            .replace("\"{prompt}\"", VAR)
            .replace("{prompt}", VAR)
    } else {
        format!("{agent} {VAR}")
    }
}

pub const SAMPLE_CONFIG: &str = r#"{
  "default_agent": "claude",
  "agents": {
    "claude": "claude",
    "codex": "codex",
    "aider": "aider --message {prompt}"
  },
  "commit_message": "gmux: {name} agent changes",
  "log_output": true,
  "mouse": true,
  "status_bar": { "enabled": true, "interval": 5, "git": true },
  "keys": [
    { "key": "g", "command": "display-popup -E -w 90% -h 90% 'gmux git status'", "description": "git status" },
    { "key": "G", "command": "display-popup -E -w 90% -h 90% 'gmux list --watch'", "description": "session dashboard" }
  ],
  "hooks": [
    { "event": "session-end", "command": "echo \"$SESSION_NAME finished\"" }
  ],
  "provision": {
    "copy": [".env", ".env.*"],
    "commands": [],
    "script": true
  }
}
"#;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn sample_config_is_valid() {
        let c: Config = serde_json::from_str(SAMPLE_CONFIG).unwrap();
        assert_eq!(c.default_agent.as_deref(), Some("claude"));
        assert_eq!(c.keys.len(), 2);
        assert_eq!(c.hooks[0].event, "session-end");
    }

    #[test]
    fn merge_is_deep_for_objects_and_replaces_arrays() {
        let mut a = json!({"agents": {"a": "1", "b": "2"}, "hooks": [1, 2], "mouse": true});
        merge_json(
            &mut a,
            json!({"agents": {"b": "X", "c": "3"}, "hooks": [9], "mouse": false}),
        );
        assert_eq!(
            a,
            json!({"agents": {"a": "1", "b": "X", "c": "3"}, "hooks": [9], "mouse": false})
        );
    }

    #[test]
    fn legacy_keys_still_parse() {
        let c: Config = serde_json::from_value(json!({
            "agent": "aider --message",
            "prefixKey": "C-a",
            "keyBindings": [{"key": "r", "command": "refresh-client"}]
        }))
        .unwrap();
        assert_eq!(c.default_agent.as_deref(), Some("aider --message"));
        assert_eq!(c.prefix.as_deref(), Some("C-a"));
        assert_eq!(c.keys[0].key, "r");
    }

    #[test]
    fn agent_resolution() {
        let mut c = Config::default();
        assert!(c.resolve_agent(None).is_err());
        c.agents.insert("cc".into(), "claude --verbose".into());
        c.default_agent = Some("cc".into());
        assert_eq!(c.resolve_agent(None).unwrap(), "claude --verbose");
        assert_eq!(c.resolve_agent(Some("codex")).unwrap(), "codex");
        assert_eq!(c.resolve_agent(Some("gemini")).unwrap(), "gemini -i");
        assert_eq!(c.resolve_agent(Some("./my-agent")).unwrap(), "./my-agent");
        assert!(c.resolve_agent(Some("  ")).is_err());
    }

    #[test]
    fn script_never_embeds_prompt() {
        assert_eq!(agent_script("claude"), "claude \"$GMUX_PROMPT\"");
        assert_eq!(
            agent_script("aider --message {prompt}"),
            "aider --message \"$GMUX_PROMPT\""
        );
        assert_eq!(
            agent_script("tool --p '{prompt}' -x"),
            "tool --p \"$GMUX_PROMPT\" -x"
        );
        assert_eq!(agent_script("tool \"{prompt}\""), "tool \"$GMUX_PROMPT\"");
        assert_eq!(
            agent_script("a {prompt} b {prompt}"),
            "a \"$GMUX_PROMPT\" b \"$GMUX_PROMPT\""
        );
    }

    #[test]
    fn worktree_base_default_and_override() {
        let mut c = Config::default();
        assert_eq!(
            c.worktree_base(Path::new("/src/proj")),
            PathBuf::from("/src/worktrees/proj")
        );
        c.worktree_dir = Some("/wt".into());
        assert_eq!(
            c.worktree_base(Path::new("/src/proj")),
            PathBuf::from("/wt")
        );
        c.worktree_dir = Some(".wt".into());
        assert_eq!(
            c.worktree_base(Path::new("/src/proj")),
            PathBuf::from("/src/proj/.wt")
        );
    }

    #[test]
    fn resume_and_context() {
        let mut c = Config::default();
        assert_eq!(c.resume_command("claude"), "claude --continue");
        assert_eq!(c.resume_command("claude --continue"), "claude --continue");
        assert_eq!(c.resume_command("/bin/x --y"), "/bin/x --y");
        c.resume.insert("aider".into(), "aider --restore".into());
        assert_eq!(
            c.resume_command("aider --message {prompt}"),
            "aider --restore"
        );
        c.context = Some("RULES".into());
        assert_eq!(c.with_context(Path::new("/"), "go"), "RULES\n\ngo");
        assert_eq!(Config::default().with_context(Path::new("/"), "go"), "go");
    }

    #[test]
    fn commit_message_template() {
        assert_eq!(
            Config::default().commit_message_for("x"),
            "gmux: x agent changes"
        );
    }
}
