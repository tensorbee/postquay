//! Offline interactive prototype and CLI entry point. No service connections or
//! filesystem writes. Only the explicit `demo` command opens sample data.

mod cli;
mod coordinator;
mod domain;
#[allow(dead_code)] // Wired to the daemon in F-010.
mod journal;
mod model;
mod ui;
mod work;

use std::process::ExitCode;

fn main() -> ExitCode {
    cli::run(std::env::args().skip(1).collect())
}

#[cfg(test)]
mod tests;
