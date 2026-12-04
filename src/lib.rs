//! gmux: run AI coding agents in isolated git worktrees, supervised through tmux.

pub mod cli;
pub mod commands;
pub mod config;
pub mod git;
pub mod hooks;
pub mod mcp;
pub mod notify;
pub mod prompts;
pub mod provision;
pub mod sandbox;
pub mod secrets;
pub mod session;
pub mod store;
pub mod supervise;
pub mod tmux;
pub mod tui;
pub mod ui;
pub mod util;
pub mod verify;
