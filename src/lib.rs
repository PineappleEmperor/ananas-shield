pub mod cli;
pub mod config;
pub mod error;
pub mod git;

use cli::{Cli, Command};
use error::{Result, ShieldError};

pub fn run(cli: Cli) -> Result<()> {
    match cli.command {
        Command::Sync { .. } => Err(ShieldError::NotImplemented("sync".to_owned())),
        Command::Hook { .. } => Err(ShieldError::NotImplemented("hook".to_owned())),
        Command::Verify { .. } => Err(ShieldError::NotImplemented("verify".to_owned())),
        Command::ReviewStamp { .. } => Err(ShieldError::NotImplemented("review-stamp".to_owned())),
        Command::GovernanceMcp { .. } => {
            Err(ShieldError::NotImplemented("governance-mcp".to_owned()))
        }
    }
}
