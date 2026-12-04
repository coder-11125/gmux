//! `gmux mcp`: a Model Context Protocol server on stdio, so an agent (or any
//! MCP client) can start and supervise other agents through gmux.
//!
//! Transport: newline-delimited JSON-RPC 2.0. Every tool shells out to this
//! same binary with an explicit argv, so tools behave exactly like the CLI and
//! nothing is ever interpreted by a shell.

use anyhow::Result;
use serde_json::{json, Value};
use std::io::{BufRead, Write};

pub const PROTOCOL: &str = "2024-11-05";

/// Runs gmux with `args` and returns (exit code, combined output).
pub type Runner<'a> = &'a dyn Fn(&[String]) -> (i32, String);

fn tool(name: &str, desc: &str, props: Value, required: &[&str]) -> Value {
    json!({
        "name": name,
        "description": desc,
        "inputSchema": {"type": "object", "properties": props, "required": required}
    })
}

pub fn tools() -> Vec<Value> {
    let s = |d: &str| json!({"type": "string", "description": d});
    vec![
        tool("gmux_list", "List gmux sessions (JSON): status, branch, commits ahead, waiting flag.", json!({}), &[]),
        tool(
            "gmux_launch",
            "Start AI agent(s) in isolated git worktrees. Returns immediately; poll gmux_list.",
            json!({
                "name": s("Session name (letters, digits, - _ .)"),
                "prompt": s("The task for the agent"),
                "agent": s("Agent preset or command (default: configured agent)"),
                "count": {"type": "integer", "description": "Number of agents (a race when > 1)"},
                "base": s("Branch or commit to start from"),
                "timeout": s("Stop the agent after this long, e.g. 30m"),
                "needs": {"type": "array", "items": {"type": "string"}, "description": "Sessions that must finish first"}
            }),
            &["name", "prompt"],
        ),
        tool("gmux_status", "Everything about one session.", json!({"session": s("Session name or id")}), &["session"]),
        tool(
            "gmux_log",
            "Recent output of a session's agent.",
            json!({"session": s("Session name or id"), "lines": {"type": "integer"}}),
            &["session"],
        ),
        tool(
            "gmux_diff",
            "Everything a session changed versus where it started.",
            json!({"session": s("Session name or id"), "stat": {"type": "boolean"}}),
            &["session"],
        ),
        tool(
            "gmux_ask",
            "Send a follow-up prompt to a session (waits for the agent to be idle; resumes it if it exited).",
            json!({"session": s("Session name or id"), "text": s("The follow-up")}),
            &["session", "text"],
        ),
        tool(
            "gmux_finish",
            "Wrap up a session: merge, squash, discard or keep. Discard requires confirm=true.",
            json!({
                "session": s("Session name or id"),
                "action": {"type": "string", "enum": ["merge", "squash", "discard", "keep"]},
                "confirm": {"type": "boolean", "description": "Required for discard"},
                "rebase": {"type": "boolean"}
            }),
            &["session", "action"],
        ),
    ]
}

fn arg_str<'a>(args: &'a Value, k: &str) -> Result<&'a str, String> {
    args[k]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("missing required argument '{k}'"))
}

/// A session reference must never be mistaken for a command-line flag.
fn session_arg(args: &Value) -> Result<String, String> {
    let s = arg_str(args, "session")?;
    if s.starts_with('-') {
        return Err("session names cannot start with '-'".into());
    }
    Ok(s.to_string())
}

/// Translate a tool call into gmux argv.
pub fn argv_for(name: &str, a: &Value) -> Result<Vec<String>, String> {
    let v = |xs: &[&str]| xs.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    Ok(match name {
        "gmux_list" => v(&["list", "--json"]),
        "gmux_status" => vec!["status".into(), session_arg(a)?],
        "gmux_log" => {
            let mut x = vec!["log".into(), session_arg(a)?];
            if let Some(n) = a["lines"].as_u64() {
                x.extend(["-n".into(), n.to_string()]);
            }
            x
        }
        "gmux_diff" => {
            let mut x = vec!["diff".into(), session_arg(a)?, "--no-pager".into()];
            if a["stat"].as_bool().unwrap_or(false) {
                x.push("--stat".into());
            }
            x
        }
        "gmux_ask" => vec![
            "ask".into(),
            session_arg(a)?,
            "--".into(),
            arg_str(a, "text")?.to_string(),
        ],
        "gmux_finish" => {
            let session = session_arg(a)?;
            let action = arg_str(a, "action")?;
            let mut x = vec!["finish".into(), session];
            match action {
                "merge" | "squash" | "keep" => x.push(format!("--{action}")),
                "discard" => {
                    if !a["confirm"].as_bool().unwrap_or(false) {
                        return Err("discard destroys work; call again with confirm=true".into());
                    }
                    x.extend(["--discard".into(), "--yes".into()]);
                }
                other => return Err(format!("unknown action '{other}'")),
            }
            if a["rebase"].as_bool().unwrap_or(false) {
                x.push("--rebase".into());
            }
            x
        }
        "gmux_launch" => {
            let name = arg_str(a, "name")?;
            if name.starts_with('-') {
                return Err("session names cannot start with '-'".into());
            }
            let mut x = vec!["run".to_string()];
            for (key, flag) in [
                ("agent", "-A"),
                ("base", "--base"),
                ("timeout", "--timeout"),
            ] {
                if let Some(val) = a[key].as_str().filter(|s| !s.is_empty()) {
                    x.extend([flag.to_string(), val.to_string()]);
                }
            }
            if let Some(n) = a["count"].as_u64() {
                x.extend(["-a".into(), n.to_string()]);
            }
            if let Some(list) = a["needs"].as_array() {
                for n in list.iter().filter_map(Value::as_str) {
                    x.extend(["--needs".into(), n.to_string()]);
                }
            }
            x.push("--".into());
            x.push(name.to_string());
            x.push(arg_str(a, "prompt")?.to_string());
            x
        }
        other => return Err(format!("unknown tool '{other}'")),
    })
}

