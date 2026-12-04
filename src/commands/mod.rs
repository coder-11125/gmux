//! Command handlers. `run` is the single dispatch point from the parsed CLI.

pub mod diff;
pub mod doctor;
pub mod flow;
pub mod gc;
pub mod gitcmd;
pub mod history;
pub mod init;
pub mod land;
pub mod launch;
pub mod misc;
pub mod orch;
pub mod pane;
pub mod records;
pub mod sessions;
pub mod tmuxconf;
pub mod update;
pub mod window;

use crate::cli::{Cli, Command};
use anyhow::Result;
use clap::CommandFactory;

pub fn run(cli: Cli) -> Result<()> {
    match cli.command {
        None => {
            if cli.launch.session.is_none() {
                Cli::command().print_help()?;
                println!();
                return Ok(());
            }
            launch::run(cli.launch)
        }
        Some(Command::Run(a)) => launch::run(a),
        Some(Command::List {
            json,
            verbose,
            watch,
        }) => sessions::list(json, verbose, watch),
        Some(Command::Status { session }) => sessions::status(&session),
        Some(Command::Attach { session, read_only }) => sessions::attach(&session, read_only),
        Some(Command::Detach { session, all }) => sessions::detach(session.as_deref(), all),
        Some(Command::Kill {
            session,
            window,
            pane,
            yes,
        }) => sessions::kill(session, window, pane, yes),
        Some(Command::Rename { session, new_name }) => sessions::rename(&session, &new_name),
        Some(Command::Finish(a)) => sessions::finish(a),
        Some(Command::Send {
            session,
            text,
            no_enter,
        }) => sessions::send(&session, &text, !no_enter),
        Some(Command::Log {
            session,
            follow,
            lines,
        }) => sessions::log(&session, follow, lines),
        Some(Command::Diff {
            session,
            stat,
            name_only,
            staged,
            base,
            path,
            no_pager,
        }) => diff::run(
            session.as_deref(),
            stat,
            name_only,
            staged,
            base,
            path,
            no_pager,
        ),
        Some(Command::Git(a)) => gitcmd::run(a),
        Some(Command::Window(c)) => window::run(c),
        Some(Command::Pane(c)) => pane::run(c),
        Some(Command::Doctor { json, fix, verbose }) => doctor::run(json, fix, verbose),
        Some(Command::Stats { json }) => misc::stats(json),
        Some(Command::Export { output }) => misc::export(output),
        Some(Command::Config(c)) => misc::config(c),
        Some(Command::TmuxConf { write, apply }) => tmuxconf::run(write, apply),
        Some(Command::StatusLine { path }) => tmuxconf::status_line(path),
        Some(Command::Completions { shell }) => misc::completions(shell),
        Some(Command::Update {
            check,
            force,
            version,
        }) => update::run(check, force, version),
        Some(Command::Verify { session, fix }) => sessions::verify(&session, fix),
        Some(Command::Resume {
            session,
            prompt,
            agent,
        }) => sessions::resume(&session, prompt.as_deref(), agent.as_deref()),
        Some(Command::Ask {
            session,
            text,
            wait,
        }) => sessions::ask(&session, &text, &wait),
        Some(Command::Batch {
            file,
            wait,
            auto_merge,
            max_parallel,
        }) => orch::batch(file, wait, auto_merge, max_parallel),
        Some(Command::Overlap { json }) => orch::overlap(json),
        Some(Command::Compare { name, verify }) => orch::compare(&name, verify),
        Some(Command::Pick {
            name,
            id,
            best,
            yes,
            no_verify,
        }) => orch::pick(&name, id.as_deref(), best, yes, no_verify),
        Some(Command::Review {
            session,
            list,
            reject,
            hunks,
        }) => land::review(&session, list, reject, hunks),
        Some(Command::Issue { number, launch }) => land::issue(number, launch.into_launch()),
        Some(Command::ReviewPr { number, launch }) => land::review_pr(number, launch.into_launch()),
        Some(Command::Checkpoint { session, message }) => history::checkpoint(&session, &message),
        Some(Command::Checkpoints { session }) => history::checkpoints(&session),
        Some(Command::Undo { session, which }) => history::undo(&session, &which),
        Some(Command::Provenance { rev }) => history::provenance(rev.as_deref()),
        Some(Command::Gc {
            older,
            prune,
            force,
            yes,
        }) => gc::gc(older, prune, force, yes),
        Some(Command::Scan { session }) => gc::scan(&session),
        Some(Command::Tile { all, attach }) => flow::tile(all, attach),
        Some(Command::Jump { session }) => flow::jump(session.as_deref()),
        Some(Command::Restore { sessions, all }) => flow::restore(&sessions, all),
        Some(Command::Path { session }) => flow::path(&session),
        Some(Command::ShellInit { shell }) => flow::shell_init(&shell),
        Some(Command::Prompt) => flow::prompt(),
        Some(Command::Open { session, editor }) => flow::open(&session, editor.as_deref()),
        Some(Command::Remote { host, args }) => flow::remote(&host, &args),
        Some(Command::Init { yes, print, force }) => init::run(yes, print, force),
        Some(Command::History {
            search,
            limit,
            json,
        }) => records::history(search.as_deref(), limit, json),
        Some(Command::Report { session, output }) => records::report(&session, output),
        Some(Command::Replay {
            session,
            raw,
            lines,
        }) => records::replay(&session, raw, lines),
        Some(Command::Man { dir }) => init::man(dir.as_deref()),
        Some(Command::Mcp) => crate::mcp::serve(),
        Some(Command::Ui) => crate::tui::run(),
        Some(Command::Prompts) => misc::prompts(),
        Some(Command::Agents) => misc::agents(),
        Some(Command::Watch { once }) => sessions::watch(once),
        Some(Command::Supervise { id }) => sessions::supervise(&id),
        Some(Command::Exit { id, code }) => sessions::record_exit(&id, code),
    }
}
