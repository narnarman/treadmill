//! The command line.

use std::path::PathBuf;

use clap::{Args, Parser, Subcommand, ValueEnum};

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
    /// Work with the configuration file, treadmill.toml.
    Config {
        #[command(subcommand)]
        command: ConfigCommand,
    },
    /// List and run the gates: the commands that decide pass or fail.
    Gate {
        #[command(subcommand)]
        command: GateCommand,
    },
}

/// Which configuration file to read.
#[derive(Debug, Args)]
pub(crate) struct ConfigFile {
    /// The configuration file.
    #[arg(
        long,
        env = "TREADMILL_CONFIG",
        value_name = "FILE",
        default_value = "treadmill.toml"
    )]
    pub(crate) config: PathBuf,
}

#[derive(Debug, Subcommand)]
pub(crate) enum ConfigCommand {
    /// Read the file and report everything that is wrong with it.
    Check {
        #[command(flatten)]
        file: ConfigFile,
    },
}

#[derive(Debug, Subcommand)]
pub(crate) enum GateCommand {
    /// Show the gates the configuration defines.
    List {
        #[command(flatten)]
        file: ConfigFile,
        /// Print machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Run gates the way the engine runs them and report the verdict.
    ///
    /// Each gate runs under `/bin/sh -c` in the working tree, in a process
    /// group of its own, with a cleared environment and its own timeout.
    /// Without names, every gate of the chosen stage runs.
    Run(GateRunArgs),
}

#[derive(Debug, Args)]
pub(crate) struct GateRunArgs {
    /// Run only these gates, in the order of the configuration.
    #[arg(value_name = "NAME")]
    pub(crate) names: Vec<String>,
    #[command(flatten)]
    pub(crate) file: ConfigFile,
    /// Which gates to run when no names are given: `build` runs the gates
    /// of the build stage, `experiment` runs all of them.
    #[arg(long, value_enum, default_value_t = StageArg::Experiment)]
    pub(crate) stage: StageArg,
    /// The tree to judge. Default: the directory of the configuration file.
    #[arg(long, value_name = "DIR")]
    pub(crate) workdir: Option<PathBuf>,
    /// Where the output of the gates is written. Default: a new directory
    /// under the system's temporary directory.
    #[arg(long, value_name = "DIR")]
    pub(crate) out_dir: Option<PathBuf>,
    /// Run the remaining gates even after a required one has failed.
    #[arg(long)]
    pub(crate) keep_going: bool,
    /// Time allowed for the whole run, such as 30m. Gates that would start
    /// after it are not run.
    #[arg(long, value_name = "DURATION")]
    pub(crate) time_limit: Option<String>,
    /// Print machine-readable JSON.
    #[arg(long)]
    pub(crate) json: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub(crate) enum StageArg {
    Build,
    Experiment,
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
    fn gate_run_takes_names_and_options_in_any_order() {
        let cli = Cli::try_parse_from([
            "treadmill",
            "gate",
            "run",
            "build",
            "--keep-going",
            "test",
            "--config",
            "x.toml",
        ])
        .unwrap();
        let Command::Gate {
            command: GateCommand::Run(args),
        } = cli.command
        else {
            panic!("not a gate run");
        };
        assert_eq!(args.names, ["build", "test"]);
        assert!(args.keep_going);
        assert_eq!(args.file.config, PathBuf::from("x.toml"));
        assert_eq!(args.stage, StageArg::Experiment);
    }

    #[test]
    fn location_options_work_before_and_after_the_subcommand() {
        let before = Cli::try_parse_from(["treadmill", "--campaign", "demo", "status"]).unwrap();
        let after = Cli::try_parse_from(["treadmill", "status", "--campaign", "demo"]).unwrap();
        assert_eq!(before.location.campaign.as_deref(), Some("demo"));
        assert_eq!(after.location.campaign.as_deref(), Some("demo"));
    }
}
