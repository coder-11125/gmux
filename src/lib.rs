//! gmux: run AI coding agents in isolated git worktrees, supervised through tmux.

pub mod cli;
pub mod commands;
pub mod config;
pub mod git;
pub mod hooks;
pub mod provision;
pub mod session;
pub mod store;
pub mod tmux;
pub mod ui;
pub mod util;
