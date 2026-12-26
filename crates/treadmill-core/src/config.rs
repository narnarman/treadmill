//! The campaign's configuration file, `treadmill.toml`.
//!
//! [`Config::from_toml_str`] turns the text of the file into checked values
//! or into a list of everything that is wrong with it. Reading the file from
//! disk is the caller's business; this module has no I/O.
//!
//! The rules are strict on purpose. The file decides what an unattended
//! process may spend and what counts as passing, so a typo must stop the
//! engine instead of being skipped:
//!
//! * A key this version does not know is an error.
//! * Durations and sizes carry a unit (`"90m"`, `"16MiB"`); a bare number is
//!   an error.
//! * A limit is a positive number. To have no limit, leave the key out;
//!   zero is an error, because "zero" and "none" are too easy to confuse.
//! * A value that looks like a credential is an error. Configuration names
//!   the environment variable that holds a secret, never the secret.
//!
//! The format grows with the engine: it covers the campaign, budgets, loop
//! control, gates, the environment passed to gates, the agent programs with
//! the phases they serve, the forge and the merge policy. Sections for
//! experiments, metrics, notifications and the rest arrive with the
//! milestones that implement them, and until then they are unknown keys.

mod executor;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::time::Duration;

use serde::Deserialize;

use crate::backoff::Backoff;
use crate::budget::{BudgetPolicy, Limits};
use crate::decide::Policy;
use crate::lessons::{DEFAULT_LEARNINGS_MAX_BYTES, MAX_LEARNINGS_MAX_BYTES};

/// For how many of the latest iterations the run files are kept when the
/// configuration does not say.
const DEFAULT_RUN_FILES_KEPT: u32 = 500;

/// Most iterations a campaign may work on at the same time.
const MAX_LANES: u32 = 16;

/// The least `loop.run_files_kept` may be, short of 0 for "all". The
/// planner is shown the summaries of the latest iterations, and a person
/// looking into a failure wants more than the last one.
const MIN_RUN_FILES_KEPT: u32 = 16;
use crate::fingerprint::Fingerprint;
use crate::merge::{DependencyPolicy, MergeConfig, MergeMode, pattern_problem};
use crate::metrics::{
    Aggregate, Direction, ExperimentConfig, MAX_EXPERIMENTS, MAX_METRICS, MAX_TRIALS, Measured,
    MetricConfig, RESERVED_EXPERIMENT_NAMES, Trials, is_valid_metric_key, measurement_fingerprint,
    summarize,
};
use crate::phase::Phase;
use crate::plan::WorkKind;
use crate::progress::NoProgressPolicy;
use crate::select::SelectionPolicy;
use crate::surface::{Coverage, SURFACE, SURFACE_FILE, SURFACE_PASSING, Surface};

pub use executor::{
    AGENT_PHASES, ApiConfig, DEFAULT_API_IDLE_TIMEOUT, DEFAULT_API_MAX_TOKENS,
    DEFAULT_API_MAX_TURNS, DEFAULT_API_RUN_TIMEOUT, ExecutorConfig, ExecutorSandbox, Instructions,
    LAST_MESSAGE_FILE_PLACEHOLDER, MAX_LIMIT_PATTERN_LEN, MAX_LIMIT_PATTERNS, MAX_RUN_ALLOW,
    PROMPT_FILE_PLACEHOLDER, PhaseExecutors, PromptVia, UsageParser, is_loopback_http,
    preset_names, preset_text,
};
use executor::{RawExecutor, RawPhase};

/// The format version this engine reads.
pub const CONFIG_VERSION: u32 = 1;

/// Longest accepted campaign or gate name, in bytes.
pub const MAX_NAME_LEN: usize = 63;

/// Most retries a gate may ask for.
pub const MAX_GATE_RETRIES: u32 = 5;

/// How often an agent is called within one phase unless the file says
/// otherwise: the plan may be written this many times, the build tried this
/// many times.
pub const DEFAULT_AGENT_ATTEMPTS: u32 = 4;

/// Most protected patterns a campaign may add.
pub const MAX_PROTECTED_PATTERNS: usize = 100;

const DEFAULT_GATE_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// Longest wait for the forge's checks that a campaign may ask for.
const MAX_CI_TIMEOUT: Duration = Duration::from_secs(7 * 24 * 60 * 60);
const DEFAULT_GATE_MAX_OUTPUT: u64 = 256 * 1024 * 1024;

/// A checked configuration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Config {
    /// What the campaign is.
    pub campaign: CampaignConfig,
    /// Loop control and budgets, in the form [`decide()`](crate::decide())
    /// takes.
    pub policy: Policy,
    /// When a run of attempts counts as stuck.
    pub no_progress: NoProgressPolicy,
    /// How often the agent may be called within one phase to get the phase
    /// to pass. At least 1.
    pub max_agent_attempts: u32,
    /// Which backlog item an iteration may take up.
    pub selection: SelectionPolicy,
    /// How many bytes of the lessons file are put into a prompt. Zero when
    /// the lessons are not passed on.
    pub learnings_max_bytes: usize,
    /// For how many of the latest iterations the run files (transcripts,
    /// prompts, reports) are kept below the state directory. Zero keeps
    /// them all.
    pub run_files_kept: u32,
    /// The gates, in the order they are declared and run.
    pub gates: Vec<GateConfig>,
    /// The experiments, in the order they are declared and run.
    pub experiments: Vec<ExperimentConfig>,
    /// The metrics, in the order they are declared.
    pub metrics: Vec<MetricConfig>,
    /// What the product says it can do, when the campaign keeps a table of
    /// it. See [`Config::from_files`].
    pub surface: Option<Surface>,
    /// How gates and experiments are confined.
    pub sandbox: SandboxConfig,
    /// The agent programs, in name order.
    pub executors: Vec<ExecutorConfig>,
    /// Which executor each agent phase uses. `None` when the file has no
    /// executor: such a configuration can run gates and nothing more.
    pub phases: Option<PhaseExecutors>,
    /// Where changes are proposed and merged.
    pub forge: ForgeConfig,
    /// What is merged without a person, and what is not.
    pub merge: MergeConfig,
    /// Where a copy of the journal is kept.
    pub ledger: LedgerConfig,
}

/// The branch a journal is mirrored to when the file names no other.
pub const DEFAULT_MIRROR_BRANCH: &str = "treadmill/ledger";

/// The prefix of every branch the engine makes. The mirror branch has to
/// be one of them: the engine writes to no branch outside its own.
pub const ENGINE_BRANCH_PREFIX: &str = "treadmill/";

/// Where a copy of the campaign's journal is kept besides the state
/// directory.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LedgerConfig {
    /// The branch at the remote that mirrors the journal. `None` when the
    /// journal is not mirrored.
    pub mirror_branch: Option<String>,
}

/// Whether `name` can be the branch a journal is mirrored to: a plain
/// branch name under the engine's prefix that no iteration will ever use
/// for its work or for undoing a merge.
#[must_use]
pub fn is_valid_mirror_branch(name: &str) -> bool {
    let Some(rest) = name.strip_prefix(ENGINE_BRANCH_PREFIX) else {
        return false;
    };
    let plain = !rest.is_empty()
        && rest.len() <= 100
        && rest.split('/').all(|part| {
            !part.is_empty()
                && !part.starts_with('.')
                && !part.ends_with('.')
                && !part.ends_with(".lock")
                && !part.contains("..")
                && part
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        });
    // `treadmill/i000007` is an iteration's branch and
    // `treadmill/revert-i000007` the one that undoes its merge.
    let an_iterations = rest
        .strip_prefix("revert-i")
        .or_else(|| rest.strip_prefix('i'))
        .is_some_and(|number| number.starts_with(|c: char| c.is_ascii_digit()));
    plain && !an_iterations
}

/// The name of the environment variable the forge's token is read from
/// when the file names no other.
pub const DEFAULT_FORGE_TOKEN_ENV: &str = "TREADMILL_FORGE_TOKEN";

/// The REST interface of github.com.
pub const DEFAULT_GITHUB_API_URL: &str = "https://api.github.com";

/// The kind of forge a campaign uses.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ForgeKind {
    /// No service: changes are branches at the remote and records in the
    /// state directory, and a merge is one commit pushed to the base branch.
    #[default]
    Local,
    /// GitHub: a change is a pull request.
    Github,
}

impl ForgeKind {
    /// The word used in the file.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Github => "github",
        }
    }
}

/// The `[forge]` table, checked: where changes are proposed and merged.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum ForgeConfig {
    /// See [`ForgeKind::Local`].
    #[default]
    Local,
    /// See [`ForgeKind::Github`].
    Github(GithubConfig),
}

impl ForgeConfig {
    /// Which kind it is.
    #[must_use]
    pub const fn kind(&self) -> ForgeKind {
        match self {
            Self::Local => ForgeKind::Local,
            Self::Github(_) => ForgeKind::Github,
        }
    }
}

/// What the file says about a repository at GitHub.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GithubConfig {
    /// The repository as `owner/name`. `None` means: the one the address
    /// of the campaign's repository points at.
    pub repo: Option<String>,
    /// The name of the environment variable that holds the token. The
    /// token itself is never in the file.
    pub token_env: String,
    /// The root of the REST interface, without a slash at the end.
    pub api_url: String,
    /// The number of the issue the campaign is steered from, when it has
    /// one: a person puts the stop label on it and the engine rests.
    pub control_issue: Option<u64>,
}

/// The `[campaign]` table.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CampaignConfig {
    /// The campaign's name, also the name of its state directory.
    pub name: String,
    /// The file that holds the mission, relative to the repository root.
    pub mission_file: String,
    /// The branch that changes are based on and merged into.
    pub base_branch: String,
}

/// When a gate runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    /// After every build attempt, and again in the experiment phase. These
    /// gates sit inside the attempt loop and should be quick.
    Build,
    /// In the experiment phase only.
    Experiment,
}

impl Stage {
    /// The lowercase name used in the file.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Build => "build",
            Self::Experiment => "experiment",
        }
    }
}

impl fmt::Display for Stage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One `[[gate]]` entry: a command that passes or fails.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GateConfig {
    /// Unique name: `[a-z0-9][a-z0-9_-]*`, at most [`MAX_NAME_LEN`] bytes.
    pub name: String,
    /// The command line, run by `/bin/sh -c` in the working tree. Exit code
    /// zero means the gate passed.
    pub run: String,
    /// When the gate runs. Default: [`Stage::Build`].
    pub stage: Stage,
    /// Whether a failure fails the verdict. Default: true.
    pub required: bool,
    /// Longest allowed run time. Default: ten minutes.
    pub timeout: Duration,
    /// Longest allowed silence. Default: none.
    pub idle_timeout: Option<Duration>,
    /// How many times a failed run is repeated. A gate that passes on a
    /// retry counts as passed and is reported as flaky. Default: 0.
    pub retries: u32,
    /// Whether the gate may run at the same time as the parallel gates next
    /// to it. Default: false.
    pub parallel: bool,
    /// Bytes of output after which the gate is stopped. Default: 256 MiB.
    pub max_output: u64,
}

/// The `[sandbox]` table.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SandboxConfig {
    /// The confinement mechanism.
    pub kind: SandboxKind,
    /// What a confined command reaches over the network. Without a
    /// confinement there is nothing to enforce this and it is not read.
    pub network: SandboxNetwork,
    /// The hosts a confined command reaches when `network` is the
    /// allowlist: `name`, `*.name`, either with `:port`.
    pub allow: Vec<String>,
    /// Paths a confined command may read although they are in the home
    /// directory, which it otherwise finds empty. Each is absolute or
    /// starts with `~/`.
    pub read_only: Vec<String>,
    /// Paths a confined command may write, in addition to its working
    /// tree. Each is absolute or starts with `~/`.
    pub writable: Vec<String>,
    /// Most bytes of memory one confined command and everything it starts
    /// may hold. `None`: no bound.
    pub memory_max: Option<u64>,
    /// Most processor time of one confined command and everything it
    /// starts, in hundredths of one processor. `None`: no bound.
    pub cpu_percent: Option<u32>,
    /// Most processes and threads of one confined command at a time.
    /// `None`: no bound.
    pub tasks_max: Option<u64>,
    /// Environment variables passed on to gates, in addition to the basic
    /// ones every command needs.
    pub env_allow: Vec<String>,
}

impl SandboxConfig {
    /// Whether a confined command is bounded in what it uses.
    #[must_use]
    pub const fn is_bounded(&self) -> bool {
        self.memory_max.is_some() || self.cpu_percent.is_some() || self.tasks_max.is_some()
    }
}

/// How commands are confined.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum SandboxKind {
    /// Not at all beyond a process group and a cleared environment.
    #[default]
    None,
    /// By bubblewrap: namespaces of its own, a read-only file system, an
    /// empty home directory.
    Bwrap,
}

impl SandboxKind {
    /// The name in the configuration file.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Bwrap => "bwrap",
        }
    }
}

/// What a confined command reaches over the network.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum SandboxNetwork {
    /// Nothing but a loopback interface of its own.
    #[default]
    Deny,
    /// Whatever the machine reaches.
    Host,
    /// The hosts on a list, through a proxy of the engine.
    Allowlist,
}

impl SandboxNetwork {
    /// The name in the configuration file.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Deny => "deny",
            Self::Host => "host",
            Self::Allowlist => "allowlist",
        }
    }
}

/// One thing wrong with a configuration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Problem {
    /// The key it is about, such as `budget.daily.cost_usd` or `gate[1].run`.
    pub key: String,
    /// What is wrong, and where possible what to do about it.
    pub message: String,
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.key, self.message)
    }
}

/// The configuration cannot be used.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ConfigError {
    /// The text is not TOML, or has an unknown key or a value of the wrong
    /// type. The message says where.
    #[error("{0}")]
    Syntax(String),
    /// The text was read, and these values in it are not acceptable. All of
    /// them are listed, not only the first.
    #[error("{}", list(.0))]
    Invalid(Vec<Problem>),
}

fn list(problems: &[Problem]) -> String {
    problems
        .iter()
        .map(Problem::to_string)
        .collect::<Vec<_>>()
        .join("\n")
}

/// What was measured on one commit.
#[derive(Clone, Debug, PartialEq)]
pub struct Measurements {
    /// One value per metric, in the order of the metrics.
    pub metrics: Vec<Measured>,
    /// The campaign's surface filled in. `None` when it has none, or when
    /// an experiment that tries its scenarios gave nothing.
    pub surface: Option<Coverage>,
}

impl Config {
    /// Parses and checks the text of a `treadmill.toml`.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::Syntax`] when the text cannot be read as this
    /// format at all, and [`ConfigError::Invalid`] with every problem found
    /// when it can be read but not accepted.
    pub fn from_toml_str(text: &str) -> Result<Self, ConfigError> {
        Self::from_files(text, None)
    }

    /// Parses and checks the text of a `treadmill.toml` together with that
    /// of the campaign's [`SURFACE_FILE`], when it has
    /// one. Problems with the second begin with its name.
    ///
    /// With a surface the metric [`SURFACE_PASSING`] is always there. A
    /// campaign that does not define it itself has it written down, and
    /// nothing is decided by it.
    ///
    /// # Errors
    ///
    /// As [`from_toml_str`](Self::from_toml_str).
    pub fn from_files(text: &str, surface: Option<&str>) -> Result<Self, ConfigError> {
        let syntax = |error: toml::de::Error| ConfigError::Syntax(error.to_string());

        // Credentials first, on the untyped document: a secret in an unknown
        // key or a wrongly typed value is still a secret in the file.
        let document: toml::Table = toml::from_str(text).map_err(syntax)?;
        let mut problems = Problems::default();
        find_secrets(
            &toml::Value::Table(document),
            &mut String::new(),
            &mut problems,
        );
        if !problems.0.is_empty() {
            return Err(ConfigError::Invalid(problems.0));
        }

        let raw: RawConfig = toml::from_str(text).map_err(syntax)?;
        let mut config = raw.check(&mut problems);
        let defined = config
            .metrics
            .iter()
            .position(|metric| metric.experiment() == SURFACE);
        match surface.map(|text| Surface::from_toml_str(text, &config.experiments)) {
            None => {
                if let Some(index) = defined {
                    problems.add(
                        format!("metric[{index}].name"),
                        format!(
                            "{:?} counts what {SURFACE_FILE} lists, and there is no such file",
                            config.metrics[index].name
                        ),
                    );
                }
            }
            Some(Err(found)) => {
                for (key, message) in found {
                    let colon = if key.is_empty() { "" } else { ": " };
                    problems.add(format!("{SURFACE_FILE}{colon}{key}"), message);
                }
            }
            Some(Ok(surface)) => {
                config.surface = Some(surface);
                if defined.is_none() {
                    config.metrics.push(MetricConfig {
                        name: SURFACE_PASSING.to_owned(),
                        direction: Direction::Up,
                        aggregate: Aggregate::Mean,
                        ratchet: false,
                        tolerance: 0.0,
                        at_least: None,
                        at_most: None,
                    });
                }
            }
        }
        if problems.0.is_empty() {
            Ok(config)
        } else {
            Err(ConfigError::Invalid(problems.0))
        }
    }

