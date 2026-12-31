//! Offline prototype, foreground local service and CLI entry point. Only the
//! explicit `demo` command opens sample data.

// The next program may close the pipe before all is written, like `head`. The
// command itself has done its work then, so it ends as it would have. The macros
// of the standard library panic there.
macro_rules! print {
    ($($text:tt)*) => { $crate::write_out(std::io::stdout(), format_args!($($text)*)) };
}
macro_rules! println {
    () => { print!("\n") };
    ($($text:tt)*) => { print!("{}\n", format_args!($($text)*)) };
}
macro_rules! eprint {
    ($($text:tt)*) => { $crate::write_out(std::io::stderr(), format_args!($($text)*)) };
}
macro_rules! eprintln {
    () => { eprint!("\n") };
    ($($text:tt)*) => { eprint!("{}\n", format_args!($($text)*)) };
}

mod attachments;
mod backup;
#[cfg_attr(not(unix), allow(dead_code))]
mod bindings;
mod claims;
mod cli;
mod client;
mod contract;
mod coordinator;
mod doctor;
mod domain;
mod file_io;
mod ipc;
#[cfg_attr(not(unix), allow(dead_code))]
mod journal;
mod legacy;
mod lifecycle;
#[cfg_attr(not(unix), allow(dead_code))]
mod memory_mcp;
mod messages;
mod model;
mod names;
mod personal_preferences;
mod preferences_tui;
#[cfg_attr(not(unix), allow(dead_code))]
mod profiles;
mod release;
mod retention;
mod review;
mod review_local;
mod review_target;
mod review_tui;
mod self_update;
mod server;
mod service;
mod session;
mod shared_task_local;
mod skills;
mod snapshot;
mod spool;
mod supervisor;
mod sync;
mod sync_quarantine;
mod task_capture;
mod task_checkout;
mod task_cleanup_tui;
mod task_lifecycle;
mod task_memory;
mod task_publication;
mod task_share_tui;
mod task_tui;
mod terminal;
mod threads;
mod tui;
mod ui;
mod wake;
mod work;
mod workers;

use std::process::ExitCode;

fn write_out(mut to: impl std::io::Write, text: std::fmt::Arguments<'_>) {
    match to.write_fmt(text) {
        Err(error) if error.kind() != std::io::ErrorKind::BrokenPipe => {
            panic!("the output cannot be written: {error}")
        }
        _ => {}
    }
}

fn main() -> ExitCode {
    cli::own_arguments().map_or_else(cli::refuse_arguments, cli::run)
}

#[cfg(test)]
mod tests;