fn ok(id: &Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}
fn err(id: &Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

/// Handle one request; `None` for notifications (which get no reply).
pub fn handle(req: &Value, run: Runner) -> Option<Value> {
    let id = req.get("id").cloned()?;
    let method = req["method"].as_str().unwrap_or("");
    Some(match method {
        "initialize" => ok(
            &id,
            json!({
                "protocolVersion": req["params"]["protocolVersion"].as_str().unwrap_or(PROTOCOL),
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "gmux", "version": env!("CARGO_PKG_VERSION")}
            }),
        ),
        "ping" => ok(&id, json!({})),
        "tools/list" => ok(&id, json!({"tools": tools()})),
        "tools/call" => {
            let name = req["params"]["name"].as_str().unwrap_or("");
            let args = &req["params"]["arguments"];
            match argv_for(name, args) {
                Err(msg) => ok(
                    &id,
                    json!({"content": [{"type": "text", "text": msg}], "isError": true}),
                ),
                Ok(argv) => {
                    let (code, text) = run(&argv);
                    ok(
                        &id,
                        json!({"content": [{"type": "text", "text": text}], "isError": code != 0}),
                    )
                }
            }
        }
        _ => err(&id, -32601, &format!("method not found: {method}")),
    })
}

pub fn serve() -> Result<()> {
    let exe = std::env::current_exe()?;
    let runner = move |args: &[String]| -> (i32, String) {
        match std::process::Command::new(&exe)
            .args(args)
            .env("NO_COLOR", "1")
            .stdin(std::process::Stdio::null())
            .output()
        {
            Ok(o) => {
                let mut text = String::from_utf8_lossy(&o.stdout).into_owned();
                text.push_str(&String::from_utf8_lossy(&o.stderr));
                (o.status.code().unwrap_or(1), text.trim().to_string())
            }
            Err(e) => (1, format!("cannot run gmux: {e}")),
        }
    };
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    for line in stdin.lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let reply = match serde_json::from_str::<Value>(&line) {
            Ok(req) => handle(&req, &runner),
            Err(e) => Some(err(&Value::Null, -32700, &format!("parse error: {e}"))),
        };
        if let Some(r) = reply {
            writeln!(stdout, "{r}")?;
            stdout.flush()?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake(args: &[String]) -> (i32, String) {
        (0, format!("ran: {}", args.join(" | ")))
    }

    #[test]
    fn protocol_basics() {
        let init = handle(&json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26"}}), &fake).unwrap();
        assert_eq!(init["result"]["protocolVersion"], "2025-03-26");
        assert_eq!(init["result"]["serverInfo"]["name"], "gmux");
        assert!(handle(
            &json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
            &fake
        )
        .is_none());
        let list = handle(
            &json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
            &fake,
        )
        .unwrap();
        assert_eq!(list["result"]["tools"].as_array().unwrap().len(), 7);
        let bad = handle(&json!({"jsonrpc":"2.0","id":3,"method":"nope"}), &fake).unwrap();
        assert_eq!(bad["error"]["code"], -32601);
    }

    #[test]
    fn launch_argv_is_positional_after_double_dash() {
        let a =
            json!({"name":"fix","prompt":"--rm -rf $(x)","agent":"claude","count":2,"needs":["a"]});
        let v = argv_for("gmux_launch", &a).unwrap();
        assert_eq!(
            v,
            [
                "run",
                "-A",
                "claude",
                "-a",
                "2",
                "--needs",
                "a",
                "--",
                "fix",
                "--rm -rf $(x)"
            ]
        );
        assert!(argv_for("gmux_launch", &json!({"name":"-x","prompt":"p"})).is_err());
        assert!(argv_for("gmux_launch", &json!({"name":"x"})).is_err());
    }

    #[test]
    fn sessions_cannot_smuggle_flags_and_discard_needs_confirmation() {
        assert!(argv_for("gmux_status", &json!({"session":"--json"})).is_err());
        assert!(argv_for("gmux_finish", &json!({"session":"a","action":"discard"})).is_err());
        let v = argv_for(
            "gmux_finish",
            &json!({"session":"a","action":"discard","confirm":true}),
        )
        .unwrap();
        assert_eq!(v, ["finish", "a", "--discard", "--yes"]);
        let v = argv_for(
            "gmux_finish",
            &json!({"session":"a","action":"merge","rebase":true}),
        )
        .unwrap();
        assert_eq!(v, ["finish", "a", "--merge", "--rebase"]);
        let v = argv_for("gmux_ask", &json!({"session":"a","text":"-hi"})).unwrap();
        assert_eq!(v, ["ask", "a", "--", "-hi"]);
    }

    #[test]
    fn tool_call_reports_errors_in_band() {
        let call = |name: &str, args: Value| {
            handle(&json!({"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":name,"arguments":args}}), &fake).unwrap()
        };
        let r = call("gmux_list", json!({}));
        assert_eq!(r["result"]["isError"], false);
        assert!(r["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("list | --json"));
        let r = call("gmux_status", json!({}));
        assert_eq!(r["result"]["isError"], true);
    }
}
