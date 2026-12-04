//! `gmux pane ...`: tmux pane management, addressed by pane id.

use crate::cli::{OnOff, PaneCmd};
use crate::hooks::{self, Context as HookCtx};
use crate::session::{check_tmux, Env};
use crate::tmux::{Dir, Tmux};
use crate::ui::{self, Cell, Color};
use anyhow::{bail, Result};

fn parse_dir(s: &str) -> Result<Dir> {
    Ok(match s.to_ascii_lowercase().as_str() {
        "up" | "u" => Dir::Up,
        "down" | "d" => Dir::Down,
        "left" | "l" => Dir::Left,
        "right" | "r" => Dir::Right,
        other => bail!("unknown direction '{other}'; use up, down, left or right"),
    })
}

/// `true` for a side-by-side split.
fn parse_split(s: &str) -> Result<bool> {
    match s.to_ascii_lowercase().as_str() {
        "horizontal" | "h" => Ok(true),
        "vertical" | "v" => Ok(false),
        other => bail!("unknown split direction '{other}'; use horizontal or vertical"),
    }
}

fn target(t: &Tmux, explicit: Option<String>) -> Result<String> {
    match explicit {
        Some(p) => Ok(p),
        None => t.current_pane(),
    }
}

pub fn run(cmd: PaneCmd) -> Result<()> {
    check_tmux()?;
    let env = Env::load()?;
    let t = &env.tmux;
    match cmd {
        PaneCmd::List { window } => {
            let window = match window {
                Some(w) => Some(w),
                None if t.inside() => Some(t.current_window()?),
                None => None,
            };
            let panes = t.list_panes(window.as_deref())?;
            if panes.is_empty() {
                println!("  No panes.");
                return Ok(());
            }
            let rows: Vec<Vec<Cell>> = panes
                .iter()
                .map(|p| {
                    vec![
                        if p.active {
                            Cell::colored(p.id.clone(), Color::Green)
                        } else {
                            Cell::plain(p.id.clone())
                        },
                        Cell::plain(p.window_id.clone()),
                        Cell::plain(p.index.to_string()),
                        Cell::plain(format!("{}x{}", p.width, p.height)),
                        Cell::plain(p.command.clone()),
                        Cell::plain(p.path.clone()),
                    ]
                })
                .collect();
            print!(
                "{}",
                ui::table(
                    &["PANE", "WINDOW", "INDEX", "SIZE", "COMMAND", "PATH"],
                    &rows
                )
            );
            Ok(())
        }
        PaneCmd::Split {
            direction,
            size,
            target: tgt,
            dir,
        } => {
            let horizontal = parse_split(&direction)?;
            let tgt = target(t, tgt)?;
            let dir = match dir {
                Some(d) => d,
                None => std::env::current_dir()?,
            };
            let p = t.split_window(&tgt, &dir, horizontal, size.as_deref(), &[], &[])?;
            hooks::fire(
                &env.cfg,
                "pane-create",
                &HookCtx {
                    pane_id: p.clone(),
                    ..Default::default()
                },
            );
            ui::ok(format!("created pane {p}"));
            Ok(())
        }
        PaneCmd::Resize {
            direction,
            amount,
            target: tgt,
        } => {
            let tgt = target(t, tgt)?;
            t.resize_pane(&tgt, parse_dir(&direction)?, amount)
        }
        PaneCmd::Zoom { target: tgt } => {
            let tgt = target(t, tgt)?;
            t.zoom_pane(&tgt)
        }
        PaneCmd::Break { target: tgt } => {
            let tgt = target(t, tgt)?;
            let w = t.break_pane(&tgt, None)?;
            ui::ok(format!("pane {tgt} is now window {w}"));
            Ok(())
        }
        PaneCmd::Join {
            src,
            dst,
            direction,
        } => {
            t.join_pane(&src, &dst, parse_split(&direction)?)?;
            ui::ok(format!("joined {src} into {dst}"));
            Ok(())
        }
        PaneCmd::Kill { target: tgt } => {
            let tgt = target(t, tgt)?;
            t.kill_pane(&tgt)?;
            hooks::fire(
                &env.cfg,
                "pane-kill",
                &HookCtx {
                    pane_id: tgt.clone(),
                    ..Default::default()
                },
            );
            ui::ok(format!("killed pane {tgt}"));
            Ok(())
        }
        PaneCmd::Title { target: tgt, title } => t.set_pane_title(&tgt, &title),
        PaneCmd::Select { target: tgt } => match parse_dir(&tgt) {
            Ok(d) => t.select_pane_dir(d),
            Err(_) => t.select_pane(&tgt),
        },
        PaneCmd::Swap { a, b } => t.swap_panes(&a, &b),
        PaneCmd::Sync { state, window } => {
            let w = match window {
                Some(w) => w,
                None => t.current_window()?,
            };
            t.set_synchronize(&w, state == OnOff::On)?;
            ui::ok(format!(
                "{w}: pane synchronization {}",
                if state == OnOff::On { "on" } else { "off" }
            ));
            Ok(())
        }
        PaneCmd::Capture { target: tgt, lines } => {
            let tgt = target(t, tgt)?;
            print!("{}", t.capture_pane(&tgt, lines)?);
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn directions() {
        assert_eq!(parse_dir("Up").unwrap(), Dir::Up);
        assert_eq!(parse_dir("r").unwrap(), Dir::Right);
        assert!(parse_dir("sideways").is_err());
        assert!(parse_split("h").unwrap());
        assert!(!parse_split("vertical").unwrap());
        assert!(parse_split("x").is_err());
    }
}
