//! Offline prototype, foreground local service and CLI entry point. Only the
//! explicit `demo` command opens sample data.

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
mod messages;
mod model;
mod names;
#[cfg_attr(not(unix), allow(dead_code))]
mod profiles;
mod release;
mod retention;
mod self_update;
mod server;
mod service;
mod session;
mod skills;
mod snapshot;
mod spool;
mod supervisor;
mod sync;
mod sync_quarantine;
mod terminal;
mod threads;
mod tui;
mod ui;
mod wake;
mod work;
mod workers;

use std::process::ExitCode;

fn main() -> ExitCode {
    cli::own_arguments().map_or_else(cli::refuse_arguments, cli::run)
}

#[cfg(test)]
mod tests;
