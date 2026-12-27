#![warn(clippy::pedantic)]

mod cli;
mod config;
mod error;
mod imap;
mod mime;
mod send;
mod util;

use std::process::ExitCode;

use clap::Parser;

use cli::Cli;

fn main() -> ExitCode {
    let cli = Cli::parse();
    match cli::run(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("k0mail: error: {err}");
            ExitCode::from(err.exit_code())
        }
    }
}
