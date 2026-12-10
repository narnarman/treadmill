//! The command line.

use std::path::PathBuf;

use clap::{Args, Parser, Subcommand};

use crate::error::EXIT_CODE_HELP;

/// A loop engine that keeps an LLM coding agent working on one mission:
/// plan, build, experiment, feedback, and again, until it is told to stop.
#[derive(Debug, Parser)]
#[command(name = "treadmill", version, propagate_version = true, after_help = EXIT_CODE_HELP)]
pub(crate) struct Cli {
    #[command(flatten)]
    pub(crate) location: Location,
    #[command(subcommand)]
    pub(crate) command: Command,
}

/// Where the campaign's state lives.
#[derive(Debug, Args)]
pub(crate) struct Location {
    /// Directory that holds the campaign's ledger and lock.
    ///
    /// Without it the directory is derived from the campaign name:
    /// $STATE_DIRECTORY/NAME under systemd, else
    /// $XDG_STATE_HOME/treadmill/NAME, else ~/.local/state/treadmill/NAME.
    #[arg(long, global = true, env = "TREADMILL_STATE_DIR", value_name = "DIR")]
    pub(crate) state_dir: Option<PathBuf>,
    /// Name of the campaign: lowercase letters, digits and hyphens.
    #[arg(long, global = true, env = "TREADMILL_CAMPAIGN", value_name = "NAME")]
    pub(crate) campaign: Option<String>,
}

#[derive(Debug, Subcommand)]
pub(crate) enum Command {
    /// Create a campaign: a mission and an empty ledger.
    Init {
        /// What the campaign works toward, in a sentence.
        #[arg(long, value_name = "TEXT")]
        mission: String,
    },
    /// Show where the campaign stands. Reads only; safe at any time.
    Status {
        /// Print machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Stop new work from starting until `resume`.
    Pause {
        /// Recorded in the ledger.
        #[arg(long, value_name = "TEXT", default_value = "operator request")]
        reason: String,
    },
    /// Let a paused or halted campaign continue.
    Resume,
    /// Inspect and maintain the ledger.
    Ledger {
        #[command(subcommand)]
        command: LedgerCommand,
    },
}

#[derive(Debug, Subcommand)]
pub(crate) enum LedgerCommand {
    /// Check every record and the hash chain. Reads only.
    Verify {
        /// Print machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Continue from a journal that lost acknowledged records.
    ///
    /// Without --confirm this only reports what would be given up.
    AcceptLoss {
        /// Really accept the loss. It is recorded in the ledger.
        #[arg(long)]
        confirm: bool,
    },
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory;

    use super::*;

    #[test]
    fn the_definition_is_consistent() {
        Cli::command().debug_assert();
    }

    #[test]
    fn location_options_work_before_and_after_the_subcommand() {
        let before = Cli::try_parse_from(["treadmill", "--campaign", "demo", "status"]).unwrap();
        let after = Cli::try_parse_from(["treadmill", "status", "--campaign", "demo"]).unwrap();
        assert_eq!(before.location.campaign.as_deref(), Some("demo"));
        assert_eq!(after.location.campaign.as_deref(), Some("demo"));
    }
}
