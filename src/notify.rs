//! Notifications: desktop, ntfy and webhooks. Failures are reported as
//! warnings and never affect the operation that triggered them.

use crate::config::Config;
use crate::store::Session;
use crate::ui;
use std::process::{Command, Stdio};
use std::time::Duration;

/// Human text for an event.
pub fn describe(event: &str, s: &Session) -> String {
    let what = match event {
        "done" => "finished successfully".to_string(),
        "failed" => format!("failed (exit {})", s.exit_code.unwrap_or(-1)),
        "waiting" => "is waiting for you".to_string(),
        "lost" => "lost its tmux pane".to_string(),
        "timeout" => "timed out and was stopped".to_string(),
        "budget" => "exceeded its cost budget and was stopped".to_string(),
        other => other.to_string(),
    };
    format!("{} {what}", s.name)
}

pub fn notify(cfg: &Config, event: &str, s: &Session) {
    if std::env::var_os("GMUX_NO_NOTIFY").is_some() {
        return;
    }
    if !cfg.notify.on.iter().any(|e| e == event) {
        return;
    }
    let title = format!("gmux · {event}");
    let msg = describe(event, s);
    if cfg.notify.desktop {
        desktop(&title, &msg);
    }
    if let Some(url) = &cfg.notify.ntfy {
        let r = ureq::post(url)
            .timeout(Duration::from_secs(5))
            .set("Title", &title)
            .send_string(&msg);
        if let Err(e) = r {
            ui::warn(format!("ntfy notification failed: {e}"));
        }
    }
    if let Some(url) = &cfg.notify.webhook {
        let body = serde_json::json!({ "text": format!("{title}: {msg}"), "content": format!("{title}: {msg}") });
        if let Err(e) = ureq::post(url)
            .timeout(Duration::from_secs(5))
            .send_json(body)
        {
            ui::warn(format!("webhook notification failed: {e}"));
        }
    }
}

fn desktop(title: &str, msg: &str) {
    // Message and title travel as argv, never inside script text.
    let ok = if cfg!(target_os = "macos") {
        Command::new("osascript")
            .args([
                "-e",
                "on run argv",
                "-e",
                "display notification (item 1 of argv) with title (item 2 of argv)",
                "-e",
                "end run",
                msg,
                title,
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    } else {
        Command::new("notify-send")
            .args([title, msg])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    };
    let _ = ok; // no notifier installed is a normal situation, not an error
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{sample, Status};

    #[test]
    fn descriptions() {
        let mut s = sample("a-1", "fix");
        assert_eq!(describe("done", &s), "fix finished successfully");
        s.status = Status::Failed;
        s.exit_code = Some(3);
        assert_eq!(describe("failed", &s), "fix failed (exit 3)");
        assert!(describe("waiting", &s).contains("waiting"));
    }
}
