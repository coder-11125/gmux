//! `gmux window ...`: tmux window management, addressed by window id.

use crate::cli::WindowCmd;
use crate::hooks::{self, Context as HookCtx};
use crate::session::{check_tmux, Env};
use crate::tmux::LAYOUTS;
use crate::ui::{self, Cell, Color};
use anyhow::{bail, Result};

pub fn run(cmd: WindowCmd) -> Result<()> {
    check_tmux()?;
    let env = Env::load()?;
    let t = &env.tmux;
    match cmd {
        WindowCmd::List { session } => {
            let windows = t.list_windows(session.as_deref())?;
            if windows.is_empty() {
                println!("  No windows (is a tmux server running?)");
                return Ok(());
            }
            let rows: Vec<Vec<Cell>> = windows
                .iter()
                .map(|w| {
                    vec![
                        Cell::plain(w.session.clone()),
                        if w.active {
                            Cell::colored(w.id.clone(), Color::Green)
                        } else {
                            Cell::plain(w.id.clone())
                        },
                        Cell::plain(w.index.to_string()),
                        Cell::plain(w.panes.to_string()),
                        Cell::plain(w.name.clone()),
                    ]
                })
                .collect();
            print!(
                "{}",
                ui::table(&["SESSION", "ID", "INDEX", "PANES", "NAME"], &rows)
            );
            Ok(())
        }
        WindowCmd::Create { name, dir } => {
            let dir = match dir {
                Some(d) => d,
                None => std::env::current_dir()?,
            };
            let session = match t.current_session() {
                Some(s) => s,
                None => {
                    t.ensure_session(&env.cfg.tmux_session, &dir)?;
                    env.cfg.tmux_session.clone()
                }
            };
            let (w, p) = t.new_window(&session, &dir, &name, &[], &[])?;
            hooks::fire(
                &env.cfg,
                "window-create",
                &HookCtx {
                    window_id: w.clone(),
                    pane_id: p,
                    ..Default::default()
                },
            );
            ui::ok(format!("created window {w} '{name}' in session {session}"));
            Ok(())
        }
        WindowCmd::Kill { id } => {
            let id = match id {
                Some(i) => i,
                None => t.current_window()?,
            };
            t.kill_window(&id)?;
            hooks::fire(
                &env.cfg,
                "window-kill",
                &HookCtx {
                    window_id: id.clone(),
                    ..Default::default()
                },
            );
            ui::ok(format!("killed window {id}"));
            Ok(())
        }
        WindowCmd::Rename { id, name } => {
            t.rename_window(&id, &name)?;
            ui::ok(format!("renamed {id} to '{name}'"));
            Ok(())
        }
        WindowCmd::Swap { a, b } => {
            t.swap_windows(&a, &b)?;
            ui::ok(format!("swapped {a} and {b}"));
            Ok(())
        }
        WindowCmd::Select { id } => t.select_window(&id),
        WindowCmd::Next => t.exec(&["next-window"]).map(|_| ()),
        WindowCmd::Prev => t.exec(&["previous-window"]).map(|_| ()),
        WindowCmd::Layout { layout, window } => {
            if !LAYOUTS.contains(&layout.as_str()) {
                bail!(
                    "unknown layout '{layout}'; use one of: {}",
                    LAYOUTS.join(", ")
                );
            }
            let w = match window {
                Some(w) => w,
                None => t.current_window()?,
            };
            t.select_layout(&w, &layout)?;
            ui::ok(format!("{w}: layout {layout}"));
            Ok(())
        }
    }
}
