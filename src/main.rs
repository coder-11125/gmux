use clap::Parser;
use gmux::{cli::Cli, commands, ui};

fn main() {
    // Rust ignores SIGPIPE by default, which turns `gmux list | head` into a
    // panic. Restore the conventional behaviour for a command-line tool.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
    let cli = Cli::parse();
    if let Err(e) = commands::run(cli) {
        ui::error(format!("{e:#}"));
        std::process::exit(1);
    }
}
