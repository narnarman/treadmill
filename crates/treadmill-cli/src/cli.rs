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
        /// The repository the campaign works on: a URL or a directory. It
        /// can also be given later, with `attach`.
        #[arg(long, value_name = "URL|DIR")]
        repo: Option<String>,
        /// The branch the work is merged into.
        #[arg(long, value_name = "BRANCH", default_value = "main", requires = "repo")]
        base: String,
    },
    /// Tell the campaign which repository it works on.
    ///
    /// The engine never works in the directory you name. It keeps a
    /// repository of its own in the state directory, fetches from yours and
    /// pushes branches called treadmill/... to it. Attaching again moves
    /// the campaign, for a repository that moved.
    Attach {
        /// A URL, or a directory with a repository.
        #[arg(long, value_name = "URL|DIR")]
        repo: String,
        /// The branch the work is merged into.
        #[arg(long, value_name = "BRANCH", default_value = "main")]
        base: String,
    },
    /// Wake the engine once: it works until the campaign has to rest.
    ///
    /// A tick takes up whatever the ledger says is next: it starts an
    /// iteration, goes on with a phase, or takes over from an engine that
    /// died. It ends when the campaign is paused or halted, when it waits
    /// for something, when the time limit is reached, or on a signal. Run
    /// it from a timer; when another tick is still at work, this one does
    /// nothing and reports success.
    Tick(TickArgs),
    /// Stay and run the engine: a tick, a rest, the next tick.
    ///
    /// The other way to keep a campaign going, instead of `tick` from a
    /// timer. Use one of the two. Between ticks nothing is held, so
    /// `pause`, `stop` and `resume` work as they do with a timer. It ends
    /// on SIGTERM, SIGINT or SIGHUP, after ending the step that is
    /// running; the next start takes that step up again. It ends by itself
    /// only when the ledger is damaged or the campaign is not attached.
    /// It keeps one campaign going, or several: name them, or give --all.
    /// Under systemd (Type=notify) it reports when it is ready, what it is
    /// doing, and that it is well.
    Run(RunArgs),
    /// Check that everything a tick needs is in place. Changes nothing in
    /// the campaign.
    Doctor {
        /// Print machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Show where the campaign stands. Reads only; safe at any time.
    Status {
        /// Print machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// List the iterations: when each ran, how long it took, how it ended,
    /// why it failed and what it spent. Reads only; safe at any time.
    History {
        /// How many of the newest iterations to list; 0 lists all.
        #[arg(long, value_name = "N", default_value_t = crate::history::DEFAULT_LAST, conflicts_with = "iter")]
        last: u64,
        /// Show one iteration with its phases.
        #[arg(long, value_name = "N")]
        iter: Option<u64>,
        /// Print machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Sum up a period: how many iterations ended how, why they failed,
    /// what was spent and how long things took. Reads only; safe at any
    /// time.
    Report {
        /// How far back the period starts, such as 24h or 7d. Without it
        /// the period is the whole campaign.
        #[arg(long, value_name = "DURATION")]
        since: Option<String>,
        /// Print machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Stop new work from starting until `resume`.
    ///
    /// An engine that is running finishes the step it is at (an agent call
    /// can take a while) and then pauses the campaign.
    Pause {
        /// Recorded in the ledger.
        #[arg(long, value_name = "TEXT", default_value = "operator request")]
        reason: String,
    },
    /// Like `pause`, and an engine that is running ends what it is running
    /// now: the agent or the gates are stopped, and the step is done again
    /// after `resume`.
    Stop {
        /// Recorded in the ledger.
        #[arg(long, value_name = "TEXT", default_value = "operator request")]
        reason: String,
    },
    /// Let a paused or halted campaign continue.
    Resume,
    /// Say whether the campaign has been quiet for too long.
    ///
    /// For a timer of its own, beside the one that runs `tick`: this is
    /// what tells a person when the engine or its timer is gone. It reads
    /// the snapshot of the state and the engine's sign of life, takes no
    /// lock and changes nothing. It ends with exit code 7, and says why,
    /// when the campaign is halted, when an active campaign has recorded
    /// nothing for longer than --no-progress, or when it has waited for
    /// the same thing for longer than --max-wait. A paused campaign is
    /// never reported.
    Watchdog {
        /// How long an active campaign may record nothing.
        #[arg(long, value_name = "DURATION", default_value = crate::watchdog::DEFAULT_NO_PROGRESS)]
        no_progress: String,
        /// How long a campaign may wait for one thing.
        #[arg(long, value_name = "DURATION", default_value = crate::watchdog::DEFAULT_MAX_WAIT)]
        max_wait: String,
        /// Also send what is found to the webhook in
        /// TREADMILL_WEBHOOK_URL, when that is set. The same trouble is
        /// sent again after 1h, 2h, 4h, 8h and 16h and then no more; its
        /// end is sent once. Remembered in watchdog.json in the state
        /// directory.
        #[arg(long)]
        notify: bool,
        /// Print machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Decide about items of the backlog.
    Backlog {
        #[command(subcommand)]
        command: BacklogCommand,
    },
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
    /// Run the experiments: the commands that report numbers.
    Experiment {
        #[command(subcommand)]
        command: ExperimentCommand,
    },
    /// Print the completion script of a shell.
    ///
    /// For bash: `treadmill completions bash >
    /// ~/.local/share/bash-completion/completions/treadmill`. The packages
    /// bring the scripts of bash, zsh and fish along.
    Completions {
        /// The shell.
        shell: clap_complete::Shell,
    },
    /// Write the manual pages into a directory, for whoever makes a package.
    #[command(hide = true)]
    ManPages {
        /// A directory that exists.
        dir: PathBuf,
    },
}

#[derive(Debug, Args)]
pub(crate) struct TickArgs {
    /// Start no further step after this much time, such as 50m. A step
    /// that is running is not cut short. Default: no limit.
    #[arg(long, value_name = "DURATION")]
    pub(crate) time_limit: Option<String>,
    /// End the tick after this many iterations. Default: no limit.
    #[arg(long, value_name = "N")]
    pub(crate) max_iterations: Option<u64>,
    /// Print machine-readable JSON.
    #[arg(long)]
    pub(crate) json: bool,
}

#[derive(Debug, Args)]
pub(crate) struct RunArgs {
    /// The campaigns to keep going, when one process is to keep several:
    /// their names, instead of --campaign. Each runs as if it had a
    /// process of its own, and one that cannot go on does not end the
    /// others.
    #[arg(value_name = "CAMPAIGN", conflicts_with = "all")]
    pub(crate) campaigns: Vec<String>,
    /// Keep every campaign going that has a state directory where
    /// campaigns are kept when the engine starts.
    #[arg(long)]
    pub(crate) all: bool,
    /// With several campaigns: how many of them may be at work at the same
    /// time. The others wait for their turn, in the order they asked for
    /// it. Default: all of them.
    #[arg(long, value_name = "N", value_parser = clap::value_parser!(u32).range(1..))]
    pub(crate) at_once: Option<u32>,
    /// With --at-once: how long a campaign is at work before it lets the
    /// next one have its turn. It finishes the step it is at first.
    #[arg(
        long,
        value_name = "DURATION",
        default_value = "30m",
        requires = "at_once"
    )]
    pub(crate) turn: String,
    /// How long to rest between two ticks. The rest is shorter when the
    /// campaign waits for a time that comes sooner.
    #[arg(long, value_name = "DURATION", default_value = "1m")]
    pub(crate) poll: String,
    /// End after this many iterations in all; with several campaigns, of
    /// each. Default: no limit.
    #[arg(long, value_name = "N")]
    pub(crate) max_iterations: Option<u64>,
    /// Stop telling the service manager that the engine is well once
    /// nothing was recorded for this long, so that it ends the engine and
    /// starts it again. Give more than the longest step may take. Default:
    /// the engine is reported well for as long as the process lives.
    #[arg(long, value_name = "DURATION")]
    pub(crate) stall_limit: Option<String>,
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

#[derive(Debug, Subcommand)]
pub(crate) enum ExperimentCommand {
    /// Run experiments the way the engine runs them and show the metrics.
    ///
    /// Each trial runs under `/bin/sh -c` in the working tree, with a
    /// cleared environment, and writes its numbers to a file in the
    /// directory named by TREADMILL_OUT. Without names, every experiment a
    /// metric reads runs. Nothing is compared with an earlier commit: this
    /// shows what a campaign would measure on the tree as it is.
    Run(ExperimentRunArgs),
}

#[derive(Debug, Args)]
pub(crate) struct ExperimentRunArgs {
    /// Run only these experiments, in the order of the configuration.
    #[arg(value_name = "NAME")]
    pub(crate) names: Vec<String>,
    #[command(flatten)]
    pub(crate) file: ConfigFile,
    /// The tree to measure. Default: the directory of the configuration
    /// file.
    #[arg(long, value_name = "DIR")]
    pub(crate) workdir: Option<PathBuf>,
    /// Where the output of the trials is written. Default: a new directory
    /// under the system's temporary directory.
    #[arg(long, value_name = "DIR")]
    pub(crate) out_dir: Option<PathBuf>,
    /// Time allowed for the whole run, such as 30m. Trials that would
    /// start after it are not run.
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
pub(crate) enum BacklogCommand {
    /// Let an item that was set aside be planned again.
    ///
    /// An item whose iterations failed `loop.item_max_attempts` times is
    /// set aside: no plan for it is accepted, and the campaign goes on
    /// with other work. `treadmill status` lists the failures on record.
    /// This forgets them for one item, and the count starts again. It is
    /// recorded in the ledger. Change the item first if the failures said
    /// something about it.
    Release {
        /// The identifier of the item, as in its file.
        #[arg(value_name = "ITEM")]
        item: String,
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
    /// Bring a campaign back from the copy of its journal at the remote.
    ///
    /// For a campaign with `[ledger] mirror = "branch"` whose state
    /// directory is lost, or that moves to another machine. The state
    /// directory named here must not hold a campaign. The journal is read
    /// from the branch, verified and put in place, and the campaign is
    /// left paused: stop the engine that wrote the copy for good, then run
    /// `treadmill resume`. An engine that still works from the old state
    /// directory halts at its next look at the branch.
    Restore {
        /// The repository of the campaign: a URL or a directory.
        #[arg(long, value_name = "URL|DIR")]
        repo: String,
        /// The branch that holds the copy.
        #[arg(long, value_name = "BRANCH", default_value = treadmill_core::DEFAULT_MIRROR_BRANCH)]
        branch: String,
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
    fn a_base_branch_needs_a_repository() {
        assert!(
            Cli::try_parse_from(["treadmill", "init", "--mission", "x", "--base", "trunk"])
                .is_err()
        );
        let cli = Cli::try_parse_from(["treadmill", "init", "--mission", "x", "--repo", "/srv/x"])
            .unwrap();
        let Command::Init { repo, base, .. } = cli.command else {
            panic!("not an init");
        };
        assert_eq!(repo.as_deref(), Some("/srv/x"));
        assert_eq!(base, "main");
    }

    #[test]
    fn location_options_work_before_and_after_the_subcommand() {
        let before = Cli::try_parse_from(["treadmill", "--campaign", "demo", "status"]).unwrap();
        let after = Cli::try_parse_from(["treadmill", "status", "--campaign", "demo"]).unwrap();
        assert_eq!(before.location.campaign.as_deref(), Some("demo"));
        assert_eq!(after.location.campaign.as_deref(), Some("demo"));
    }
}
