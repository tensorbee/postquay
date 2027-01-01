//! Entry point for the client, local service and self-hosted server.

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
mod content_guard;
mod contract;
mod doctor;
mod domain;
mod file_io;
mod fleet_binding;
#[cfg_attr(not(unix), allow(dead_code))]
mod focused_briefing;
mod ipc;
mod journal;
mod legacy;
mod lifecycle;
#[cfg_attr(not(unix), allow(dead_code))]
mod memory_mcp;
mod messages;
mod names;
mod personal_preferences;
#[cfg_attr(not(unix), allow(dead_code))]
mod profiles;
mod release;
mod retention;
mod review;
mod review_local;
mod review_target;
mod self_update;
mod server;
mod service;
mod session;
mod shared_task_local;
mod skills;
mod snapshot;
mod spool;
mod startup_brief;
mod supervisor;
mod sync;
mod sync_paths;
mod sync_quarantine;
mod task_capture;
mod task_checkout;
mod task_lifecycle;
mod task_memory;
mod task_publication;
mod terminal_text;
mod threads;
mod wake;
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