    /// The gates of one stage, in declaration order.
    pub fn gates_for(&self, stage: Stage) -> impl Iterator<Item = &GateConfig> {
        self.gates.iter().filter(move |gate| gate.stage == stage)
    }

    /// The rules for choosing work as they hold with these metrics. A
    /// campaign that ratchets none cannot stand still, whatever was counted
    /// while it did.
    #[must_use]
    pub fn selection_in_force(&self) -> SelectionPolicy {
        let mut policy = self.selection.clone();
        if !self.metrics.iter().any(|metric| metric.ratchet) {
            policy.stall_after = 0;
        }
        policy
    }

    /// The experiments at least one metric or capability reads, in
    /// declaration order.
    /// The others are not run in a campaign: nobody would look at what
    /// they report.
    #[must_use]
    pub fn measured_experiments(&self) -> Vec<ExperimentConfig> {
        self.experiments
            .iter()
            .filter(|experiment| {
                self.metrics
                    .iter()
                    .any(|metric| metric.experiment() == experiment.name)
                    || self
                        .surface
                        .iter()
                        .flat_map(|surface| &surface.capabilities)
                        .any(|capability| capability.experiment == experiment.name)
            })
            .cloned()
            .collect()
    }

    /// What the trials of the campaign's experiments come to: a value for
    /// each metric, in their order, and the surface filled in.
    #[must_use]
    pub fn summarize(&self, trials: &[Trials<'_>]) -> Measurements {
        let mut metrics = summarize(&self.metrics, &self.experiments, trials);
        let filled = self.surface.as_ref().map(|surface| surface.fill_in(trials));
        for measured in &mut metrics {
            if measured.name != SURFACE_PASSING {
                continue;
            }
            let (value, note) = match &filled {
                #[allow(clippy::cast_precision_loss, reason = "at most a thousand")]
                Some(Ok(coverage)) => (Some(coverage.passing() as f64), None),
                Some(Err(why)) => (None, Some(why.clone())),
                None => (None, Some(format!("there is no {SURFACE_FILE}"))),
            };
            (measured.value, measured.note) = (value, note);
        }
        Measurements {
            metrics,
            surface: filled.and_then(Result::ok),
        }
    }

    /// A name for what this campaign measures and how: equal for two
    /// configurations whose measurements of the same commit mean the same.
    #[must_use]
    pub fn measurement_fingerprint(&self) -> Fingerprint {
        let numbers = measurement_fingerprint(&self.experiments, &self.metrics);
        let Some(surface) = &self.surface else {
            return numbers;
        };
        let mut fields = vec![numbers.to_string(), SURFACE.to_owned()];
        for capability in &surface.capabilities {
            fields.push(capability.id.clone());
            fields.push(capability.experiment.clone());
            fields.push(capability.scenarios.join("\n"));
        }
        Fingerprint::of(&fields)
    }

    /// The executor that does the work of `phase`. `None` for the
    /// experiment phase, which calls no agent, and when the file has no
    /// executor.
    #[must_use]
    pub fn executor_for(&self, phase: Phase) -> Option<&ExecutorConfig> {
        let name = self.phases.as_ref()?.get(phase)?;
        self.executors.iter().find(|executor| executor.name == name)
    }
}

/// Whether `name` can name a campaign: `[a-z0-9][a-z0-9-]*`, at most
/// [`MAX_NAME_LEN`] bytes.
///
/// The name becomes a directory name and part of branch and unit names, so
/// it is kept to what is safe in all of those.
#[must_use]
pub fn is_valid_campaign_name(name: &str) -> bool {
    is_name(name, |byte| byte == b'-')
}

/// Whether `name` can name a gate: `[a-z0-9][a-z0-9_-]*`, at most
/// [`MAX_NAME_LEN`] bytes. Gate names become file names.
#[must_use]
pub fn is_valid_gate_name(name: &str) -> bool {
    is_name(name, |byte| byte == b'-' || byte == b'_')
}

fn is_name(name: &str, extra: impl Fn(u8) -> bool) -> bool {
    let plain = |byte: u8| byte.is_ascii_lowercase() || byte.is_ascii_digit();
    let mut bytes = name.bytes();
    name.len() <= MAX_NAME_LEN
        && bytes.next().is_some_and(plain)
        && bytes.all(|byte| plain(byte) || extra(byte))
}

/// Parses a duration such as `"90m"`, `"1h30m"` or `"500ms"`.
///
/// The units are `ms`, `s`, `m`, `h` and `d`. Several parts add up. A number
/// without a unit is refused: `timeout = "10"` could mean seconds or minutes,
/// and guessing wrong either way is expensive.
///
/// # Errors
///
/// Returns a description of what is wrong with the text.
pub fn parse_duration(text: &str) -> Result<Duration, String> {
    let mut rest = text.trim();
    if rest.is_empty() {
        return Err("is empty; write a duration such as \"90m\"".to_owned());
    }
    let mut total_ms: u64 = 0;
    while !rest.is_empty() {
        let (value, after_number) = leading_number(rest)
            .ok_or_else(|| format!("{text:?} is not a duration; write one such as \"90m\""))?;
        if after_number.starts_with(['.', ',']) {
            return Err(format!(
                "{text:?} has a fraction; combine units instead, as in \"1h30m\""
            ));
        }
        let unit_len = after_number
            .find(|character: char| !character.is_ascii_alphabetic())
            .unwrap_or(after_number.len());
        let (unit, after_unit) = after_number.split_at(unit_len);
        let factor_ms: u64 = match unit {
            "ms" => 1,
            "s" => 1000,
            "m" => 60 * 1000,
            "h" => 60 * 60 * 1000,
            "d" => 24 * 60 * 60 * 1000,
            "" => {
                return Err(format!(
                    "{text:?} has no unit; use ms, s, m, h or d, as in \"{value}m\""
                ));
            }
            other => {
                return Err(format!(
                    "{other:?} is not a unit of time; use ms, s, m, h or d"
                ));
            }
        };
        total_ms = value
            .checked_mul(factor_ms)
            .and_then(|part| total_ms.checked_add(part))
            .ok_or_else(|| format!("{text:?} is too long a time"))?;
        rest = after_unit.trim_start();
    }
    Ok(Duration::from_millis(total_ms))
}

/// Parses a size in bytes such as `"16MiB"`, `"8G"` or `"500KB"`.
///
/// `K`, `M`, `G` and `KiB`, `MiB`, `GiB` are powers of 1024; `KB`, `MB`,
/// `GB` are powers of 1000; `B` is bytes. A number without a unit is
/// refused.
///
/// # Errors
///
/// Returns a description of what is wrong with the text.
pub fn parse_size(text: &str) -> Result<u64, String> {
    let trimmed = text.trim();
    let (value, unit) = leading_number(trimmed)
        .ok_or_else(|| format!("{text:?} is not a size; write one such as \"16MiB\""))?;
    let factor: u64 = match unit.trim_start() {
        "B" => 1,
        "K" | "KiB" => 1 << 10,
        "M" | "MiB" => 1 << 20,
        "G" | "GiB" => 1 << 30,
        "KB" => 1000,
        "MB" => 1_000_000,
        "GB" => 1_000_000_000,
        "" => {
            return Err(format!(
                "{text:?} has no unit; use B, K, M, G, KiB, MiB, GiB, KB, MB or GB"
            ));
        }
        other => {
            return Err(format!(
                "{other:?} is not a unit of size; use B, K, M, G, KiB, MiB, GiB, KB, MB or GB"
            ));
        }
    };
    value
        .checked_mul(factor)
        .ok_or_else(|| format!("{text:?} is too large a size"))
}

/// Splits leading ASCII digits off `text` and reads them as a number.
fn leading_number(text: &str) -> Option<(u64, &str)> {
    let digits = text
        .find(|character: char| !character.is_ascii_digit())
        .unwrap_or(text.len());
    let (number, rest) = text.split_at(digits);
    Some((number.parse().ok()?, rest))
}

#[derive(Default)]
struct Problems(Vec<Problem>);

impl Problems {
    fn add(&mut self, key: impl Into<String>, message: impl Into<String>) {
        self.0.push(Problem {
            key: key.into(),
            message: message.into(),
        });
    }
}

// ---------------------------------------------------------------------------
// The file as written. Every table refuses keys it does not know.
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawConfig {
    version: Option<i64>,
    campaign: Option<RawCampaign>,
    #[serde(default)]
    budget: RawBudget,
    #[serde(default, rename = "loop")]
    loop_control: RawLoop,
    #[serde(default, rename = "gate")]
    gates: Vec<RawGate>,
    #[serde(default, rename = "experiment")]
    experiments: Vec<RawExperiment>,
    #[serde(default, rename = "metric")]
    metrics: Vec<RawMetric>,
    #[serde(default)]
    sandbox: RawSandbox,
    #[serde(default, rename = "executor")]
    executors: BTreeMap<String, RawExecutor>,
    #[serde(default, rename = "phase")]
    phases: BTreeMap<String, RawPhase>,
    #[serde(default)]
    forge: RawForge,
    #[serde(default)]
    merge: RawMerge,
    #[serde(default)]
    ledger: RawLedger,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawLedger {
    mirror: Option<String>,
    mirror_branch: Option<String>,
}

impl RawLedger {
    fn check(self, problems: &mut Problems) -> LedgerConfig {
        let on = match self.mirror.as_deref() {
            None | Some("none") => false,
            Some("branch") => true,
            Some(_) => {
                problems.add("ledger.mirror", "must be \"none\" or \"branch\"");
                false
            }
        };
        let branch = self
            .mirror_branch
            .unwrap_or_else(|| DEFAULT_MIRROR_BRANCH.to_owned());
        if !is_valid_mirror_branch(&branch) {
            problems.add(
                "ledger.mirror_branch",
                format!(
                    "must be a branch under {ENGINE_BRANCH_PREFIX} that no iteration uses, \
                     such as {DEFAULT_MIRROR_BRANCH:?}: the engine writes to no other branch"
                ),
            );
        }
        LedgerConfig {
            mirror_branch: on.then_some(branch),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawCampaign {
    name: Option<String>,
    mission_file: Option<String>,
    base_branch: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawBudget {
    iteration: Option<RawLimits>,
    #[serde(default)]
    phase: BTreeMap<String, RawLimits>,
    daily: Option<RawLimits>,
    total: Option<RawLimits>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawLimits {
    wall_clock: Option<String>,
    cost_usd: Option<Number>,
    tokens: Option<i64>,
    agent_runs: Option<i64>,
    iterations: Option<i64>,
}

/// TOML keeps integers and floats apart; an amount of money may be either.
#[derive(Clone, Copy, Deserialize)]
#[serde(untagged)]
enum Number {
    Integer(i64),
    Float(f64),
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawForge {
    kind: Option<String>,
    repo: Option<String>,
    token_env: Option<String>,
    api_url: Option<String>,
    control_issue: Option<i64>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawMerge {
    mode: Option<String>,
    max_changed_lines: Option<i64>,
    max_changed_files: Option<i64>,
    max_binary_bytes: Option<i64>,
    protected_paths: Option<Vec<String>>,
    test_removal_limit: Option<i64>,
    require_ci: Option<bool>,
    ci_timeout: Option<String>,
    auto_revert: Option<bool>,
    dependencies: Option<String>,
    dependency_paths: Option<Vec<String>>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawLoop {
    lanes: Option<i64>,
    max_agent_attempts: Option<i64>,
    max_phase_attempts: Option<i64>,
    breaker_threshold: Option<i64>,
    backoff_initial: Option<String>,
    backoff_max: Option<String>,
    item_max_attempts: Option<i64>,
    kind_max_streak: Option<i64>,
    streak_kinds: Option<Vec<String>>,
    stall_after: Option<i64>,
    learnings_max_bytes: Option<i64>,
    run_files_kept: Option<i64>,
    no_progress: Option<RawNoProgress>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawNoProgress {
    unchanged_tree: Option<i64>,
    same_failure: Option<i64>,
    oscillation: Option<bool>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawGate {
    name: Option<String>,
    run: Option<String>,
    stage: Option<Stage>,
    required: Option<bool>,
    timeout: Option<String>,
    idle_timeout: Option<String>,
    retries: Option<i64>,
    parallel: Option<bool>,
    max_output: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawExperiment {
    name: Option<String>,
    run: Option<String>,
    timeout: Option<String>,
    trials: Option<i64>,
    metrics_file: Option<String>,
    max_output: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawMetric {
    name: Option<String>,
    direction: Option<String>,
    aggregate: Option<String>,
    ratchet: Option<bool>,
    tolerance: Option<Number>,
    at_least: Option<Number>,
    at_most: Option<Number>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSandbox {
    kind: Option<String>,
    network: Option<String>,
    allow: Option<Vec<String>>,
    read_only: Option<Vec<String>>,
    writable: Option<Vec<String>>,
    memory_max: Option<String>,
    cpu_max: Option<String>,
    tasks_max: Option<i64>,
    env_allow: Option<Vec<String>>,
}

// ---------------------------------------------------------------------------
// Checking.
// ---------------------------------------------------------------------------

/// The most `sandbox.cpu_max` takes: a thousand processors.
const MOST_CPU_PERCENT: u32 = 100_000;

const NO_LIMIT_HINT: &str = "must be greater than 0; leave the key out for no limit";

impl RawConfig {
    fn check(mut self, problems: &mut Problems) -> Config {
        match self.version {
            Some(version) if version == i64::from(CONFIG_VERSION) => {}
            Some(version) => problems.add(
                "version",
                format!(
                    "version {version} is not supported; this engine reads version {CONFIG_VERSION}"
                ),
            ),
            None => problems.add(
                "version",
                format!("is required; write `version = {CONFIG_VERSION}`"),
            ),
        }

        let campaign = match self.campaign {
            Some(campaign) => campaign.check(problems),
            None => {
                problems.add("campaign", "the [campaign] table is required");
                CampaignConfig {
                    name: String::new(),
                    mission_file: String::new(),
                    base_branch: String::new(),
                }
            }
        };

        let budget = self.budget.check(problems);
        let max_agent_attempts = small_count(
            "loop.max_agent_attempts",
            self.loop_control.max_agent_attempts,
            DEFAULT_AGENT_ATTEMPTS,
            problems,
        );
        if max_agent_attempts == 0 {
            problems.add(
                "loop.max_agent_attempts",
                "must be at least 1: a phase that may not call its agent cannot pass",
            );
        }
        let selection = self.loop_control.selection(problems);
        let learnings_max_bytes = match self.loop_control.learnings_max_bytes.take() {
            None => DEFAULT_LEARNINGS_MAX_BYTES,
            Some(bytes) => usize::try_from(bytes)
                .ok()
                .filter(|bytes| *bytes <= MAX_LEARNINGS_MAX_BYTES)
                .unwrap_or_else(|| {
                    problems.add(
                        "loop.learnings_max_bytes",
                        format!("must be a whole number from 0 to {MAX_LEARNINGS_MAX_BYTES}"),
                    );
                    DEFAULT_LEARNINGS_MAX_BYTES
                }),
        };
        let run_files_kept = match self.loop_control.run_files_kept.take() {
            None => DEFAULT_RUN_FILES_KEPT,
            Some(count) => u32::try_from(count)
                .ok()
                .filter(|count| *count == 0 || *count >= MIN_RUN_FILES_KEPT)
                .unwrap_or_else(|| {
                    problems.add(
                        "loop.run_files_kept",
                        format!(
                            "must be 0 (keep all) or a whole number from {MIN_RUN_FILES_KEPT} up: \
                             the planner reads the summaries of the latest iterations"
                        ),
                    );
                    DEFAULT_RUN_FILES_KEPT
                }),
        };
        let (policy, no_progress) = self.loop_control.check(budget, problems);

        let mut seen = BTreeSet::new();
        let gates = self
            .gates
            .into_iter()
            .enumerate()
            .map(|(index, gate)| {
                let gate = gate.check(index, problems);
                if is_valid_gate_name(&gate.name) && !seen.insert(gate.name.clone()) {
                    problems.add(
                        format!("gate[{index}].name"),
                        format!("there is already a gate named {:?}", gate.name),
                    );
                }
                gate
            })
            .collect();

        let gates: Vec<GateConfig> = gates;

        if self.experiments.len() > MAX_EXPERIMENTS {
            problems.add(
                "experiment",
                format!(
                    "there are {} experiments; the limit is {MAX_EXPERIMENTS}",
                    self.experiments.len()
                ),
            );
        }
        let mut seen = BTreeSet::new();
        let experiments: Vec<ExperimentConfig> = self
            .experiments
            .into_iter()
            .enumerate()
            .map(|(index, experiment)| {
                let experiment = experiment.check(index, problems);
                if is_valid_gate_name(&experiment.name) && !seen.insert(experiment.name.clone()) {
                    problems.add(
                        format!("experiment[{index}].name"),
                        format!("there is already an experiment named {:?}", experiment.name),
                    );
                }
                experiment
            })
            .collect();
        if self.metrics.len() > MAX_METRICS {
            problems.add(
                "metric",
                format!(
                    "there are {} metrics; the limit is {MAX_METRICS}",
                    self.metrics.len()
                ),
            );
        }
        let mut seen = BTreeSet::new();
        let metrics: Vec<MetricConfig> = self
            .metrics
            .into_iter()
            .enumerate()
            .map(|(index, metric)| {
                let metric = metric.check(index, &experiments, problems);
                if !metric.name.is_empty() && !seen.insert(metric.name.clone()) {
                    problems.add(
                        format!("metric[{index}].name"),
                        format!("there is already a metric named {:?}", metric.name),
                    );
                }
                metric
            })
            .collect();

        let sandbox = self.sandbox.check(problems);
        let (executors, phases) = executor::check(self.executors, self.phases, problems);
        // As for the `[sandbox]` table itself: a key that only a
        // confinement can enforce is an error where nothing is confined.
        if sandbox.kind == SandboxKind::None {
            for executor in &executors {
                let set = [
                    ("network", executor.sandbox.network.is_some()),
                    ("allow", !executor.sandbox.allow.is_empty()),
                    ("read_only", !executor.sandbox.read_only.is_empty()),
                    ("writable", !executor.sandbox.writable.is_empty()),
                ];
                for (key, _) in set.iter().filter(|(_, set)| *set) {
                    problems.add(
                        format!("executor.{}.{key}", executor.name),
                        "this takes a confinement to enforce; set sandbox.kind = \"bwrap\" \
                         or remove the key",
                    );
                }
            }
        }
        let forge = self.forge.check(problems);
        let merge = self.merge.check(forge.kind(), problems);
        let ledger = self.ledger.check(problems);
        // Merging unattended needs something that can say no.
        if merge.mode == MergeMode::Auto && !gates.iter().any(|gate| gate.required) {
            problems.add(
                "merge.mode",
                "\"auto\" needs at least one required gate: without one nothing would judge \
                 what gets merged. Define a gate or use \"review\"",
            );
        }

        Config {
            campaign,
            policy,
            no_progress,
            max_agent_attempts,
            selection,
            learnings_max_bytes,
            run_files_kept,
            gates,
            experiments,
            metrics,
            surface: None,
            sandbox,
            executors,
            phases,
            forge,
            merge,
            ledger,
        }
    }
}

impl RawCampaign {
    fn check(self, problems: &mut Problems) -> CampaignConfig {
        let name = match self.name {
            None => {
                problems.add("campaign.name", "is required");
                String::new()
            }
            Some(name) => {
                if !is_valid_campaign_name(&name) {
                    problems.add(
                        "campaign.name",
                        format!(
                            "{name:?} is not a valid name; use 1 to {MAX_NAME_LEN} lowercase \
                             letters, digits and hyphens, starting with a letter or digit"
                        ),
                    );
                }
                name
            }
        };

        let mission_file = self
            .mission_file
            .unwrap_or_else(|| ".treadmill/MISSION.md".to_owned());
        let escapes = mission_file.split('/').any(|part| part == "..");
        if mission_file.is_empty()
            || mission_file.starts_with('/')
            || escapes
            || mission_file.contains('\0')
        {
            problems.add(
                "campaign.mission_file",
                "must be a path inside the repository, relative to its root",
            );
        }

        let base_branch = self.base_branch.unwrap_or_else(|| "main".to_owned());
        let odd = |character: char| character.is_whitespace() || character.is_control();
        if base_branch.is_empty() || base_branch.starts_with('-') || base_branch.contains(odd) {
            problems.add("campaign.base_branch", "is not a usable branch name");
        }

        CampaignConfig {
            name,
            mission_file,
            base_branch,
        }
    }
}

impl RawBudget {
    fn check(self, problems: &mut Problems) -> BudgetPolicy {
        let mut policy = BudgetPolicy::default();
        if let Some(limits) = self.iteration {
            policy.iteration = limits.check("budget.iteration", false, problems);
        }
        for (name, limits) in self.phase {
            let key = format!("budget.phase.{name}");
            let phase = Phase::ALL.into_iter().find(|phase| phase.as_str() == name);
            match phase {
                Some(phase) => policy.phase[phase.index()] = limits.check(&key, false, problems),
                None => problems.add(
                    key,
                    "is not a phase; the phases are plan, build, experiment and feedback",
                ),
            }
        }
        if let Some(limits) = self.daily {
            policy.daily = limits.check("budget.daily", true, problems);
        }
        if let Some(limits) = self.total {
            policy.total = limits.check("budget.total", true, problems);
        }
        policy
    }
}

impl RawLimits {
    fn check(self, table: &str, may_count_iterations: bool, problems: &mut Problems) -> Limits {
        let mut count = |name: &str, value: Option<i64>| -> Option<u64> {
            let value = value?;
            match u64::try_from(value) {
                Ok(count) if count > 0 => Some(count),
                _ => {
                    problems.add(format!("{table}.{name}"), NO_LIMIT_HINT);
                    None
                }
            }
        };
        let tokens = count("tokens", self.tokens);
        let agent_runs = count("agent_runs", self.agent_runs);
        let iterations = count("iterations", self.iterations);
        if iterations.is_some() && !may_count_iterations {
            problems.add(
                format!("{table}.iterations"),
                "only budget.daily and budget.total can limit the number of iterations",
            );
        }

        let wall_clock_ms = self.wall_clock.and_then(|text| {
            positive_duration(&format!("{table}.wall_clock"), &text, problems)
                .map(|duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX))
        });

        let cost_micros = self.cost_usd.and_then(|number| {
            let key = format!("{table}.cost_usd");
            match micro_dollars(number) {
                Ok(0) => {
                    problems.add(key, NO_LIMIT_HINT);
                    None
                }
                Ok(micros) => Some(micros),
                Err(message) => {
                    problems.add(key, message);
                    None
                }
            }
        });

        Limits {
            wall_clock_ms,
            tokens,
            cost_micros,
            agent_runs,
            iterations: iterations.filter(|_| may_count_iterations),
        }
    }
}

/// Converts an amount in US dollars to millionths of a dollar.
fn micro_dollars(number: Number) -> Result<u64, &'static str> {
    const TOO_MUCH: &str = "is too large an amount";
    match number {
        Number::Integer(dollars) => u64::try_from(dollars)
            .map_err(|_| "must not be negative")?
            .checked_mul(1_000_000)
            .ok_or(TOO_MUCH),
        Number::Float(dollars) => {
            if !dollars.is_finite() {
                return Err("must be a finite number");
            }
            if dollars < 0.0 {
                return Err("must not be negative");
            }
            let micros = (dollars * 1e6).round();
            // 2^53: up to here every whole number of micro-dollars is exact.
            if micros > 9_007_199_254_740_992.0 {
                return Err(TOO_MUCH);
            }
            if dollars > 0.0 && micros < 1.0 {
                return Err("is less than a millionth of a dollar");
            }
            #[expect(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "checked just above: finite, not negative, below 2^53"
            )]
            Ok(micros as u64)
        }
    }
}

fn positive_duration(key: &str, text: &str, problems: &mut Problems) -> Option<Duration> {
    match parse_duration(text) {
        Ok(duration) if duration.is_zero() => {
            problems.add(key, "must be longer than zero");
            None
        }
        Ok(duration) => Some(duration),
        Err(message) => {
            problems.add(key, message);
            None
        }
    }
}

/// Whether `name` can name an environment variable: `[A-Za-z_][A-Za-z0-9_]*`.
fn is_valid_env_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    bytes
        .next()
        .is_some_and(|byte| byte.is_ascii_alphabetic() || byte == b'_')
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

/// Reads a small non-negative count, reporting anything else.
fn small_count(key: &str, value: Option<i64>, default: u32, problems: &mut Problems) -> u32 {
    match value {
        None => default,
        Some(value) => u32::try_from(value).unwrap_or_else(|_| {
            problems.add(key, "must be a whole number from 0 up");
            default
        }),
    }
}

impl RawLoop {
    /// The keys that rule which backlog item may be taken up. They are
    /// taken out of the table, and the rest is left for [`Self::check`].
    fn selection(&mut self, problems: &mut Problems) -> SelectionPolicy {
        let defaults = SelectionPolicy::default();
        let item_max_attempts = small_count(
            "loop.item_max_attempts",
            self.item_max_attempts.take(),
            defaults.item_max_attempts,
            problems,
        );
        let kind_max_streak = small_count(
            "loop.kind_max_streak",
            self.kind_max_streak.take(),
            defaults.kind_max_streak,
            problems,
        );
        let stall_after = small_count(
            "loop.stall_after",
            self.stall_after.take(),
            defaults.stall_after,
            problems,
        );
        let streak_kinds = match self.streak_kinds.take() {
            None => defaults.streak_kinds,
            Some(names) => {
                let mut kinds = Vec::new();
                for (index, name) in names.iter().enumerate() {
                    match WorkKind::parse(name) {
                        Some(kind) if kinds.contains(&kind) => problems.add(
                            format!("loop.streak_kinds[{index}]"),
                            format!("{name:?} is in the list twice"),
                        ),
                        Some(kind) => kinds.push(kind),
                        None => problems.add(
                            format!("loop.streak_kinds[{index}]"),
                            format!(
                                "{name:?} is not a kind of work; expected one of {}",
                                WorkKind::ALL
                                    .iter()
                                    .map(|kind| kind.as_str())
                                    .collect::<Vec<_>>()
                                    .join(", ")
                            ),
                        ),
                    }
                }
                kinds
            }
        };
        SelectionPolicy {
            item_max_attempts,
            kind_max_streak,
            streak_kinds,
            stall_after,
        }
    }

    fn check(self, budget: BudgetPolicy, problems: &mut Problems) -> (Policy, NoProgressPolicy) {
        let defaults = Policy::default();

        let max_phase_attempts = small_count(
            "loop.max_phase_attempts",
            self.max_phase_attempts,
            defaults.max_phase_attempts,
            problems,
        );
        if max_phase_attempts == 0 {
            problems.add(
                "loop.max_phase_attempts",
                "must be at least 1: the first start of a phase counts",
            );
        }
        let breaker_threshold = small_count(
            "loop.breaker_threshold",
            self.breaker_threshold,
            defaults.breaker_threshold,
            problems,
        );

        let lanes = match self.lanes {
            None => defaults.lanes,
            Some(lanes) => u32::try_from(lanes)
                .ok()
                .filter(|lanes| (1..=MAX_LANES).contains(lanes))
                .unwrap_or_else(|| {
                    problems.add("loop.lanes", format!("must be between 1 and {MAX_LANES}"));
                    defaults.lanes
                }),
        };

        // Zero is allowed for the initial pause: it switches backoff off.
        let mut pause = |key: &str, text: Option<String>, default: Duration| match text {
            None => default,
            Some(text) => parse_duration(&text).unwrap_or_else(|message| {
                problems.add(key, message);
                default
            }),
        };
        let initial = pause(
            "loop.backoff_initial",
            self.backoff_initial,
            defaults.backoff.initial,
        );
        let max = pause("loop.backoff_max", self.backoff_max, defaults.backoff.max);
        if max < initial {
            problems.add(
                "loop.backoff_max",
                "must not be shorter than loop.backoff_initial",
            );
        }

        let no_progress_defaults = NoProgressPolicy::default();
        let raw = self.no_progress.unwrap_or_default();
        let no_progress = NoProgressPolicy {
            unchanged_tree: small_count(
                "loop.no_progress.unchanged_tree",
                raw.unchanged_tree,
                no_progress_defaults.unchanged_tree,
                problems,
            ),
            same_failure: small_count(
                "loop.no_progress.same_failure",
                raw.same_failure,
                no_progress_defaults.same_failure,
                problems,
            ),
            oscillation: raw.oscillation.unwrap_or(no_progress_defaults.oscillation),
        };

        let policy = Policy {
            breaker_threshold,
            max_phase_attempts,
            backoff: Backoff { initial, max },
            budget,
            lanes,
        };
        (policy, no_progress)
    }
}

impl RawGate {
    fn check(self, index: usize, problems: &mut Problems) -> GateConfig {
        let key = |field: &str| format!("gate[{index}].{field}");

        let name = match self.name {
            None => {
                problems.add(key("name"), "is required");
                String::new()
            }
            Some(name) => {
                if !is_valid_gate_name(&name) {
                    problems.add(
                        key("name"),
                        format!(
                            "{name:?} is not a valid name; use 1 to {MAX_NAME_LEN} lowercase \
                             letters, digits, hyphens and underscores, starting with a letter \
                             or digit"
                        ),
                    );
                }
                name
            }
        };

        let run = self.run.unwrap_or_default();
        if run.trim().is_empty() {
            problems.add(key("run"), "is required: the command that the gate runs");
        } else if run.contains('\0') {
            problems.add(key("run"), "must not contain a NUL character");
        }

        let timeout = self
            .timeout
            .and_then(|text| positive_duration(&key("timeout"), &text, problems))
            .unwrap_or(DEFAULT_GATE_TIMEOUT);
        let idle_timeout = self
            .idle_timeout
            .and_then(|text| positive_duration(&key("idle_timeout"), &text, problems));

        let retries = small_count(&key("retries"), self.retries, 0, problems);
        if retries > MAX_GATE_RETRIES {
            problems.add(
                key("retries"),
                format!(
                    "must be at most {MAX_GATE_RETRIES}; a gate that needs more is broken, \
                     not flaky"
                ),
            );
        }

        let max_output = match self.max_output.as_deref().map(parse_size) {
            None => DEFAULT_GATE_MAX_OUTPUT,
            Some(Ok(0)) => {
                problems.add(key("max_output"), "must be greater than 0");
                DEFAULT_GATE_MAX_OUTPUT
            }
            Some(Ok(bytes)) => bytes,
            Some(Err(message)) => {
                problems.add(key("max_output"), message);
                DEFAULT_GATE_MAX_OUTPUT
            }
        };

        GateConfig {
            name,
            run,
            stage: self.stage.unwrap_or(Stage::Build),
            required: self.required.unwrap_or(true),
            timeout,
            idle_timeout,
            retries,
            parallel: self.parallel.unwrap_or(false),
            max_output,
        }
    }
}

impl RawExperiment {
    fn check(self, index: usize, problems: &mut Problems) -> ExperimentConfig {
        let key = |field: &str| format!("experiment[{index}].{field}");

        let name = match self.name {
            None => {
                problems.add(key("name"), "is required");
                String::new()
            }
            Some(name) => {
                if !is_valid_gate_name(&name) {
                    problems.add(
                        key("name"),
                        format!(
                            "{name:?} is not a valid name; use 1 to {MAX_NAME_LEN} lowercase \
                             letters, digits, hyphens and underscores, starting with a letter \
                             or digit"
                        ),
                    );
                } else if RESERVED_EXPERIMENT_NAMES.contains(&name.as_str()) {
                    problems.add(
                        key("name"),
                        format!(
                            "{name:?} is kept for numbers the engine collects by itself; \
                             choose another name"
                        ),
                    );
                }
                name
            }
        };

        let run = self.run.unwrap_or_default();
        if run.trim().is_empty() {
            problems.add(
                key("run"),
                "is required: the command that the experiment runs",
            );
        } else if run.contains('\0') {
            problems.add(key("run"), "must not contain a NUL character");
        }

        let timeout = self
            .timeout
            .and_then(|text| positive_duration(&key("timeout"), &text, problems))
            .unwrap_or(DEFAULT_GATE_TIMEOUT);

        let trials = small_count(&key("trials"), self.trials, 1, problems);
        if trials == 0 || trials > MAX_TRIALS {
            problems.add(key("trials"), format!("must be from 1 to {MAX_TRIALS}"));
        }

        let metrics_file = self
            .metrics_file
            .unwrap_or_else(|| "metrics.json".to_owned());
        let odd = |part: &str| part.is_empty() || part == "." || part == "..";
        if metrics_file.len() > 255
            || metrics_file.chars().any(char::is_control)
            || metrics_file.split('/').any(odd)
        {
            problems.add(
                key("metrics_file"),
                "must be the path of a file below the directory the engine makes for a trial, \
                 such as \"metrics.json\"",
            );
        }

        let max_output = match self.max_output.as_deref().map(parse_size) {
            None => DEFAULT_GATE_MAX_OUTPUT,
            Some(Ok(0)) => {
                problems.add(key("max_output"), "must be greater than 0");
                DEFAULT_GATE_MAX_OUTPUT
            }
            Some(Ok(bytes)) => bytes,
            Some(Err(message)) => {
                problems.add(key("max_output"), message);
                DEFAULT_GATE_MAX_OUTPUT
            }
        };

        ExperimentConfig {
            name,
            run,
            timeout,
            trials: trials.clamp(1, MAX_TRIALS),
            metrics_file,
            max_output,
        }
    }
}

impl RawMetric {
    fn check(
        self,
        index: usize,
        experiments: &[ExperimentConfig],
        problems: &mut Problems,
    ) -> MetricConfig {
        let key = |field: &str| format!("metric[{index}].{field}");

        let name = match self.name {
            None => {
                problems.add(key("name"), "is required");
                String::new()
            }
            Some(name) => {
                match name.split_once('.') {
                    Some((experiment, number))
                        if !experiment.is_empty() && is_valid_metric_key(number) =>
                    {
                        if experiment == SURFACE {
                            if name != SURFACE_PASSING {
                                problems.add(
                                    key("name"),
                                    format!(
                                        "{name:?} is not something the engine counts; the \
                                         metric over {SURFACE_FILE} is {SURFACE_PASSING:?}"
                                    ),
                                );
                            } else if self.direction.as_deref() == Some("down") {
                                problems.add(
                                    key("direction"),
                                    "must be \"up\": it counts the scenarios that pass",
                                );
                            } else if self.aggregate.is_some() {
                                problems.add(
                                    key("aggregate"),
                                    "has no effect: a scenario passes when every trial says so",
                                );
                            }
                        } else if !experiments.iter().any(|one| one.name == experiment) {
                            problems.add(
                                key("name"),
                                format!(
                                    "{name:?} begins with {experiment:?}, and there is no \
                                     experiment of that name; a metric is named \
                                     <experiment>.<key in its metrics file>"
                                ),
                            );
                        }
                    }
                    _ => problems.add(
                        key("name"),
                        format!(
                            "{name:?} is not the name of a metric; write \
                             <experiment>.<key in its metrics file>, the key in letters, \
                             digits, dots, hyphens and underscores"
                        ),
                    ),
                }
                name
            }
        };

        let direction = match self.direction.as_deref() {
            Some("up") => Direction::Up,
            Some("down") => Direction::Down,
            None => {
                problems.add(
                    key("direction"),
                    "is required: \"up\" when more is better, \"down\" when less is",
                );
                Direction::Up
            }
            Some(other) => {
                problems.add(
                    key("direction"),
                    format!("{other:?} is not a direction; use \"up\" or \"down\""),
                );
                Direction::Up
            }
        };
        let aggregate = match self.aggregate.as_deref() {
            None | Some("mean") => Aggregate::Mean,
            Some("median") => Aggregate::Median,
            Some("min") => Aggregate::Min,
            Some("max") => Aggregate::Max,
            Some("p95") => Aggregate::P95,
            Some(other) => {
                problems.add(
                    key("aggregate"),
                    format!(
                        "{other:?} is not a way to put trials together; use \"mean\", \
                         \"median\", \"min\", \"max\" or \"p95\""
                    ),
                );
                Aggregate::Mean
            }
        };

        let mut number = |field: &str, value: Option<Number>| -> Option<f64> {
            let value = match value? {
                Number::Integer(whole) => whole as f64,
                Number::Float(float) => float,
            };
            if value.is_finite() {
                Some(value)
            } else {
                problems.add(key(field), "must be a finite number");
                None
            }
        };
        let tolerance = number("tolerance", self.tolerance).unwrap_or(0.0);
        let at_least = number("at_least", self.at_least);
        let at_most = number("at_most", self.at_most);
        if tolerance < 0.0 {
            problems.add(
                key("tolerance"),
                "must not be negative: it is how much worse a change may make the metric",
            );
        }
        let ratchet = self.ratchet.unwrap_or(false);
        if self.tolerance.is_some() && !ratchet {
            problems.add(
                key("tolerance"),
                "has no effect without `ratchet = true`; set that or leave this out",
            );
        }
        if let (Some(least), Some(most)) = (at_least, at_most)
            && least > most
        {
            problems.add(
                key("at_least"),
                "is greater than at_most: no value could be both",
            );
        }

        MetricConfig {
            name,
            direction,
            aggregate,
            ratchet,
            tolerance: tolerance.max(0.0),
            at_least,
            at_most,
        }
    }
}

/// Whether `path` is one the confinement can be told about: absolute, or
/// below the home directory, and without a part that leads back up.
/// Whether `text` names a host a confined command may reach: `name` or
/// `*.name`, an address in the place of the name (one of the sixth version
/// in brackets), and a port after a colon. What the proxy reads; see
/// `treadmill_proc::net::Rule`.
fn is_allow_rule(text: &str) -> bool {
    let (host, port) = match text.strip_prefix('[') {
        Some(rest) => match rest.split_once(']') {
            Some((address, "")) => (address, None),
            Some((address, after)) => match after.strip_prefix(':') {
                Some(port) => (address, Some(port)),
                None => return false,
            },
            None => return false,
        },
        None => match text.rsplit_once(':') {
            Some((host, port)) if !host.contains(':') => (host, Some(port)),
            _ => (text, None),
        },
    };
    if port.is_some_and(|port| !port.parse::<u16>().is_ok_and(|port| port > 0)) {
        return false;
    }
    let host = host.strip_prefix("*.").unwrap_or(host);
    !host.is_empty()
        && !host.starts_with(['.', '-'])
        && !host.ends_with(['.', '-'])
        && !host.contains("..")
        && host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':'))
}

/// The `allow` list of the table `at`, whose `network` key says `network`
/// (`None`: it has no such key). A list is for the allowlist and for
/// nothing else, and the allowlist is nothing without one.
fn check_allow(
    at: &str,
    network: Option<SandboxNetwork>,
    given: Option<Vec<String>>,
    problems: &mut Problems,
) -> Vec<String> {
    let listed = network == Some(SandboxNetwork::Allowlist);
    let mut kept = Vec::new();
    match (&given, listed) {
        (Some(_), false) => problems.add(
            format!("{at}.allow"),
            "this list is read only with network = \"allowlist\" in the same table",
        ),
        (None, true) => problems.add(
            format!("{at}.network"),
            format!(
                "\"allowlist\" needs the hosts: set {at}.allow, such as \
                 [\"crates.io\", \"*.crates.io\"]"
            ),
        ),
        (Some(given), true) if given.is_empty() => problems.add(
            format!("{at}.allow"),
            "an empty list reaches nothing; use network = \"deny\" for that",
        ),
        _ => {}
    }
    for (index, rule) in given.unwrap_or_default().into_iter().enumerate() {
        if !is_allow_rule(&rule) {
            problems.add(
                format!("{at}.allow[{index}]"),
                format!(
                    "{rule:?} is not a host: write a name such as \"crates.io\", every name \
                     below one as \"*.crates.io\", and a port after a colon. Without a port, \
                     443 and 80 are meant"
                ),
            );
        } else if !kept.contains(&rule) {
            kept.push(rule);
        }
    }
    kept
}

fn is_sandbox_path(path: &str) -> bool {
    let rest = match path.strip_prefix("~/") {
        Some(rest) => rest,
        None if path.starts_with('/') => path,
        None => return false,
    };
    !rest.contains('\0') && !rest.split('/').any(|part| part == "..")
}

impl RawSandbox {
    fn check(self, problems: &mut Problems) -> SandboxConfig {
        let kind = match self.kind.as_deref() {
            None | Some("none") => SandboxKind::None,
            Some("bwrap") => SandboxKind::Bwrap,
            Some(later @ "podman") => {
                problems.add(
                    "sandbox.kind",
                    format!(
                        "{later:?} is not supported by this version yet; \
                         use \"bwrap\" or \"none\""
                    ),
                );
                SandboxKind::None
            }
            Some(other) => {
                problems.add(
                    "sandbox.kind",
                    format!("{other:?} is not a sandbox kind; use \"bwrap\" or \"none\""),
                );
                SandboxKind::None
            }
        };

        // A key that only a confinement can enforce is an error without
        // one: a file that says `network = "deny"` and confines nothing
        // would be believed.
        let unenforced = |key: &str, problems: &mut Problems| {
            if kind == SandboxKind::None {
                problems.add(
                    format!("sandbox.{key}"),
                    "this takes a confinement to enforce; set sandbox.kind = \"bwrap\" \
                     or remove the key",
                );
            }
        };
        let network = match self.network.as_deref() {
            None => SandboxNetwork::Deny,
            Some(name) => {
                unenforced("network", problems);
                match name {
                    "deny" => SandboxNetwork::Deny,
                    "host" => SandboxNetwork::Host,
                    "allowlist" => SandboxNetwork::Allowlist,
                    other => {
                        problems.add(
                            "sandbox.network",
                            format!(
                                "{other:?} is not a choice; use \"deny\", \"allowlist\" or \
                                 \"host\""
                            ),
                        );
                        SandboxNetwork::Deny
                    }
                }
            }
        };
        if self.allow.is_some() {
            unenforced("allow", problems);
        }
        let allow = check_allow(
            "sandbox",
            self.network.as_ref().map(|_| network),
            self.allow,
            problems,
        );
        let mut paths = |key: &str, given: Option<Vec<String>>| {
            let mut kept = Vec::new();
            if given.is_some() {
                unenforced(key, problems);
            }
            for (index, path) in given.unwrap_or_default().into_iter().enumerate() {
                if !is_sandbox_path(&path) {
                    problems.add(
                        format!("sandbox.{key}[{index}]"),
                        format!(
                            "{path:?} is not a path the confinement can take: \
                             it has to start with / or ~/"
                        ),
                    );
                } else if !kept.contains(&path) {
                    kept.push(path);
                }
            }
            kept
        };
        let read_only = paths("read_only", self.read_only);
        let writable = paths("writable", self.writable);

        let memory_max = self.memory_max.and_then(|text| {
            unenforced("memory_max", problems);
            match parse_size(&text) {
                Ok(0) => {
                    problems.add("sandbox.memory_max", NO_LIMIT_HINT);
                    None
                }
                Ok(bytes) => Some(bytes),
                Err(why) => {
                    problems.add("sandbox.memory_max", why);
                    None
                }
            }
        });
        let cpu_percent = self.cpu_max.and_then(|text| {
            unenforced("cpu_max", problems);
            let percent = text
                .trim()
                .strip_suffix('%')
                .and_then(|number| number.trim_end().parse::<u32>().ok());
            match percent {
                Some(0) => {
                    problems.add("sandbox.cpu_max", NO_LIMIT_HINT);
                    None
                }
                Some(percent) if percent <= MOST_CPU_PERCENT => Some(percent),
                Some(_) => {
                    problems.add(
                        "sandbox.cpu_max",
                        format!("{text:?} is more than {MOST_CPU_PERCENT}%"),
                    );
                    None
                }
                None => {
                    problems.add(
                        "sandbox.cpu_max",
                        format!(
                            "{text:?} is not a share of processor time; write hundredths of \
                             one processor such as \"200%\" for two"
                        ),
                    );
                    None
                }
            }
        });
        let tasks_max = self.tasks_max.and_then(|tasks| {
            unenforced("tasks_max", problems);
            match u64::try_from(tasks) {
                Ok(tasks) if tasks > 0 => Some(tasks),
                _ => {
                    problems.add("sandbox.tasks_max", NO_LIMIT_HINT);
                    None
                }
            }
        });

        let mut env_allow = Vec::new();
        for (index, name) in self.env_allow.unwrap_or_default().into_iter().enumerate() {
            if !is_valid_env_name(&name) {
                problems.add(
                    format!("sandbox.env_allow[{index}]"),
                    format!("{name:?} is not the name of an environment variable"),
                );
            } else if !env_allow.contains(&name) {
                env_allow.push(name);
            }
        }

        SandboxConfig {
            kind,
            network,
            allow,
            read_only,
            writable,
            memory_max,
            cpu_percent,
            tasks_max,
            env_allow,
        }
    }
}

/// Whether `text` names a repository at GitHub: `owner/name`.
fn is_github_repository(text: &str) -> bool {
    let part = |part: &str, dots: bool| {
        !part.is_empty()
            && part.len() <= 100
            && part != "."
            && part != ".."
            && part.bytes().all(|byte| {
                byte.is_ascii_alphanumeric()
                    || matches!(byte, b'-' | b'_')
                    || (dots && byte == b'.')
            })
    };
    text.split_once('/')
        .is_some_and(|(owner, name)| part(owner, false) && part(name, true))
}

/// Whether `text` can be the root of a forge's web interface: `https://`
/// and a host, or plain `http://` to this machine itself, which is what a
/// stand-in server in a test is reached by.
fn is_forge_url(text: &str) -> bool {
    let rest = match text.strip_prefix("https://") {
        Some(rest) => rest,
        None => match text.strip_prefix("http://") {
            Some(rest)
                if ["127.0.0.1", "localhost", "[::1]"].iter().any(|host| {
                    rest.strip_prefix(host)
                        .is_some_and(|after| after.is_empty() || after.starts_with([':', '/']))
                }) =>
            {
                rest
            }
            _ => return false,
        },
    };
    !rest.is_empty()
        && !rest.starts_with('/')
        && !rest.chars().any(|character| {
            character.is_control()
                || character.is_whitespace()
                || matches!(character, '?' | '#' | '@' | '"' | '\\')
        })
}

impl RawForge {
    fn check(self, problems: &mut Problems) -> ForgeConfig {
        let github = match self.kind.as_deref() {
            None | Some("local") => false,
            Some("github") => true,
            Some(later @ ("gitlab" | "forgejo")) => {
                problems.add(
                    "forge.kind",
                    format!(
                        "{later:?} is not supported by this version yet; use \"local\" or \
                         \"github\""
                    ),
                );
                false
            }
            Some(other) => {
                problems.add(
                    "forge.kind",
                    format!("{other:?} is not a kind of forge; use \"local\" or \"github\""),
                );
                false
            }
        };
        if !github {
            for (key, given) in [
                ("forge.repo", self.repo.is_some()),
                ("forge.token_env", self.token_env.is_some()),
                ("forge.api_url", self.api_url.is_some()),
                ("forge.control_issue", self.control_issue.is_some()),
            ] {
                if given {
                    problems.add(key, "is used with kind = \"github\" only");
                }
            }
            return ForgeConfig::Local;
        }

        let repo = self.repo.filter(|repo| {
            let valid = is_github_repository(repo);
            if !valid {
                problems.add(
                    "forge.repo",
                    format!("{repo:?} is not a repository at GitHub; the form is \"owner/name\""),
                );
            }
            valid
        });
        let token_env = match self.token_env {
            None => DEFAULT_FORGE_TOKEN_ENV.to_owned(),
            Some(name) if is_valid_env_name(&name) => name,
            // The value is not repeated: somebody may have put the token
            // itself here.
            Some(_) => {
                problems.add(
                    "forge.token_env",
                    "is not the name of an environment variable (letters, digits and _). The \
                     token itself does not belong in this file",
                );
                DEFAULT_FORGE_TOKEN_ENV.to_owned()
            }
        };
        let api_url = match self.api_url {
            None => DEFAULT_GITHUB_API_URL.to_owned(),
            Some(url) if is_forge_url(&url) => url.trim_end_matches('/').to_owned(),
            // Not repeated: what stands before the `@` may be a credential.
            Some(url) if url.contains('@') => {
                problems.add(
                    "forge.api_url",
                    "has a user or a password in it. A credential does not belong in this \
                     file; the token comes from the environment (forge.token_env)",
                );
                DEFAULT_GITHUB_API_URL.to_owned()
            }
            Some(url) => {
                problems.add(
                    "forge.api_url",
                    format!(
                        "{url:?} is not the address of a GitHub interface; the form is \
                         \"https://api.github.com\", or \"https://<host>/api/v3\" for GitHub \
                         Enterprise Server"
                    ),
                );
                DEFAULT_GITHUB_API_URL.to_owned()
            }
        };
        let control_issue = self.control_issue.and_then(|number| {
            let usable = u64::try_from(number).ok().filter(|number| *number > 0);
            if usable.is_none() {
                problems.add(
                    "forge.control_issue",
                    format!(
                        "{number} is not the number of an issue; issues are numbered from 1. \
                         Leave the key out for a campaign that is not steered from an issue"
                    ),
                );
            }
            usable
        });
        ForgeConfig::Github(GithubConfig {
            repo,
            token_env,
            api_url,
            control_issue,
        })
    }
}

impl RawMerge {
    fn check(self, forge: ForgeKind, problems: &mut Problems) -> MergeConfig {
        let defaults = MergeConfig::default();

        // A forge with checks of its own is waited for unless the file says
        // otherwise; the local forge has none to wait for.
        let has_checks = forge != ForgeKind::Local;
        let require_ci = match self.require_ci {
            None => has_checks,
            Some(true) if !has_checks => {
                problems.add(
                    "merge.require_ci",
                    "the local forge has no checks to wait for; leave this out or set it to false",
                );
                false
            }
            Some(value) => value,
        };
        let ci_timeout = match self.ci_timeout {
            None => defaults.ci_timeout,
            Some(text) => match positive_duration("merge.ci_timeout", &text, problems) {
                Some(duration) if duration > MAX_CI_TIMEOUT => {
                    problems.add("merge.ci_timeout", "must be seven days at most");
                    defaults.ci_timeout
                }
                Some(duration) => duration,
                None => defaults.ci_timeout,
            },
        };

        let mode = match self.mode.as_deref() {
            None => defaults.mode,
            Some("auto") => MergeMode::Auto,
            Some("review") => MergeMode::Review,
            Some("dry-run") => {
                problems.add(
                    "merge.mode",
                    "\"dry-run\" is not supported by this version yet; use \"review\", which \
                     merges nothing either",
                );
                defaults.mode
            }
            Some(other) => {
                problems.add(
                    "merge.mode",
                    format!("{other:?} is not a mode; use \"auto\" or \"review\""),
                );
                defaults.mode
            }
        };

        // Zero is a real limit here, unlike in the budgets: it means "none
        // of this goes in unseen", and nobody reads it as "no limit".
        let mut count = |key: &str, value: Option<i64>, default: u64| match value {
            None => default,
            Some(value) => u64::try_from(value).unwrap_or_else(|_| {
                problems.add(key, "must be a whole number from 0 up");
                default
            }),
        };
        let max_changed_lines = count(
            "merge.max_changed_lines",
            self.max_changed_lines,
            defaults.max_changed_lines,
        );
        let max_changed_files = count(
            "merge.max_changed_files",
            self.max_changed_files,
            defaults.max_changed_files,
        );
        let max_binary_bytes = count(
            "merge.max_binary_bytes",
            self.max_binary_bytes,
            defaults.max_binary_bytes,
        );
        let test_removal_limit = count(
            "merge.test_removal_limit",
            self.test_removal_limit,
            defaults.test_removal_limit,
        );

        let listed = self.protected_paths.unwrap_or_default();
        if listed.len() > MAX_PROTECTED_PATTERNS {
            problems.add(
                "merge.protected_paths",
                format!(
                    "lists {} patterns; the limit is {MAX_PROTECTED_PATTERNS}",
                    listed.len()
                ),
            );
        }
        let mut protected_paths = Vec::new();
        for (index, pattern) in listed.into_iter().enumerate() {
            match pattern_problem(&pattern) {
                Some(problem) => problems.add(
                    format!("merge.protected_paths[{index}]"),
                    format!("{pattern:?} {problem}"),
                ),
                None if protected_paths.contains(&pattern) => {}
                None => protected_paths.push(pattern),
            }
        }

        let dependencies = match self.dependencies.as_deref() {
            None => defaults.dependencies,
            Some("allow") => DependencyPolicy::Allow,
            Some("review") => DependencyPolicy::Review,
            Some("deny") => DependencyPolicy::Deny,
            Some(other) => {
                problems.add(
                    "merge.dependencies",
                    format!("{other:?} is not a choice; use \"allow\", \"review\" or \"deny\""),
                );
                defaults.dependencies
            }
        };
        let listed = self.dependency_paths.unwrap_or_default();
        if listed.len() > MAX_PROTECTED_PATTERNS {
            problems.add(
                "merge.dependency_paths",
                format!(
                    "lists {} patterns; the limit is {MAX_PROTECTED_PATTERNS}",
                    listed.len()
                ),
            );
        }
        let mut dependency_paths = Vec::new();
        for (index, pattern) in listed.into_iter().enumerate() {
            match pattern_problem(&pattern) {
                Some(problem) => problems.add(
                    format!("merge.dependency_paths[{index}]"),
                    format!("{pattern:?} {problem}"),
                ),
                None if dependency_paths.contains(&pattern) => {}
                None => dependency_paths.push(pattern),
            }
        }

        MergeConfig {
            mode,
            max_changed_lines,
            max_changed_files,
            max_binary_bytes,
            protected_paths,
            test_removal_limit,
            require_ci,
            ci_timeout,
            auto_revert: self.auto_revert.unwrap_or(defaults.auto_revert),
            dependencies,
            dependency_paths,
        }
    }
}

// ---------------------------------------------------------------------------
// Credentials.
// ---------------------------------------------------------------------------

/// Token formats that are recognizable by their prefix: the prefix, how many
/// token characters must follow it, and what to call it.
const TOKEN_PREFIXES: [(&str, usize, &str); 13] = [
    ("sk-", 20, "an API secret key"),
    ("ghp_", 30, "a GitHub token"),
    ("gho_", 30, "a GitHub token"),
    ("ghu_", 30, "a GitHub token"),
    ("ghs_", 30, "a GitHub token"),
    ("ghr_", 30, "a GitHub token"),
    ("github_pat_", 30, "a GitHub token"),
    ("glpat-", 20, "a GitLab token"),
    ("xoxb-", 20, "a Slack token"),
    ("xoxp-", 20, "a Slack token"),
    ("xoxa-", 20, "a Slack token"),
    ("AKIA", 16, "an AWS access key"),
    ("AIza", 30, "a Google API key"),
];

/// Says what kind of credential `value` seems to contain, if any.
fn looks_like_secret(value: &str) -> Option<&'static str> {
    if value.contains("-----BEGIN") && value.contains("PRIVATE KEY-----") {
        return Some("a private key");
    }
    let token_character =
        |character: char| character.is_ascii_alphanumeric() || matches!(character, '_' | '-');
    TOKEN_PREFIXES.iter().find_map(|(prefix, tail, what)| {
        value.match_indices(prefix).find_map(|(position, _)| {
            // `task-runner` contains `sk-` but does not start a token there.
            let starts_a_token = !value[..position]
                .chars()
                .next_back()
                .is_some_and(|previous| previous.is_ascii_alphanumeric());
            let following = value[position + prefix.len()..]
                .chars()
                .take_while(|character| token_character(*character))
                .count();
            (starts_a_token && following >= *tail).then_some(*what)
        })
    })
}

/// Walks every string in the document. `path` is the key of `value`.
fn find_secrets(value: &toml::Value, path: &mut String, problems: &mut Problems) {
    match value {
        toml::Value::String(text) => {
            if let Some(what) = looks_like_secret(text) {
                problems.add(
                    path.clone(),
                    format!(
                        "looks like {what}; a configuration file names the environment \
                         variable that holds a secret, never the secret itself"
                    ),
                );
            }
        }
        toml::Value::Array(items) => {
            for (index, item) in items.iter().enumerate() {
                let length = path.len();
                path.push_str(&format!("[{index}]"));
                find_secrets(item, path, problems);
                path.truncate(length);
            }
        }
        toml::Value::Table(table) => {
            for (key, item) in table {
                let length = path.len();
                if !path.is_empty() {
                    path.push('.');
                }
                path.push_str(key);
                find_secrets(item, path, problems);
                path.truncate(length);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::budget::Scope;

    const MINIMAL: &str = "version = 1\n[campaign]\nname = \"demo\"\n";

    fn parse(text: &str) -> Config {
        Config::from_toml_str(text).unwrap_or_else(|error| panic!("rejected:\n{error}"))
    }

    #[test]
    fn the_journal_is_mirrored_only_when_the_file_asks_for_it() {
        let mirror = |extra: &str| {
            Config::from_toml_str(&format!("{MINIMAL}{extra}"))
                .unwrap()
                .ledger
                .mirror_branch
        };
        assert_eq!(mirror(""), None);
        assert_eq!(mirror("[ledger]\nmirror = \"none\"\n"), None);
        assert_eq!(
            mirror("[ledger]\nmirror = \"branch\"\n").as_deref(),
            Some("treadmill/ledger")
        );
        assert_eq!(
            mirror("[ledger]\nmirror = \"branch\"\nmirror_branch = \"treadmill/journal-2\"\n")
                .as_deref(),
            Some("treadmill/journal-2")
        );
        // A name alone switches nothing on, and is looked at all the same.
        assert_eq!(
            mirror("[ledger]\nmirror_branch = \"treadmill/journal\"\n"),
            None
        );
        assert_problem(
            "[ledger]\nmirror_branch = \"main\"\n",
            "ledger.mirror_branch",
            "under treadmill/",
        );
        assert_problem(
            "[ledger]\nmirror = \"tag\"\n",
            "ledger.mirror",
            "\"none\" or \"branch\"",
        );
        // The draft's `segment_max` is not a key yet.
        let unknown = Config::from_toml_str(&format!(
            "{MINIMAL}[ledger]\nmirror = \"branch\"\nsegment_max = \"16MiB\"\n"
        ));
        assert!(
            matches!(&unknown, Err(ConfigError::Syntax(text)) if text.contains("segment_max")),
            "{unknown:?}"
        );
    }

    #[test]
    fn a_mirror_branch_is_the_engines_and_no_iterations() {
        for good in [
            "treadmill/ledger",
            "treadmill/journal-2",
            "treadmill/mirror/demo",
            "treadmill/index",
            "treadmill/reverts",
        ] {
            assert!(is_valid_mirror_branch(good), "{good:?}");
        }
        for bad in [
            "",
            "ledger",
            "main",
            "treadmill/",
            "treadmill//ledger",
            "treadmill/i000007",
            "treadmill/i7-notes",
            "treadmill/revert-i000007",
            "treadmill/led ger",
            "treadmill/ledger.lock",
            "treadmill/.ledger",
            "treadmill/a..b",
            "treadmill/ledger~1",
            "other/treadmill/ledger",
        ] {
            assert!(!is_valid_mirror_branch(bad), "{bad:?}");
        }
        assert!(!is_valid_mirror_branch(&format!(
            "treadmill/{}",
            "a".repeat(101)
        )));
    }

    /// The problems of a configuration made of the minimal one plus `extra`.
    fn problems_of(extra: &str) -> Vec<Problem> {
        match Config::from_toml_str(&format!("{MINIMAL}{extra}")) {
            Err(ConfigError::Invalid(problems)) => problems,
            other => panic!("expected problems, got {other:?}"),
        }
    }

    /// Asserts that `extra` yields exactly one problem, about `key`, whose
    /// message contains `needle`.
    fn assert_problem(extra: &str, key: &str, needle: &str) {
        let problems = problems_of(extra);
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert_eq!(problems[0].key, key, "{problems:?}");
        assert!(
            problems[0].message.contains(needle),
            "{:?} does not mention {needle:?}",
            problems[0].message
        );
    }

    #[test]
    fn the_smallest_file_gets_every_default() {
        let config = parse(MINIMAL);
        assert_eq!(
            config.campaign,
            CampaignConfig {
                name: "demo".into(),
                mission_file: ".treadmill/MISSION.md".into(),
                base_branch: "main".into(),
            }
        );
        assert_eq!(config.policy, Policy::default());
        assert_eq!(config.no_progress, NoProgressPolicy::default());
        assert!(config.gates.is_empty());
        assert_eq!(config.sandbox, SandboxConfig::default());
        assert!(config.executors.is_empty());
        assert_eq!(config.phases, None);
        assert_eq!(config.max_agent_attempts, DEFAULT_AGENT_ATTEMPTS);
        assert_eq!(config.selection, SelectionPolicy::default());
        assert_eq!(config.learnings_max_bytes, 16 * 1024);
        assert_eq!(config.forge, ForgeConfig::Local);
        assert_eq!(config.merge, MergeConfig::default());
    }

    #[test]
    fn a_full_file_is_read_as_written() {
        let config = parse(
            r#"
            version = 1

            [campaign]
            name = "trpg-engine"
            mission_file = "docs/MISSION.md"
            base_branch = "trunk"

            [budget.iteration]
            wall_clock = "2h"
            cost_usd = 5.0
            tokens = 2_000_000
            agent_runs = 12

            [budget.phase.build]
            wall_clock = "1h30m"
            agent_runs = 8

            [budget.daily]
            cost_usd = 30
            iterations = 40

            [budget.total]
            cost_usd = 0.000001

            [loop]
            max_phase_attempts = 4
            breaker_threshold = 5
            backoff_initial = "30s"
            backoff_max = "20m"

            [loop.no_progress]
            unchanged_tree = 3
            same_failure = 4
            oscillation = false

            [[gate]]
            name = "build"
            run = "cargo build --all-targets"

            [[gate]]
            name = "test_all"
            run = "cargo test --workspace"
            stage = "experiment"
            required = false
            timeout = "20m"
            idle_timeout = "5m"
            retries = 2
            parallel = true
            max_output = "16MiB"

            [sandbox]
            kind = "none"
            env_allow = ["CARGO_HOME", "RUSTUP_HOME", "CARGO_HOME"]
            "#,
        );

        assert_eq!(config.campaign.name, "trpg-engine");
        assert_eq!(config.campaign.mission_file, "docs/MISSION.md");
        assert_eq!(config.campaign.base_branch, "trunk");

        let budget = &config.policy.budget;
        assert_eq!(
            *budget.limits(Scope::Iteration),
            Limits {
                wall_clock_ms: Some(2 * 60 * 60 * 1000),
                tokens: Some(2_000_000),
                cost_micros: Some(5_000_000),
                agent_runs: Some(12),
                iterations: None,
            }
        );
        assert_eq!(
            *budget.limits(Scope::Phase(Phase::Build)),
            Limits {
                wall_clock_ms: Some(90 * 60 * 1000),
                agent_runs: Some(8),
                ..Limits::NONE
            }
        );
        assert!(budget.limits(Scope::Phase(Phase::Plan)).is_unlimited());
        assert_eq!(
            *budget.limits(Scope::Daily),
            Limits {
                cost_micros: Some(30_000_000),
                iterations: Some(40),
                ..Limits::NONE
            }
        );
        assert_eq!(budget.limits(Scope::Total).cost_micros, Some(1));

        assert_eq!(config.policy.max_phase_attempts, 4);
        assert_eq!(config.policy.breaker_threshold, 5);
        assert_eq!(
            config.policy.backoff,
            Backoff {
                initial: Duration::from_secs(30),
                max: Duration::from_secs(20 * 60),
            }
        );
        assert_eq!(
            config.no_progress,
            NoProgressPolicy {
                unchanged_tree: 3,
                same_failure: 4,
                oscillation: false,
            }
        );

        assert_eq!(
            config.gates,
            vec![
                GateConfig {
                    name: "build".into(),
                    run: "cargo build --all-targets".into(),
                    stage: Stage::Build,
                    required: true,
                    timeout: Duration::from_secs(600),
                    idle_timeout: None,
                    retries: 0,
                    parallel: false,
                    max_output: 256 * 1024 * 1024,
                },
                GateConfig {
                    name: "test_all".into(),
                    run: "cargo test --workspace".into(),
                    stage: Stage::Experiment,
                    required: false,
                    timeout: Duration::from_secs(1200),
                    idle_timeout: Some(Duration::from_secs(300)),
                    retries: 2,
                    parallel: true,
                    max_output: 16 * 1024 * 1024,
                },
            ]
        );
        assert_eq!(
            config
                .gates_for(Stage::Build)
                .map(|gate| gate.name.as_str())
                .collect::<Vec<_>>(),
            ["build"]
        );
        // Listed twice, kept once.
        assert_eq!(config.sandbox.env_allow, ["CARGO_HOME", "RUSTUP_HOME"]);
    }

    #[test]
    fn text_that_is_not_toml_is_a_syntax_error_with_a_position() {
        let error = Config::from_toml_str("version = 1\n[campaign\nname = \"x\"").unwrap_err();
        let ConfigError::Syntax(message) = error else {
            panic!("expected a syntax error");
        };
        assert!(message.contains("line 2"), "{message}");
    }

    #[test]
    fn unknown_keys_are_errors_at_every_level() {
        for text in [
            "colour = \"red\"\n",
            "[campaign]\nname = \"demo\"\nnmae = \"typo\"\n",
            "[budget]\nweekly = {}\n",
            "[budget.daily]\ncost = 3\n",
            "[loop]\nbreaker = 3\n",
            "[loop.no_progress]\nflip_flop = true\n",
            "[[gate]]\nname = \"a\"\nrun = \"true\"\ncommand = \"true\"\n",
            "[sandbox]\nnet = \"deny\"\n",
            "[merge]\nmethod = \"squash\"\n",
            "[forge]\ncontrol_label = \"stop\"\n",
            "[[experiment]]\nname = \"play\"\nrun = \"true\"\nseed = \"trial\"\n",
            "[[metric]]\nname = \"play.rate\"\ndirection = \"up\"\nweight = 2\n",
            // Sections that later milestones add are unknown until then.
            "[notify]\nwebhook_env = \"X\"\n",
        ] {
            let text = if text.starts_with("[campaign]") {
                format!("version = 1\n{text}")
            } else {
                format!("{MINIMAL}{text}")
            };
            let error = Config::from_toml_str(&text).unwrap_err();
            let ConfigError::Syntax(message) = &error else {
                panic!("{text:?} gave {error:?}");
            };
            assert!(message.contains("unknown field"), "{message}");
        }
    }

    #[test]
    fn values_of_the_wrong_type_are_errors() {
        for extra in [
            "[budget.daily]\nwall_clock = 3600\n",
            "[budget.daily]\ntokens = \"many\"\n",
            "[budget.daily]\ncost_usd = \"5\"\n",
            "[[gate]]\nname = \"a\"\nrun = \"true\"\nstage = \"deploy\"\n",
            "[[gate]]\nname = \"a\"\nrun = [\"true\"]\n",
            "[loop.no_progress]\noscillation = 1\n",
        ] {
            let error = Config::from_toml_str(&format!("{MINIMAL}{extra}")).unwrap_err();
            assert!(
                matches!(error, ConfigError::Syntax(_)),
                "{extra:?}: {error:?}"
            );
        }
    }

    #[test]
    fn the_version_and_the_campaign_are_required() {
        let error = Config::from_toml_str("").unwrap_err();
        let ConfigError::Invalid(problems) = error else {
            panic!("expected problems");
        };
        let keys: Vec<&str> = problems
            .iter()
            .map(|problem| problem.key.as_str())
            .collect();
        assert_eq!(keys, ["version", "campaign"]);

        let error = Config::from_toml_str("version = 2\n[campaign]\n").unwrap_err();
        let ConfigError::Invalid(problems) = error else {
            panic!("expected problems");
        };
        assert_eq!(problems.len(), 2);
        assert!(problems[0].message.contains("version 2 is not supported"));
        assert_eq!(problems[1].key, "campaign.name");
    }

    #[test]
    fn campaign_values_are_checked() {
        for name in ["", "Demo", "-demo", "de mo", "démo", &"a".repeat(64)] {
            let text = format!("version = 1\n[campaign]\nname = {name:?}\n");
            let result = Config::from_toml_str(&text);
            assert!(
                matches!(&result, Err(ConfigError::Invalid(problems)) if problems[0].key == "campaign.name"),
                "{name:?}: {result:?}"
            );
        }
        assert!(is_valid_campaign_name("a"));
        assert!(is_valid_campaign_name(&"a".repeat(63)));
        assert!(is_valid_campaign_name("trpg-engine-2"));
        assert!(!is_valid_campaign_name("with_underscore"));
        assert!(!is_valid_campaign_name(""));

        for file in ["/etc/passwd", "../outside.md", "a/../../b", ""] {
            let text =
                format!("version = 1\n[campaign]\nname = \"demo\"\nmission_file = {file:?}\n");
            let result = Config::from_toml_str(&text);
            assert!(
                matches!(&result, Err(ConfigError::Invalid(problems)) if problems[0].key == "campaign.mission_file"),
                "{file:?}: {result:?}"
            );
        }
        for branch in ["", "-rf", "has space", "tab\there"] {
            let text =
                format!("version = 1\n[campaign]\nname = \"demo\"\nbase_branch = {branch:?}\n");
            let result = Config::from_toml_str(&text);
            assert!(
                matches!(&result, Err(ConfigError::Invalid(problems)) if problems[0].key == "campaign.base_branch"),
                "{branch:?}: {result:?}"
            );
        }
    }

    #[test]
    fn a_limit_of_zero_is_refused_instead_of_meaning_no_limit() {
        assert_problem(
            "[budget.daily]\ntokens = 0\n",
            "budget.daily.tokens",
            "leave the key out",
        );
        assert_problem(
            "[budget.daily]\ncost_usd = 0.0\n",
            "budget.daily.cost_usd",
            "leave the key out",
        );
        assert_problem(
            "[budget.total]\ncost_usd = 0\n",
            "budget.total.cost_usd",
            "leave the key out",
        );
        assert_problem(
            "[budget.iteration]\nagent_runs = -1\n",
            "budget.iteration.agent_runs",
            "greater than 0",
        );
        assert_problem(
            "[budget.iteration]\nwall_clock = \"0s\"\n",
            "budget.iteration.wall_clock",
            "longer than zero",
        );
    }

    #[test]
    fn money_is_checked_and_converted_exactly() {
        let cost = |text: &str| {
            parse(&format!("{MINIMAL}[budget.total]\ncost_usd = {text}\n"))
                .policy
                .budget
                .total
                .cost_micros
        };
        assert_eq!(cost("5"), Some(5_000_000));
        assert_eq!(cost("0.1"), Some(100_000));
        assert_eq!(cost("12.345678"), Some(12_345_678));
        assert_eq!(cost("1e3"), Some(1_000_000_000));

        assert_problem(
            "[budget.total]\ncost_usd = -2.5\n",
            "budget.total.cost_usd",
            "negative",
        );
        assert_problem(
            "[budget.total]\ncost_usd = inf\n",
            "budget.total.cost_usd",
            "finite",
        );
        assert_problem(
            "[budget.total]\ncost_usd = nan\n",
            "budget.total.cost_usd",
            "finite",
        );
        assert_problem(
            "[budget.total]\ncost_usd = 1e30\n",
            "budget.total.cost_usd",
            "too large",
        );
        assert_problem(
            "[budget.total]\ncost_usd = 0.0000001\n",
            "budget.total.cost_usd",
            "millionth",
        );
    }

    #[test]
    fn only_the_wide_budgets_count_iterations() {
        assert_problem(
            "[budget.iteration]\niterations = 3\n",
            "budget.iteration.iterations",
            "only budget.daily and budget.total",
        );
        assert_problem(
            "[budget.phase.plan]\niterations = 3\n",
            "budget.phase.plan.iterations",
            "only budget.daily and budget.total",
        );
        assert_problem(
            "[budget.phase.deploy]\nagent_runs = 3\n",
            "budget.phase.deploy",
            "is not a phase",
        );
    }

    #[test]
    fn durations_need_a_unit_and_may_have_several_parts() {
        let seconds = |text: &str| parse_duration(text).unwrap().as_secs();
        assert_eq!(parse_duration("500ms").unwrap(), Duration::from_millis(500));
        assert_eq!(seconds("45s"), 45);
        assert_eq!(seconds("90m"), 5400);
        assert_eq!(seconds("2h"), 7200);
        assert_eq!(seconds("1d"), 86_400);
        assert_eq!(seconds("1h30m"), 5400);
        assert_eq!(seconds(" 1h 30m 15s "), 5415);
        assert_eq!(seconds("0s"), 0);

        for (text, needle) in [
            ("", "empty"),
            ("10", "no unit"),
            ("1h30", "no unit"),
            ("5 minutes", "no unit"),
            ("5minutes", "not a unit"),
            ("5M", "not a unit"),
            ("h", "not a duration"),
            ("-5m", "not a duration"),
            ("1.5h", "fraction"),
            ("99999999999999999999s", "not a duration"),
            ("18446744073709551615d", "too long"),
        ] {
            let message = parse_duration(text).unwrap_err();
            assert!(message.contains(needle), "{text:?}: {message}");
        }
    }

    #[test]
    fn sizes_need_a_unit() {
        assert_eq!(parse_size("512B"), Ok(512));
        assert_eq!(parse_size("4K"), Ok(4096));
        assert_eq!(parse_size("16MiB"), Ok(16 << 20));
        assert_eq!(parse_size("8G"), Ok(8 << 30));
        assert_eq!(parse_size("2GiB"), Ok(2 << 30));
        assert_eq!(parse_size("500KB"), Ok(500_000));
        assert_eq!(parse_size("3MB"), Ok(3_000_000));
        assert_eq!(parse_size("1GB"), Ok(1_000_000_000));
        assert_eq!(parse_size(" 16 MiB "), Ok(16 << 20));
        for (text, needle) in [
            ("1024", "no unit"),
            ("16mb", "not a unit"),
            ("MiB", "not a size"),
            ("1.5G", "not a unit"),
            ("99999999999G", "too large"),
        ] {
            let message = parse_size(text).unwrap_err();
            assert!(message.contains(needle), "{text:?}: {message}");
        }
    }

    #[test]
    fn for_how_many_iterations_run_files_are_kept_can_be_set() {
        assert_eq!(parse(MINIMAL).run_files_kept, 500);
        let config = parse(&format!("{MINIMAL}[loop]\nrun_files_kept = 0\n"));
        assert_eq!(config.run_files_kept, 0);
        let config = parse(&format!("{MINIMAL}[loop]\nrun_files_kept = 16\n"));
        assert_eq!(config.run_files_kept, 16);
        for wrong in ["-1", "1", "15"] {
            assert_problem(
                &format!("[loop]\nrun_files_kept = {wrong}\n"),
                "loop.run_files_kept",
                "must be 0 (keep all) or a whole number from 16 up",
            );
        }
    }

    #[test]
    fn how_much_of_the_lessons_is_passed_on_can_be_set() {
        let config = parse(&format!("{MINIMAL}[loop]\nlearnings_max_bytes = 0\n"));
        assert_eq!(config.learnings_max_bytes, 0);
        let config = parse(&format!("{MINIMAL}[loop]\nlearnings_max_bytes = 262144\n"));
        assert_eq!(config.learnings_max_bytes, 262_144);
        for wrong in ["-1", "262145"] {
            assert_problem(
                &format!("[loop]\nlearnings_max_bytes = {wrong}\n"),
                "loop.learnings_max_bytes",
                "must be a whole number from 0 to 262144",
            );
        }
    }

    #[test]
    fn a_surface_is_read_with_the_configuration_and_counted() {
        let text = format!("{MINIMAL}[[experiment]]\nname = \"play\"\nrun = \"x\"\ntrials = 2\n");
        let table = "[[capability]]\nid = \"dice\"\nscenarios = [\"plain\", \"lucky\"]\n";
        let config = Config::from_files(&text, Some(table)).unwrap();
        // Nobody asked for the metric, and it is written down all the same.
        assert_eq!(config.metrics.len(), 1);
        assert_eq!(config.metrics[0].name, SURFACE_PASSING);
        assert!(!config.metrics[0].decides());
        assert_eq!(config.measured_experiments().len(), 1);

        let some = BTreeMap::from([("dice.plain".to_owned(), 1.0)]);
        let mut trials = [Trials {
            experiment: "play",
            values: vec![Some(&some), Some(&some)],
            gave_nothing: None,
        }];
        let measured = config.summarize(&trials);
        assert_eq!(measured.metrics[0].value, Some(1.0));
        assert_eq!(measured.surface.unwrap().passing(), 1);
        trials[0].gave_nothing = Some((2, "it fell over"));
        let measured = config.summarize(&trials);
        assert_eq!(measured.metrics[0].value, None);
        assert!(
            measured.metrics[0]
                .note
                .as_ref()
                .unwrap()
                .contains("fell over")
        );
        assert_eq!(measured.surface, None);

        // What was measured with one table is no measurement for another.
        let more = table.replace("\"lucky\"", "\"lucky\", \"cursed\"");
        let other = Config::from_files(&text, Some(&more)).unwrap();
        assert_ne!(
            other.measurement_fingerprint(),
            config.measurement_fingerprint()
        );
        let plain = Config::from_toml_str(&text).unwrap();
        assert_eq!(
            plain.measurement_fingerprint(),
            measurement_fingerprint(&plain.experiments, &plain.metrics)
        );
    }

    #[test]
    fn a_campaign_can_hold_on_to_its_surface() {
        let with = |metric: &str| {
            format!("{MINIMAL}[[experiment]]\nname = \"play\"\nrun = \"x\"\n[[metric]]\n{metric}\n")
        };
        let table = "[[capability]]\nid = \"dice\"\nscenarios = [\"plain\"]\n";
        let ratchet = with("name = \"surface.passing\"\ndirection = \"up\"\nratchet = true");
        let config = Config::from_files(&ratchet, Some(table)).unwrap();
        assert_eq!(config.metrics.len(), 1);
        assert!(config.metrics[0].ratchet);

        let said = |text: &str, table: Option<&str>| {
            Config::from_files(text, table).unwrap_err().to_string()
        };
        assert!(said(&ratchet, None).contains("there is no such file"));
        assert!(
            said(
                &with("name = \"surface.share\"\ndirection = \"up\""),
                Some(table)
            )
            .contains("not something the engine counts")
        );
        assert!(
            said(
                &with("name = \"surface.passing\"\ndirection = \"down\""),
                Some(table)
            )
            .contains("must be \"up\"")
        );
        assert!(
            said(
                &ratchet,
                Some("[[capability]]\nid = \"a\"\nscenarios = []\n")
            )
            .contains(".treadmill/surface.toml: capability[0].scenarios: must name")
        );
        assert!(said(&ratchet, Some("nonsense")).contains(".treadmill/surface.toml"));
    }

    #[test]
    fn the_choice_of_work_can_be_tuned_and_switched_off() {
        let config = parse(&format!(
            "{MINIMAL}[loop]\nitem_max_attempts = 5\nkind_max_streak = 0\nstall_after = 25\n\
             streak_kinds = [\"test\", \"docs\"]\n"
        ));
        assert_eq!(
            config.selection,
            SelectionPolicy {
                item_max_attempts: 5,
                kind_max_streak: 0,
                streak_kinds: vec![WorkKind::Test, WorkKind::Docs],
                stall_after: 25,
            }
        );
        assert!(
            parse(&format!("{MINIMAL}[loop]\nstreak_kinds = []\n"))
                .selection
                .streak_kinds
                .is_empty()
        );
        assert_problem(
            "[loop]\nitem_max_attempts = -1\n",
            "loop.item_max_attempts",
            "whole number",
        );
        assert_problem(
            "[loop]\nkind_max_streak = -1\n",
            "loop.kind_max_streak",
            "whole number",
        );
        assert_problem(
            "[loop]\nstall_after = -1\n",
            "loop.stall_after",
            "whole number",
        );
        assert_problem(
            "[loop]\nstreak_kinds = [\"docs\", \"poetry\"]\n",
            "loop.streak_kinds[1]",
            "not a kind of work",
        );
        assert_problem(
            "[loop]\nstreak_kinds = [\"docs\", \"docs\"]\n",
            "loop.streak_kinds[1]",
            "twice",
        );
    }

    #[test]
    fn loop_values_are_checked() {
        assert_problem(
            "[loop]\nmax_phase_attempts = 0\n",
            "loop.max_phase_attempts",
            "at least 1",
        );
        assert_eq!(parse(MINIMAL).policy.lanes, 1);
        assert_eq!(
            parse(&format!("{MINIMAL}[loop]\nlanes = 4\n")).policy.lanes,
            4
        );
        for wrong in [-1, 0, 17] {
            assert_problem(
                &format!("[loop]\nlanes = {wrong}\n"),
                "loop.lanes",
                "between 1 and 16",
            );
        }
        assert_problem(
            "[loop]\nbreaker_threshold = -3\n",
            "loop.breaker_threshold",
            "whole number",
        );
        assert_problem(
            "[loop]\nbackoff_initial = \"2h\"\nbackoff_max = \"1h\"\n",
            "loop.backoff_max",
            "must not be shorter",
        );
        assert_problem(
            "[loop]\nbackoff_initial = \"60\"\n",
            "loop.backoff_initial",
            "no unit",
        );
        assert_problem(
            "[loop.no_progress]\nsame_failure = 99999999999\n",
            "loop.no_progress.same_failure",
            "whole number",
        );

        // Zero has a meaning for these: the breaker, the pause or the rule
        // is switched off.
        let config = parse(&format!(
            "{MINIMAL}[loop]\nbreaker_threshold = 0\nbackoff_initial = \"0s\"\n\
             [loop.no_progress]\nunchanged_tree = 0\nsame_failure = 0\n"
        ));
        assert_eq!(config.policy.breaker_threshold, 0);
        assert!(config.policy.backoff.is_disabled());
        assert_eq!(config.no_progress.unchanged_tree, 0);
        assert_eq!(config.no_progress.same_failure, 0);
    }

    #[test]
    fn experiments_and_metrics_are_read_with_their_defaults() {
        let config = parse(&format!(
            "{MINIMAL}\
             [[experiment]]\nname = \"play\"\nrun = \".treadmill/oracle/play.sh\"\n\
             timeout = \"30m\"\ntrials = 8\nmetrics_file = \"out/numbers.json\"\n\
             max_output = \"1MiB\"\n\
             [[experiment]]\nname = \"bench\"\nrun = \"make bench\"\n\
             [[metric]]\nname = \"play.completion_rate\"\ndirection = \"up\"\n\
             aggregate = \"median\"\nratchet = true\ntolerance = 0.02\nat_least = 0.5\n\
             at_most = 1\n\
             [[metric]]\nname = \"bench.p95.ms\"\ndirection = \"down\"\n"
        ));
        assert_eq!(
            config.experiments,
            [
                ExperimentConfig {
                    name: "play".into(),
                    run: ".treadmill/oracle/play.sh".into(),
                    timeout: Duration::from_secs(30 * 60),
                    trials: 8,
                    metrics_file: "out/numbers.json".into(),
                    max_output: 1024 * 1024,
                },
                ExperimentConfig {
                    name: "bench".into(),
                    run: "make bench".into(),
                    timeout: Duration::from_secs(10 * 60),
                    trials: 1,
                    metrics_file: "metrics.json".into(),
                    max_output: 256 * 1024 * 1024,
                },
            ]
        );
        assert_eq!(
            config.metrics,
            [
                MetricConfig {
                    name: "play.completion_rate".into(),
                    direction: Direction::Up,
                    aggregate: Aggregate::Median,
                    ratchet: true,
                    tolerance: 0.02,
                    at_least: Some(0.5),
                    at_most: Some(1.0),
                },
                MetricConfig {
                    name: "bench.p95.ms".into(),
                    direction: Direction::Down,
                    aggregate: Aggregate::Mean,
                    ratchet: false,
                    tolerance: 0.0,
                    at_least: None,
                    at_most: None,
                },
            ]
        );
        assert_eq!(config.metrics[1].experiment(), "bench");
        assert_eq!(config.metrics[1].key(), "p95.ms");
        // A file without them measures nothing.
        let plain = parse(MINIMAL);
        assert!(plain.experiments.is_empty() && plain.metrics.is_empty());
    }

    #[test]
    fn experiments_and_metrics_are_checked_one_by_one_and_against_each_other() {
        const PLAY: &str = "[[experiment]]\nname = \"play\"\nrun = \"./play\"\n";
        assert_problem(
            "[[experiment]]\nrun = \"./play\"\n",
            "experiment[0].name",
            "required",
        );
        assert_problem(
            "[[experiment]]\nname = \"play\"\n",
            "experiment[0].run",
            "required",
        );
        assert_problem(
            "[[experiment]]\nname = \"Play.Through\"\nrun = \"./play\"\n",
            "experiment[0].name",
            "not a valid name",
        );
        assert_problem(
            "[[experiment]]\nname = \"gate\"\nrun = \"./play\"\n",
            "experiment[0].name",
            "kept for numbers the engine collects",
        );
        assert_problem(
            &format!("{PLAY}{PLAY}"),
            "experiment[1].name",
            "already an experiment named",
        );
        for trials in ["0", "101", "-1"] {
            assert_problem(
                &format!("{PLAY}trials = {trials}\n"),
                "experiment[0].trials",
                "",
            );
        }
        assert_problem(
            &format!("{PLAY}timeout = \"0s\"\n"),
            "experiment[0].timeout",
            "longer than zero",
        );
        for file in ["", "/tmp/metrics.json", "../metrics.json", "a//b", "./m"] {
            assert_problem(
                &format!("{PLAY}metrics_file = {file:?}\n"),
                "experiment[0].metrics_file",
                "below the directory the engine makes",
            );
        }
        assert_problem(
            &format!("{PLAY}max_output = \"0B\"\n"),
            "experiment[0].max_output",
            "greater than 0",
        );

        let metric = |keys: &str| format!("{PLAY}[[metric]]\n{keys}");
        assert_problem(
            &metric("direction = \"up\"\n"),
            "metric[0].name",
            "required",
        );
        assert_problem(
            &metric("name = \"play.rate\"\n"),
            "metric[0].direction",
            "required",
        );
        assert_problem(
            &metric("name = \"play.rate\"\ndirection = \"sideways\"\n"),
            "metric[0].direction",
            "not a direction",
        );
        for name in ["rate", "play.", "play.a b", ".rate"] {
            assert_problem(
                &metric(&format!("name = {name:?}\ndirection = \"up\"\n")),
                "metric[0].name",
                "not the name of a metric",
            );
        }
        assert_problem(
            &metric("name = \"bench.ms\"\ndirection = \"down\"\n"),
            "metric[0].name",
            "no experiment of that name",
        );
        assert_problem(
            &metric("name = \"play.rate\"\ndirection = \"up\"\naggregate = \"mode\"\n"),
            "metric[0].aggregate",
            "not a way to put trials together",
        );
        assert_problem(
            &metric("name = \"play.rate\"\ndirection = \"up\"\nratchet = true\ntolerance = -0.1\n"),
            "metric[0].tolerance",
            "must not be negative",
        );
        assert_problem(
            &metric("name = \"play.rate\"\ndirection = \"up\"\ntolerance = 0.1\n"),
            "metric[0].tolerance",
            "no effect without",
        );
        assert_problem(
            &metric("name = \"play.rate\"\ndirection = \"up\"\nat_least = inf\n"),
            "metric[0].at_least",
            "finite",
        );
        assert_problem(
            &metric("name = \"play.rate\"\ndirection = \"up\"\nat_least = 2\nat_most = 1\n"),
            "metric[0].at_least",
            "greater than at_most",
        );
        assert_problem(
            &metric(
                "name = \"play.rate\"\ndirection = \"up\"\n\
                 [[metric]]\nname = \"play.rate\"\ndirection = \"down\"\n",
            ),
            "metric[1].name",
            "already a metric named",
        );

        let many = "[[experiment]]\nname = \"e\"\nrun = \"true\"\n".repeat(MAX_EXPERIMENTS + 1);
        assert!(
            problems_of(&many)
                .iter()
                .any(|problem| problem.key == "experiment"
                    && problem.message.contains("the limit is 20"))
        );
        // A key the format does not have is a mistake, not an option: the
        // draft of the format had `parallel` and `seed`.
        assert!(matches!(
            Config::from_toml_str(&format!("{MINIMAL}{PLAY}parallel = 4\n")),
            Err(ConfigError::Syntax(message)) if message.contains("parallel")
        ));
    }

    #[test]
    fn gates_are_checked_one_by_one_and_against_each_other() {
        assert_problem("[[gate]]\nrun = \"true\"\n", "gate[0].name", "required");
        assert_problem("[[gate]]\nname = \"a\"\n", "gate[0].run", "required");
        assert_problem(
            "[[gate]]\nname = \"a\"\nrun = \"  \"\n",
            "gate[0].run",
            "required",
        );
        assert_problem(
            "[[gate]]\nname = \"Unit Tests\"\nrun = \"true\"\n",
            "gate[0].name",
            "not a valid name",
        );
        assert_problem(
            "[[gate]]\nname = \"../escape\"\nrun = \"true\"\n",
            "gate[0].name",
            "not a valid name",
        );
        assert_problem(
            "[[gate]]\nname = \"a\"\nrun = \"true\"\ntimeout = \"0m\"\n",
            "gate[0].timeout",
            "longer than zero",
        );
        assert_problem(
            "[[gate]]\nname = \"a\"\nrun = \"true\"\nidle_timeout = \"soon\"\n",
            "gate[0].idle_timeout",
            "not a duration",
        );
        assert_problem(
            "[[gate]]\nname = \"a\"\nrun = \"true\"\nretries = 6\n",
            "gate[0].retries",
            "at most 5",
        );
        assert_problem(
            "[[gate]]\nname = \"a\"\nrun = \"true\"\nmax_output = \"0B\"\n",
            "gate[0].max_output",
            "greater than 0",
        );
        assert_problem(
            "[[gate]]\nname = \"a\"\nrun = \"true\"\nmax_output = \"lots\"\n",
            "gate[0].max_output",
            "not a size",
        );
        assert_problem(
            "[[gate]]\nname = \"a\"\nrun = \"true\"\n[[gate]]\nname = \"a\"\nrun = \"false\"\n",
            "gate[1].name",
            "already a gate named",
        );
        assert!(is_valid_gate_name("unit_tests-2"));
        assert!(!is_valid_gate_name("_hidden"));
    }

    #[test]
    fn every_problem_is_reported_not_only_the_first() {
        let problems = problems_of(
            "[budget.daily]\ntokens = 0\n[loop]\nmax_phase_attempts = 0\n\
             [[gate]]\nname = \"a\"\nrun = \"\"\ntimeout = \"1\"\n",
        );
        let keys: Vec<&str> = problems
            .iter()
            .map(|problem| problem.key.as_str())
            .collect();
        assert_eq!(
            keys,
            [
                "budget.daily.tokens",
                "loop.max_phase_attempts",
                "gate[0].run",
                "gate[0].timeout"
            ]
        );
        let rendered = ConfigError::Invalid(problems).to_string();
        assert_eq!(rendered.lines().count(), 4);
        assert!(rendered.starts_with("budget.daily.tokens: "));
    }

    #[test]
    fn a_confinement_is_read_with_what_it_leaves_open() {
        let config =
            Config::from_toml_str(&format!("{MINIMAL}[sandbox]\nkind = \"bwrap\"\n")).unwrap();
        assert_eq!(config.sandbox.kind, SandboxKind::Bwrap);
        // Closed unless opened.
        assert_eq!(config.sandbox.network, SandboxNetwork::Deny);
        assert!(config.sandbox.read_only.is_empty());
        assert!(config.sandbox.writable.is_empty());

        let config = Config::from_toml_str(&format!(
            "{MINIMAL}[sandbox]\nkind = \"bwrap\"\nnetwork = \"host\"\n\
             read_only = [\"~/.cargo\", \"~/.rustup\", \"~/.cargo\"]\n\
             writable = [\"/var/cache/build\"]\n"
        ))
        .unwrap();
        assert_eq!(config.sandbox.network, SandboxNetwork::Host);
        assert_eq!(config.sandbox.read_only, ["~/.cargo", "~/.rustup"]);
        assert_eq!(config.sandbox.writable, ["/var/cache/build"]);
        assert_eq!(SandboxKind::Bwrap.as_str(), "bwrap");
        assert_eq!(SandboxKind::None.as_str(), "none");
        assert_eq!(SandboxNetwork::Deny.as_str(), "deny");
        assert_eq!(SandboxNetwork::Host.as_str(), "host");
    }

    #[test]
    fn a_confinement_can_leave_a_list_of_hosts_and_so_can_an_executor() {
        let confined = |keys: &str| {
            Config::from_toml_str(&format!("{MINIMAL}[sandbox]\nkind = \"bwrap\"\n{keys}"))
        };
        let config = confined(
            "network = \"allowlist\"\n\
             allow = [\"crates.io\", \"*.crates.io:443\", \"127.0.0.1:11434\", \"[::1]:8080\", \
             \"crates.io\"]\n",
        )
        .unwrap();
        assert_eq!(config.sandbox.network, SandboxNetwork::Allowlist);
        assert_eq!(
            config.sandbox.allow,
            [
                "crates.io",
                "*.crates.io:443",
                "127.0.0.1:11434",
                "[::1]:8080"
            ]
        );
        assert_eq!(SandboxNetwork::Allowlist.as_str(), "allowlist");
        assert!(confined("").unwrap().sandbox.allow.is_empty());

        for (keys, at, why) in [
            (
                "network = \"allowlist\"\n",
                "sandbox.network",
                "needs the hosts",
            ),
            (
                "network = \"allowlist\"\nallow = []\n",
                "sandbox.allow",
                "reaches nothing",
            ),
            (
                "allow = [\"crates.io\"]\n",
                "sandbox.allow",
                "only with network = \"allowlist\"",
            ),
            (
                "network = \"host\"\nallow = [\"crates.io\"]\n",
                "sandbox.allow",
                "only with network = \"allowlist\"",
            ),
        ] {
            let error = confined(keys).unwrap_err().to_string();
            assert!(error.contains(at) && error.contains(why), "{keys}: {error}");
        }
        for rule in [
            "",
            "*",
            "*.",
            "a b",
            "https://crates.io",
            "crates.io/x",
            "crates.io:0",
            "crates.io:x",
            "crates.io:70000",
            "*.*.io",
            "a*.io",
            ".io",
            "a..io",
            "-a.io",
            "u@crates.io",
            "[::1",
            "[::1]x",
        ] {
            let keys = format!("network = \"allowlist\"\nallow = [\"crates.io\", {rule:?}]\n");
            let error = confined(&keys).unwrap_err().to_string();
            assert!(
                error.contains("sandbox.allow[1]") && error.contains("is not a host"),
                "{rule:?}: {error}"
            );
        }
        // Nothing keeps a list where nothing is confined.
        let error = Config::from_toml_str(&format!(
            "{MINIMAL}[sandbox]\nnetwork = \"allowlist\"\nallow = [\"crates.io\"]\n"
        ))
        .unwrap_err()
        .to_string();
        assert!(error.contains("takes a confinement to enforce"), "{error}");

        // An executor has a list of its own, and the common one is not
        // added to it.
        let executor = "[executor.cloud]\nkind = \"command\"\nargv = [\"agent\"]\n";
        let config = confined(&format!(
            "network = \"allowlist\"\nallow = [\"crates.io\"]\n{executor}\
             network = \"allowlist\"\nallow = [\"api.example.com\"]\n"
        ))
        .unwrap();
        let own = &config.executors[0].sandbox;
        assert_eq!(own.network, Some(SandboxNetwork::Allowlist));
        assert_eq!(own.allow, ["api.example.com"]);
        assert!(!own.is_default());
        for (keys, at, why) in [
            (
                "network = \"allowlist\"\n",
                "executor.cloud.network",
                "needs the hosts",
            ),
            (
                "allow = [\"a.test\"]\n",
                "executor.cloud.allow",
                "only with network",
            ),
            (
                "network = \"allowlist\"\nallow = [\"a/b\"]\n",
                "executor.cloud.allow[0]",
                "is not a host",
            ),
            (
                "network = \"lan\"\n",
                "executor.cloud.network",
                "\"allowlist\" or \"host\"",
            ),
        ] {
            let error = confined(&format!("{executor}{keys}"))
                .unwrap_err()
                .to_string();
            assert!(error.contains(at) && error.contains(why), "{keys}: {error}");
        }
        let error = Config::from_toml_str(&format!(
            "{MINIMAL}{executor}network = \"allowlist\"\nallow = [\"a.test\"]\n"
        ))
        .unwrap_err()
        .to_string();
        assert!(error.contains("executor.cloud.allow"), "{error}");
    }

    #[test]
    fn a_confinement_can_bound_what_a_command_uses() {
        let bounded = |keys: &str| {
            Config::from_toml_str(&format!("{MINIMAL}[sandbox]\nkind = \"bwrap\"\n{keys}"))
        };
        let config = bounded("").unwrap();
        assert!(!config.sandbox.is_bounded());
        assert_eq!(config.sandbox.memory_max, None);
        assert_eq!(config.sandbox.cpu_percent, None);
        assert_eq!(config.sandbox.tasks_max, None);

        let config = bounded("memory_max = \"4G\"\ncpu_max = \"250%\"\ntasks_max = 512\n").unwrap();
        assert!(config.sandbox.is_bounded());
        assert_eq!(config.sandbox.memory_max, Some(4 << 30));
        assert_eq!(config.sandbox.cpu_percent, Some(250));
        assert_eq!(config.sandbox.tasks_max, Some(512));
        for key in ["memory_max = \"1G\"", "cpu_max = \"50 %\"", "tasks_max = 1"] {
            assert!(
                bounded(&format!("{key}\n")).unwrap().sandbox.is_bounded(),
                "{key}"
            );
        }

        for (keys, at, why) in [
            ("memory_max = \"4\"", "sandbox.memory_max", "has no unit"),
            (
                "memory_max = \"0G\"",
                "sandbox.memory_max",
                "greater than 0",
            ),
            (
                "cpu_max = \"2\"",
                "sandbox.cpu_max",
                "hundredths of one processor",
            ),
            (
                "cpu_max = \"1.5%\"",
                "sandbox.cpu_max",
                "hundredths of one processor",
            ),
            ("cpu_max = \"0%\"", "sandbox.cpu_max", "greater than 0"),
            (
                "cpu_max = \"100001%\"",
                "sandbox.cpu_max",
                "more than 100000%",
            ),
            ("tasks_max = 0", "sandbox.tasks_max", "greater than 0"),
            ("tasks_max = -3", "sandbox.tasks_max", "greater than 0"),
        ] {
            let error = bounded(&format!("{keys}\n")).unwrap_err().to_string();
            assert!(error.contains(at) && error.contains(why), "{keys}: {error}");
        }

        // Nothing keeps a bound where nothing is confined.
        for keys in [
            "memory_max = \"4G\"",
            "cpu_max = \"100%\"",
            "tasks_max = 64",
        ] {
            let error = Config::from_toml_str(&format!("{MINIMAL}[sandbox]\n{keys}\n"))
                .unwrap_err()
                .to_string();
            assert!(
                error.contains("takes a confinement to enforce"),
                "{keys}: {error}"
            );
        }
    }

    #[test]
    fn an_executor_says_what_its_programs_get_beyond_the_common_confinement() {
        let executor = "[executor.cloud]\nkind = \"command\"\nargv = [\"agent\"]\n";
        let config = Config::from_toml_str(&format!(
            "{MINIMAL}[sandbox]\nkind = \"bwrap\"\n{executor}network = \"deny\"\n\
             read_only = [\"~/.tool\"]\nwritable = [\"~/.agent\", \"~/.agent\", \"/var/agent\"]\n"
        ))
        .unwrap();
        let own = &config.executors[0].sandbox;
        assert_eq!(own.network, Some(SandboxNetwork::Deny));
        assert_eq!(own.read_only, ["~/.tool"]);
        assert_eq!(own.writable, ["~/.agent", "/var/agent"]);
        assert!(!own.is_default());

        // Said nothing, the kind of executor decides.
        let config =
            Config::from_toml_str(&format!("{MINIMAL}[sandbox]\nkind = \"bwrap\"\n{executor}"))
                .unwrap();
        assert!(config.executors[0].sandbox.is_default());
        assert_eq!(config.executors[0].sandbox.network, None);

        // Without a confinement none of it can be enforced.
        for (text, key) in [
            ("network = \"host\"", "executor.cloud.network"),
            ("read_only = [\"~/.tool\"]", "executor.cloud.read_only"),
            ("writable = [\"~/.agent\"]", "executor.cloud.writable"),
        ] {
            assert_problem(&format!("{executor}{text}\n"), key, "takes a confinement");
        }
        assert_problem(
            &format!("[sandbox]\nkind = \"bwrap\"\n{executor}network = \"lan\"\n"),
            "executor.cloud.network",
            "not a choice",
        );
        assert_problem(
            &format!("[sandbox]\nkind = \"bwrap\"\n{executor}writable = [\"~/ok\", \"../up\"]\n"),
            "executor.cloud.writable[1]",
            "has to start with / or ~/",
        );
    }

    #[test]
    fn sandbox_values_are_checked() {
        assert_problem(
            "[sandbox]\nkind = \"podman\"\n",
            "sandbox.kind",
            "not supported by this version yet",
        );
        // What only a confinement can enforce is not accepted without one.
        for (text, key) in [
            ("network = \"deny\"", "sandbox.network"),
            ("read_only = []", "sandbox.read_only"),
            ("writable = [\"/var/cache/x\"]", "sandbox.writable"),
        ] {
            assert_problem(&format!("[sandbox]\n{text}\n"), key, "takes a confinement");
            assert_problem(
                &format!("[sandbox]\nkind = \"none\"\n{text}\n"),
                key,
                "takes a confinement",
            );
        }
        assert_problem(
            "[sandbox]\nkind = \"bwrap\"\nnetwork = \"allowlist\"\n",
            "sandbox.network",
            "needs the hosts",
        );
        assert_problem(
            "[sandbox]\nkind = \"bwrap\"\nnetwork = \"lan\"\n",
            "sandbox.network",
            "not a choice",
        );
        for path in ["relative/path", "~user/x", "", "/a/../b", "~/../other"] {
            let list = format!("[\"/fine\", \"{path}\"]");
            assert_problem(
                &format!("[sandbox]\nkind = \"bwrap\"\nwritable = {list}\n"),
                "sandbox.writable[1]",
                "has to start with / or ~/",
            );
            assert_problem(
                &format!("[sandbox]\nkind = \"bwrap\"\nread_only = {list}\n"),
                "sandbox.read_only[1]",
                "has to start with / or ~/",
            );
        }
        assert_problem(
            "[sandbox]\nkind = \"chroot\"\n",
            "sandbox.kind",
            "not a sandbox kind",
        );
        assert_problem(
            "[sandbox]\nenv_allow = [\"GOOD_ONE\", \"BAD-ONE\"]\n",
            "sandbox.env_allow[1]",
            "not the name of an environment variable",
        );
        assert_problem(
            "[sandbox]\nenv_allow = [\"1ST\"]\n",
            "sandbox.env_allow[0]",
            "not the name",
        );
    }

    #[test]
    fn credentials_in_the_file_are_refused_wherever_they_are() {
        // Assembled at run time so that this source file does not itself
        // look like it contains credentials.
        let fake =
            |prefix: &str, length: usize| format!("{prefix}{}", "a1B2".repeat(length / 4 + 1));
        let cases = [
            (
                format!("[[gate]]\nname = \"a\"\nrun = \"curl -H 'Authorization: Bearer {}' https://example.test\"\n", fake("sk-", 24)),
                "gate[0].run",
                "an API secret key",
            ),
            (
                format!("[sandbox]\nenv_allow = [\"OK\", \"{}\"]\n", fake("ghp_", 36)),
                "sandbox.env_allow[1]",
                "a GitHub token",
            ),
            (
                format!("[forge]\ntoken = \"{}\"\n", fake("github_pat_", 40)),
                "forge.token",
                "a GitHub token",
            ),
            (
                format!("[notify]\nhook = {{ url = \"https://example.test/?key={}\" }}\n", fake("AIza", 35)),
                "notify.hook.url",
                "a Google API key",
            ),
            (
                format!("[x]\naws = \"{}\"\n", fake("AKIA", 16).to_uppercase()),
                "x.aws",
                "an AWS access key",
            ),
            (
                format!("[x]\nslack = \"{}\"\n", fake("xoxb-", 24)),
                "x.slack",
                "a Slack token",
            ),
            (
                "[x]\nkey = \"\"\"-----BEGIN OPENSSH PRIVATE KEY-----\nabc\n-----END OPENSSH PRIVATE KEY-----\"\"\"\n".to_owned(),
                "x.key",
                "a private key",
            ),
        ];
        for (extra, key, what) in cases {
            let problems = problems_of(&extra);
            assert_eq!(problems.len(), 1, "{problems:?}");
            assert_eq!(problems[0].key, key);
            assert!(
                problems[0].message.contains(what),
                "{}",
                problems[0].message
            );
            // The message must not repeat the secret.
            assert!(
                !problems[0].message.contains("a1B2"),
                "{}",
                problems[0].message
            );
        }
    }

    #[test]
    fn ordinary_text_is_not_mistaken_for_a_credential() {
        for value in [
            "task-runner --with-a-long-option-name-here",
            "sk-short",
            "ghp_short",
            "ANTHROPIC_API_KEY",
            "TREADMILL_FORGE_TOKEN",
            "cargo test --workspace -- --skip slow_tests_that_take_forever",
            "https://example.test/disk-usage-report-for-all-the-volumes",
            "AKIA",
            "-----BEGIN CERTIFICATE-----",
        ] {
            assert_eq!(looks_like_secret(value), None, "{value:?}");
        }
        // And a gate may of course mention the *name* of a secret.
        parse(&format!(
            "{MINIMAL}[[gate]]\nname = \"a\"\nrun = \"test -n \\\"$ANTHROPIC_API_KEY\\\"\"\n"
        ));
    }

    #[test]
    fn the_forge_is_local_unless_the_file_says_github() {
        assert_eq!(parse(MINIMAL).forge, ForgeConfig::Local);
        assert_eq!(
            parse(&format!("{MINIMAL}[forge]\nkind = \"local\"\n")).forge,
            ForgeConfig::Local
        );
        assert_eq!(ForgeConfig::Local.kind(), ForgeKind::Local);
        assert_eq!(ForgeKind::Local.as_str(), "local");
        assert_eq!(ForgeKind::Github.as_str(), "github");
        assert_problem("[forge]\nkind = \"gitlab\"\n", "forge.kind", "yet");
        assert_problem(
            "[forge]\nkind = \"cvs\"\n",
            "forge.kind",
            "not a kind of forge",
        );
        // What belongs to GitHub is an error without it, not ignored.
        for key in [
            "repo = \"a/b\"",
            "token_env = \"X\"",
            "api_url = \"https://x.test\"",
            "control_issue = 1",
        ] {
            let name = key.split(' ').next().unwrap();
            assert_problem(
                &format!("[forge]\n{key}\n"),
                &format!("forge.{name}"),
                "github",
            );
        }
    }

    #[test]
    fn github_gets_its_defaults_and_its_values_are_checked() {
        let config = parse(&format!("{MINIMAL}[forge]\nkind = \"github\"\n"));
        assert_eq!(config.forge.kind(), ForgeKind::Github);
        assert_eq!(
            config.forge,
            ForgeConfig::Github(GithubConfig {
                repo: None,
                token_env: "TREADMILL_FORGE_TOKEN".into(),
                api_url: "https://api.github.com".into(),
                control_issue: None,
            })
        );

        let config = parse(&format!(
            "{MINIMAL}[forge]\nkind = \"github\"\nrepo = \"acme/wid.gets\"\ntoken_env = \
             \"GH_TOKEN\"\napi_url = \"https://ghe.example/api/v3/\"\ncontrol_issue = 12\n"
        ));
        assert_eq!(
            config.forge,
            ForgeConfig::Github(GithubConfig {
                repo: Some("acme/wid.gets".into()),
                token_env: "GH_TOKEN".into(),
                api_url: "https://ghe.example/api/v3".into(),
                control_issue: Some(12),
            })
        );

        let github = |extra: &str| format!("[forge]\nkind = \"github\"\n{extra}\n");
        for repo in [
            "widgets",
            "acme/",
            "/widgets",
            "acme/wid gets",
            "a/b/c",
            "acme/..",
            "ac.me/x",
        ] {
            assert_problem(
                &github(&format!("repo = {repo:?}")),
                "forge.repo",
                "owner/name",
            );
        }
        for url in [
            "api.github.com",
            "http://api.github.com",
            "http://127.0.0.1.example",
            "https://",
            "https://api.github.com/?x=1",
            "https://api.git hub.com",
            "ftp://api.github.com",
        ] {
            assert_problem(
                &github(&format!("api_url = {url:?}")),
                "forge.api_url",
                "not the address",
            );
        }
        // An address with a credential in it is refused without being
        // repeated.
        let problems = problems_of(&github(
            "api_url = \"https://someone:something@api.github.com\"",
        ));
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert_eq!(problems[0].key, "forge.api_url");
        assert!(problems[0].message.contains("does not belong in this file"));
        assert!(!problems[0].message.contains("something"), "{problems:?}");

        // A server on this machine stands in for GitHub in a test.
        for url in [
            "http://127.0.0.1:8080",
            "http://localhost/api/v3",
            "http://[::1]:9",
        ] {
            let config = parse(&format!(
                "{MINIMAL}{}",
                github(&format!("api_url = {url:?}"))
            ));
            assert!(
                matches!(&config.forge, ForgeConfig::Github(github) if github.api_url == url),
                "{url}"
            );
        }
    }

    #[test]
    fn the_issue_a_campaign_is_steered_from_has_a_number_from_one_on() {
        let github = |extra: &str| format!("[forge]\nkind = \"github\"\n{extra}\n");
        for number in ["0", "-3"] {
            assert_problem(
                &github(&format!("control_issue = {number}")),
                "forge.control_issue",
                "numbered from 1",
            );
        }
        // A number is a number: the address of the issue or its number in
        // quotes is a mistake of form, which the file as a whole fails on.
        for value in [
            "\"12\"",
            "\"https://github.com/acme/widgets/issues/12\"",
            "1.5",
        ] {
            let text = format!("{MINIMAL}{}", github(&format!("control_issue = {value}")));
            assert!(
                matches!(Config::from_toml_str(&text), Err(ConfigError::Syntax(_))),
                "{value}"
            );
        }
        let config = parse(&format!("{MINIMAL}{}", github("control_issue = 1")));
        assert!(
            matches!(&config.forge, ForgeConfig::Github(github) if github.control_issue == Some(1))
        );
    }

    #[test]
    fn a_token_put_where_its_name_belongs_is_not_repeated() {
        let github = |name: &str| format!("[forge]\nkind = \"github\"\ntoken_env = {name:?}\n");
        let problems = problems_of(&github("not a name"));
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert_eq!(problems[0].key, "forge.token_env");
        assert!(problems[0].message.contains("does not belong in this file"));
        assert!(!problems[0].message.contains("not a name"));

        // Something with the shape of a token is caught as one, and its
        // text is in no message.
        // Assembled at run time so that this source file does not itself
        // look like it contains credentials.
        let pasted = format!("github_pat_{}", "a1B2".repeat(11));
        let problems = problems_of(&github(&pasted));
        assert!(!problems.is_empty());
        assert!(
            problems
                .iter()
                .all(|problem| !problem.message.contains(&pasted)),
            "{problems:?}"
        );
    }

    #[test]
    fn the_forges_checks_are_waited_for_where_there_are_any() {
        let local = parse(MINIMAL);
        assert!(!local.merge.require_ci);
        assert_eq!(local.merge.ci_timeout, Duration::from_secs(3600));
        assert_problem(
            "[merge]\nrequire_ci = true\n",
            "merge.require_ci",
            "local forge",
        );
        assert!(
            !parse(&format!("{MINIMAL}[merge]\nrequire_ci = false\n"))
                .merge
                .require_ci
        );

        let github = |extra: &str| parse(&format!("{MINIMAL}[forge]\nkind = \"github\"\n{extra}"));
        assert!(github("").merge.require_ci);
        assert!(github("[merge]\nrequire_ci = true\n").merge.require_ci);
        let off = github("[merge]\nrequire_ci = false\nci_timeout = \"20m\"\n");
        assert!(!off.merge.require_ci);
        assert_eq!(off.merge.ci_timeout, Duration::from_secs(1200));

        assert_problem(
            "[merge]\nci_timeout = \"0s\"\n",
            "merge.ci_timeout",
            "longer than zero",
        );
        assert_problem(
            "[merge]\nci_timeout = \"8d\"\n",
            "merge.ci_timeout",
            "seven days",
        );
        assert_problem("[merge]\nci_timeout = \"soon\"\n", "merge.ci_timeout", "");
    }

    #[test]
    fn merging_defaults_to_review_with_documented_limits() {
        let config = parse(MINIMAL);
        assert_eq!(config.merge, MergeConfig::default());
        assert_eq!(config.merge.mode, MergeMode::Review);
        assert_eq!(config.max_agent_attempts, DEFAULT_AGENT_ATTEMPTS);

        let config = parse(&format!(
            "{MINIMAL}[loop]\nmax_agent_attempts = 2\n\
             [[gate]]\nname = \"test\"\nrun = \"true\"\n\
             [merge]\nmode = \"auto\"\nmax_changed_lines = 0\nmax_changed_files = 7\n\
             max_binary_bytes = 4096\ntest_removal_limit = 2\nauto_revert = false\n\
             dependencies = \"deny\"\ndependency_paths = [\"deps/**\", \"deps/**\"]\n\
             protected_paths = [\"db/migrations/**\", \"*.lock\", \"*.lock\"]\n"
        ));
        assert_eq!(config.max_agent_attempts, 2);
        assert_eq!(
            config.merge,
            MergeConfig {
                mode: MergeMode::Auto,
                max_changed_lines: 0,
                max_changed_files: 7,
                max_binary_bytes: 4096,
                protected_paths: vec!["db/migrations/**".into(), "*.lock".into()],
                test_removal_limit: 2,
                require_ci: false,
                ci_timeout: Duration::from_secs(3600),
                auto_revert: false,
                dependencies: DependencyPolicy::Deny,
                dependency_paths: vec!["deps/**".into()],
            }
        );
        // A merge that broke the base branch is undone unless the file
        // says otherwise.
        assert!(parse(MINIMAL).merge.auto_revert);
        // A file that is not text may weigh a mebibyte unless the file
        // says otherwise.
        assert_eq!(parse(MINIMAL).merge.max_binary_bytes, 1024 * 1024);
    }

    #[test]
    fn unattended_merging_needs_a_gate_that_can_say_no() {
        assert_problem("[merge]\nmode = \"auto\"\n", "merge.mode", "required gate");
        // A gate that is only informative judges nothing.
        assert_problem(
            "[[gate]]\nname = \"lint\"\nrun = \"true\"\nrequired = false\n\
             [merge]\nmode = \"auto\"\n",
            "merge.mode",
            "required gate",
        );
        // Review mode needs none: a person judges.
        assert_eq!(
            parse(&format!("{MINIMAL}[merge]\nmode = \"review\"\n"))
                .merge
                .mode,
            MergeMode::Review
        );
    }

    #[test]
    fn merge_values_are_checked() {
        assert_problem("[merge]\nmode = \"dry-run\"\n", "merge.mode", "yet");
        assert_problem("[merge]\nmode = \"yolo\"\n", "merge.mode", "not a mode");
        assert_problem(
            "[merge]\nmax_changed_lines = -1\n",
            "merge.max_changed_lines",
            "whole number",
        );
        assert_problem(
            "[merge]\nmax_binary_bytes = -1\n",
            "merge.max_binary_bytes",
            "whole number",
        );
        assert_problem(
            "[merge]\nmax_changed_files = -1\n",
            "merge.max_changed_files",
            "whole number",
        );
        assert_problem(
            "[merge]\ntest_removal_limit = -3\n",
            "merge.test_removal_limit",
            "whole number",
        );
        assert_problem(
            "[merge]\nprotected_paths = [\"ok/**\", \"/abs\"]\n",
            "merge.protected_paths[1]",
            "relative",
        );
        assert_problem(
            "[merge]\nprotected_paths = [\"a/**b\"]\n",
            "merge.protected_paths[0]",
            "whole path segment",
        );
        assert_problem(
            "[merge]\ndependencies = \"maybe\"\n",
            "merge.dependencies",
            "not a choice",
        );
        assert_problem(
            "[merge]\ndependency_paths = [\"../up\"]\n",
            "merge.dependency_paths[0]",
            "path segment",
        );
        let many: Vec<String> = (0..=MAX_PROTECTED_PATTERNS)
            .map(|n| format!("\"p{n}\""))
            .collect();
        assert_problem(
            &format!("[merge]\nprotected_paths = [{}]\n", many.join(", ")),
            "merge.protected_paths",
            "limit",
        );
        assert_problem(
            "[loop]\nmax_agent_attempts = 0\n",
            "loop.max_agent_attempts",
            "at least 1",
        );
    }
}
