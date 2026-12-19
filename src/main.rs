use std::process::ExitCode;

use ananas_shield::cli::Cli;
use clap::Parser;

fn main() -> ExitCode {
    let cli = Cli::parse();
    match ananas_shield::run(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("ananas-shield: {err}");
            ExitCode::FAILURE
        }
    }
}
