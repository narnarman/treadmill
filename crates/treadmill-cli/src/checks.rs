//! Commands that need only the configuration file: `config check`,
//! `gate list`, `gate run` and `experiment run`.
//!
//! None of them touches a campaign's state. They answer the questions an
//! operator has before letting the engine loose: is my configuration what I
//! think it is, do the gates behave when the engine runs them, and do the
//! experiments report the numbers the metrics ask for?

use std::fs;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::json;
use treadmill_core::{
    AGENT_PHASES, Config, Dimension, ExecutorConfig, ExperimentConfig, GateConfig, GateStatus,
    Instructions, Limits, Measured, MetricConfig, Phase, SURFACE, SURFACE_FILE, SandboxKind, Scope,
    Stage, Timestamp, UsageParser, Verdict, judge_metric, parse_duration, show_number,
    strip_control_sequences,
};
use treadmill_engine::experiments::{ExperimentReport, ExperimentRun, run_experiments};
use treadmill_engine::gates::{GateReport, GateResult, GateRun, run_gates};
use treadmill_engine::sandbox::{home_dir, sandbox_of};

use crate::cli::{ExperimentRunArgs, GateRunArgs, StageArg};
use crate::commands::Io;
use crate::error::CliError;
use crate::signals::cancel_on_termination;

/// How many lines of a failed gate's output are shown.
const TAIL_LINES: usize = 20;
/// The longest tail shown, in bytes, however long its lines are.
const TAIL_BYTES: usize = 4 * 1024;

fn load(path: &Path) -> Result<Config, CliError> {
    let text = fs::read_to_string(path).map_err(|source| CliError::ConfigFile {
        path: path.to_owned(),
        source,
    })?;
    // The campaign's other file is where it would be in the repository.
    let beside = path.with_file_name("").join(SURFACE_FILE);
    let surface = match fs::read_to_string(&beside) {
        Ok(text) => Some(text),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(source) => {
            return Err(CliError::ConfigFile {
                path: beside,
                source,
            });
        }
    };
    Config::from_files(&text, surface.as_deref()).map_err(|error| CliError::Config {
        path: path.to_owned(),
        error,
    })
}

/// `2h`, `1h30m`, `45s`, `500ms`: the form the configuration file uses.
pub(crate) fn human_duration(duration: Duration) -> String {
    let mut millis = duration.as_millis();
    if millis == 0 {
        return "0s".to_owned();
    }
    let mut out = String::new();
    for (unit, size) in [
        ("d", 86_400_000),
        ("h", 3_600_000),
        ("m", 60_000),
        ("s", 1000),
        ("ms", 1),
    ] {
        if millis >= size {
            out.push_str(&format!("{}{unit}", millis / size));
            millis %= size;
        }
    }
    out
}

/// Seconds with one decimal, for run times.
fn seconds(millis: u64) -> String {
    format!("{}.{}s", millis / 1000, millis % 1000 / 100)
}

/// `$5.00`, or with as many decimals as the amount needs.
pub(crate) fn dollars(micros: u64) -> String {
    let (whole, fraction) = (micros / 1_000_000, micros % 1_000_000);
    if fraction % 10_000 == 0 {
        format!("${whole}.{:02}", fraction / 10_000)
    } else {
        let digits = format!("{fraction:06}");
        format!("${whole}.{}", digits.trim_end_matches('0'))
    }
}

fn describe_limits(limits: &Limits) -> String {
    let parts: Vec<String> = Dimension::ALL
        .into_iter()
        .filter_map(|dimension| {
            let limit = limits.get(dimension)?;
            Some(match dimension {
                Dimension::WallClock => {
                    format!(
                        "wall clock {}",
                        human_duration(Duration::from_millis(limit))
                    )
                }
                Dimension::Tokens => format!("{limit} tokens"),
                Dimension::Cost => format!("cost {}", dollars(limit)),
                Dimension::AgentRuns => format!("{limit} agent runs"),
                Dimension::Iterations => format!("{limit} iterations"),
            })
        })
        .collect();
    parts.join(", ")
}

fn describe_experiment(experiment: &ExperimentConfig) -> String {
    format!(
        "{}: {}, at most {} each, numbers from {}",
        experiment.name,
        if experiment.trials == 1 {
            "1 trial".to_owned()
        } else {
            format!("{} trials", experiment.trials)
        },
        human_duration(experiment.timeout),
        experiment.metrics_file
    )
}

/// A metric with what the campaign asks of it. `trials` is the number of
/// trials of its experiment.
fn describe_metric(metric: &MetricConfig, trials: u32) -> String {
    let mut text = format!("{}: ", metric.name);
    if trials > 1 {
        text.push_str(&format!(
            "{} of {trials} trials, ",
            metric.aggregate.as_str()
        ));
    }
    text.push_str(&metric.rule());
    if !metric.decides() {
        text.push_str("; written down, decides nothing");
    }
    text
}

fn describe_gate(gate: &GateConfig) -> String {
    let mut text = gate.name.clone();
    let mut marks = Vec::new();
    if gate.stage == Stage::Experiment {
        marks.push("experiment");
    }
    if !gate.required {
        marks.push("optional");
    }
    if !marks.is_empty() {
        text.push_str(&format!(" ({})", marks.join(", ")));
    }
    text
}

/// One argument the way a person would type it: bare when that is
/// unambiguous, quoted otherwise.
fn shown_argument(argument: &str) -> String {
    let plain = !argument.is_empty()
        && argument
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./=:,@{}+".contains(c));
    if plain {
        argument.to_owned()
    } else {
        format!("{argument:?}")
    }
}

fn describe_executor(executor: &ExecutorConfig) -> String {
    let mut text = format!("{}: ", executor.name);
    if let Some((preset, version)) = &executor.preset {
        text.push_str(&format!("preset {preset} v{version}, "));
    }
    if let Some(api) = &executor.api {
        text.push_str(&format!(
            "asks the model {} at {}, {}, at most {} turns, {} tokens and {}",
            api.model,
            api.base_url,
            match &api.api_key_env {
                Some(variable) => format!("key from {variable}"),
                None => "without a key".to_owned(),
            },
            api.max_turns,
            api.max_tokens,
            human_duration(executor.timeout)
        ));
        if let Some(window) = api.context_window {
            text.push_str(&format!(", context of {window} tokens"));
        }
        if let Some(most) = api.max_answer_tokens {
            text.push_str(&format!(", at most {most} tokens in one answer"));
        }
        if let Some(milli) = api.temperature_milli {
            text.push_str(&format!(
                ", temperature {}.{:03}",
                milli / 1_000,
                milli % 1_000
            ));
        }
        if api.instructions != Instructions::Short {
            text.push_str(&format!(", {} instructions", api.instructions.as_str()));
        }
        if !api.stream {
            text.push_str(", answers in one piece");
        }
        if let Some(idle) = executor.idle_timeout.filter(|_| api.stream) {
            text.push_str(&format!(
                ", gives up after {} of silence",
                human_duration(idle)
            ));
        }
        if api.run_allow.is_empty() {
            text.push_str(", may run no programs");
        } else {
            text.push_str(&format!(
                ", may run {} for {} each",
                api.run_allow.join(", "),
                human_duration(api.run_timeout)
            ));
            if !executor.env_allow.is_empty() {
                text.push_str(&format!(
                    ", which also see {}",
                    executor.env_allow.join(", ")
                ));
            }
        }
        return text;
    }
    let command: Vec<String> = executor
        .argv
        .iter()
        .map(|argument| shown_argument(argument))
        .collect();
    text.push_str(&format!(
        "runs `{}`, prompt by {}, usage from {}, at most {}",
        command.join(" "),
        executor.prompt_via.as_str(),
        match executor.usage_parser {
            UsageParser::None => "nothing (time only)",
            parser => parser.as_str(),
        },
        human_duration(executor.timeout)
    ));
    if let Some(idle) = executor.idle_timeout {
        text.push_str(&format!(" and {} of silence", human_duration(idle)));
    }
    if !executor.env_allow.is_empty() {
        text.push_str(&format!(", also sees {}", executor.env_allow.join(", ")));
    }
    text
}

/// `treadmill config check`
pub(crate) fn config_check(path: &Path, io: &mut Io<'_>) -> Result<(), CliError> {
    let config = load(path)?;
    let mut row = |key: &str, value: String| io.say(format_args!("{key:<12}{value}"));

    row("config", format!("{}: ok", path.display()))?;
    row(
        "campaign",
        format!(
            "{} (base branch {}, mission in {})",
            config.campaign.name, config.campaign.base_branch, config.campaign.mission_file
        ),
    )?;
    row(
        "gates",
        if config.gates.is_empty() {
            "none".to_owned()
        } else {
            format!(
                "{}: {}",
                config.gates.len(),
                config
                    .gates
                    .iter()
                    .map(describe_gate)
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        },
    )?;

    for (index, experiment) in config.experiments.iter().enumerate() {
        let key = if index == 0 { "experiments" } else { "" };
        row(key, describe_experiment(experiment))?;
    }
    for (index, metric) in config.metrics.iter().enumerate() {
        let key = if index == 0 { "metrics" } else { "" };
        let trials = config
            .experiments
            .iter()
            .find(|experiment| experiment.name == metric.experiment())
            .map_or(1, |experiment| experiment.trials);
        row(key, describe_metric(metric, trials))?;
    }
    if let Some(surface) = &config.surface {
        row(
            "surface",
            format!(
                "{} scenarios of {} capabilities, from {SURFACE_FILE}",
                surface.scenarios(),
                surface.capabilities.len()
            ),
        )?;
    }

    let budget = &config.policy.budget;
    let scopes = [
        ("iteration".to_owned(), Scope::Iteration),
        ("daily".to_owned(), Scope::Daily),
        ("total".to_owned(), Scope::Total),
    ]
    .into_iter()
    .chain(
        Phase::ALL
            .into_iter()
            .map(|phase| (format!("{phase} phase"), Scope::Phase(phase))),
    );
    let mut any_budget = false;
    let mut limited = Vec::new();
    for (name, scope) in scopes {
        let limits = budget.limits(scope);
        if !limits.is_unlimited() {
            let key = if any_budget { "" } else { "budget" };
            row(key, format!("{name}: {}", describe_limits(limits)))?;
            any_budget = true;
        }
        limited.extend(
            [Dimension::Tokens, Dimension::Cost]
                .into_iter()
                .filter(|dimension| limits.get(*dimension).is_some()),
        );
    }
    if !any_budget {
        row("budget", "no limits".to_owned())?;
    }

    let policy = &config.policy;
    row(
        "loop",
        format!(
            "{}{} attempts per phase, {}, {}",
            if policy.lanes > 1 {
                format!("{} iterations at a time, ", policy.lanes)
            } else {
                String::new()
            },
            policy.max_phase_attempts,
            if policy.breaker_threshold == 0 {
                "no circuit breaker".to_owned()
            } else {
                format!(
                    "halt after {} failed iterations in a row",
                    policy.breaker_threshold
                )
            },
            if policy.backoff.is_disabled() {
                "no pause after a failure".to_owned()
            } else {
                format!(
                    "pause {} to {} after a failure",
                    human_duration(policy.backoff.initial),
                    human_duration(policy.backoff.max)
                )
            }
        ),
    )?;
    let no_progress = &config.no_progress;
    let rule = |threshold: u32, what: &str| {
        if threshold == 0 {
            format!("{what}: off")
        } else {
            format!("{what}: {threshold} in a row")
        }
    };
    row(
        "no progress",
        format!(
            "{}, {}, oscillation: {}",
            rule(no_progress.unchanged_tree, "unchanged tree"),
            rule(no_progress.same_failure, "same failure"),
            if no_progress.oscillation { "on" } else { "off" }
        ),
    )?;
    row(
        "sandbox",
        match config.sandbox.kind {
            SandboxKind::None => "none: commands run as the engine's user".to_owned(),
            SandboxKind::Bwrap => format!(
                "bwrap for agents, gates and experiments; gates and experiments with network {}{}{}",
                network_in_words(&config.sandbox),
                if config.sandbox.read_only.is_empty() {
                    String::new()
                } else {
                    format!(", also readable: {}", config.sandbox.read_only.join(", "))
                },
                if config.sandbox.writable.is_empty() {
                    String::new()
                } else {
                    format!(", also writable: {}", config.sandbox.writable.join(", "))
                },
            ),
        },
    )?;
    if let Some(bounds) = bounds_in_words(&config.sandbox) {
        row("bounds", format!("each confined command: {bounds}"))?;
    }
    if !config.sandbox.env_allow.is_empty() {
        row(
            "environment",
            format!(
                "gates and experiments also see {}",
                config.sandbox.env_allow.join(", ")
            ),
        )?;
    }
    if config.executors.is_empty() {
        row("executors", "none".to_owned())?;
    }
    for (index, executor) in config.executors.iter().enumerate() {
        let key = if index == 0 { "executors" } else { "" };
        row(key, describe_executor(executor))?;
    }
    if let Some(phases) = &config.phases {
        row(
            "phases",
            AGENT_PHASES
                .into_iter()
                .filter_map(|phase| Some(format!("{phase}: {}", phases.get(phase)?)))
                .collect::<Vec<_>>()
                .join(", "),
        )?;
    }

    let merge = &config.merge;
    row(
        "merge",
        format!(
            "mode {}; left to a person above {} lines or {} files; dependency files: {}",
            merge.mode.as_str(),
            merge.max_changed_lines,
            merge.max_changed_files,
            merge.dependencies.as_str()
        ),
    )?;
    row(
        "ledger",
        match &config.ledger.mirror_branch {
            Some(branch) => {
                format!("a copy of the journal is kept on the branch {branch} of the repository")
            }
            None => "no copy of the journal is kept outside the state directory".to_owned(),
        },
    )?;

    // Acceptable, and worth a second look.
    for executor in &config.executors {
        let used = config.phases.as_ref().is_some_and(|phases| {
            AGENT_PHASES
                .into_iter()
                .any(|phase| phases.get(phase) == Some(executor.name.as_str()))
        });
        if !used {
            io.note(format_args!(
                "warning: no phase uses the executor {}",
                executor.name
            ));
            continue;
        }
        // A limit can only stop what it can see.
        let parser = executor.usage_parser;
        if limited.contains(&Dimension::Tokens) && !parser.reports_tokens() {
            io.note(format_args!(
                "warning: the token limits do not see what the executor {} uses: with \
                 usage_parser = \"{}\" its calls report no tokens",
                executor.name,
                parser.as_str()
            ));
        }
        if limited.contains(&Dimension::Cost) && !parser.reports_cost() {
            io.note(format_args!(
                "warning: the cost limits do not see what the executor {} spends: with \
                 usage_parser = \"{}\" its calls report no cost",
                executor.name,
                parser.as_str()
            ));
        }
    }
    if !config.gates.iter().any(|gate| gate.required) {
        io.note(format_args!(
            "warning: no required gate is defined, so nothing can fail a change"
        ));
    }
    let measured = config.measured_experiments();
    for experiment in &config.experiments {
        if !measured.iter().any(|read| read.name == experiment.name) {
            io.note(format_args!(
                "warning: no metric reads the experiment {}, so a campaign does not run it",
                experiment.name
            ));
        }
    }
    if budget.iteration.is_unlimited() && budget.daily.is_unlimited() && budget.total.is_unlimited()
    {
        io.note(format_args!(
            "warning: no budget is set; only the per-phase attempt limit and the circuit \
             breaker bound what a campaign spends"
        ));
    }
    Ok(())
}

/// `treadmill gate list`
pub(crate) fn gate_list(path: &Path, as_json: bool, io: &mut Io<'_>) -> Result<(), CliError> {
    let config = load(path)?;
    if as_json {
        let gates: Vec<_> = config
            .gates
            .iter()
            .map(|gate| {
                json!({
                    "name": gate.name,
                    "run": gate.run,
                    "stage": gate.stage,
                    "required": gate.required,
                    "timeout_ms": millis(gate.timeout),
                    "idle_timeout_ms": gate.idle_timeout.map(millis),
                    "retries": gate.retries,
                    "parallel": gate.parallel,
                    "max_output_bytes": gate.max_output,
                })
            })
            .collect();
        return io.json(&gates);
    }
    if config.gates.is_empty() {
        io.note(format_args!("{} defines no gates", path.display()));
        return Ok(());
    }
    let width = config
        .gates
        .iter()
        .map(|gate| gate.name.len())
        .max()
        .unwrap_or(0)
        .max(4);
    io.say(format_args!(
        "{:<width$}  {:<10}  {:<8}  {:<8}  {:<7}  {:<8}  COMMAND",
        "NAME", "STAGE", "REQUIRED", "TIMEOUT", "RETRIES", "PARALLEL"
    ))?;
    for gate in &config.gates {
        let yes_no = |flag: bool| if flag { "yes" } else { "no" };
        io.say(format_args!(
            "{:<width$}  {:<10}  {:<8}  {:<8}  {:<7}  {:<8}  {}",
            gate.name,
            gate.stage.as_str(),
            yes_no(gate.required),
            human_duration(gate.timeout),
            gate.retries,
            yes_no(gate.parallel),
            strip_control_sequences(&gate.run).replace('\n', " "),
        ))?;
    }
    Ok(())
}

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// Picks the gates to run, in the order of the configuration.
fn select(config: &Config, args: &GateRunArgs, path: &Path) -> Result<Vec<GateConfig>, CliError> {
    if config.gates.is_empty() {
        return Err(CliError::Usage(format!(
            "{} defines no gates; add a [[gate]] table",
            path.display()
        )));
    }
    if args.names.is_empty() {
        let selected: Vec<GateConfig> = match args.stage {
            StageArg::Build => config.gates_for(Stage::Build).cloned().collect(),
            // The experiment phase judges with every gate there is.
            StageArg::Experiment => config.gates.clone(),
        };
        if selected.is_empty() {
            return Err(CliError::Usage(format!(
                "{} defines no gate for the build stage",
                path.display()
            )));
        }
        return Ok(selected);
    }
    if let Some(unknown) = args
        .names
        .iter()
        .find(|name| !config.gates.iter().any(|gate| gate.name == **name))
    {
        let known: Vec<&str> = config.gates.iter().map(|gate| gate.name.as_str()).collect();
        return Err(CliError::Usage(format!(
            "there is no gate named {unknown:?}; the gates are: {}",
            known.join(", ")
        )));
    }
    Ok(config
        .gates
        .iter()
        .filter(|gate| args.names.contains(&gate.name))
        .cloned()
        .collect())
}

/// A directory of our own for the output of one run of `what`.
fn fresh_out_dir(what: &str, now: Timestamp) -> Result<PathBuf, CliError> {
    let dir = std::env::temp_dir().join(format!(
        "treadmill-{what}-{}-{}",
        std::process::id(),
        now.as_micros()
    ));
    // Not recursive: the directory must not exist yet, so nobody can have
    // put anything in our way. Owner-only: the output may quote the tree.
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&dir)
        .map_err(CliError::io(format!("cannot create {}", dir.display())))?;
    Ok(dir)
}

/// The value of `--time-limit`, when it was given.
fn time_limit_of(given: Option<&str>) -> Result<Option<Duration>, CliError> {
    given
        .map(|text| match parse_duration(text) {
            Ok(limit) if limit.is_zero() => Err("must be longer than zero".to_owned()),
            other => other,
        })
        .transpose()
        .map_err(|message| CliError::Usage(format!("--time-limit: {message}")))
}

/// The tree a run looks at: the one that was named, or the directory of
/// the configuration file.
fn workdir_of(given: Option<&PathBuf>, config: &Path) -> PathBuf {
    match given {
        Some(dir) => dir.clone(),
        None => match config.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent.to_owned(),
            _ => PathBuf::from("."),
        },
    }
}

/// `treadmill gate run`
pub(crate) fn gate_run(
    args: &GateRunArgs,
    now: Timestamp,
    io: &mut Io<'_>,
) -> Result<(), CliError> {
    let path = &args.file.config;
    let config = load(path)?;
    let gates = select(&config, args, path)?;

    let time_limit = time_limit_of(args.time_limit.as_deref())?;
    let workdir = workdir_of(args.workdir.as_ref(), path);
    let out_dir = match &args.out_dir {
        Some(dir) => dir.clone(),
        None => fresh_out_dir("gates", now)?,
    };

    let cancel = cancel_on_termination()?;
    // Confined as the engine would confine them, as far as that can be
    // known here: the home directory is hidden, the engine's state is not
    // known.
    let sandbox = sandbox_of(&config.sandbox, home_dir().as_deref(), &[]);
    let mut run = GateRun::new(&gates, &workdir, &out_dir);
    run.env_allow = &config.sandbox.env_allow;
    run.sandbox = &sandbox;
    run.time_limit = time_limit;
    run.keep_going = args.keep_going;
    let report = run_gates(&run, &cancel)?;

    if args.json {
        io.json(&json!({
            "config": path,
            "workdir": workdir,
            "out_dir": out_dir,
            "report": report,
        }))?;
    } else {
        for line in render_report(&report, &out_dir) {
            io.say(format_args!("{line}"))?;
        }
    }

    if report.cancelled {
        return Err(CliError::Interrupted("gates"));
    }
    match &report.verdict {
        Verdict::Pass { .. } => Ok(()),
        Verdict::Fail { failed, not_run } => Err(CliError::GatesFailed(summarize(failed, not_run))),
    }
}

/// Picks the experiments to run, in the order of the configuration.
fn select_experiments(
    config: &Config,
    names: &[String],
    path: &Path,
) -> Result<Vec<ExperimentConfig>, CliError> {
    if config.experiments.is_empty() {
        return Err(CliError::Usage(format!(
            "{} defines no experiments; add an [[experiment]] table",
            path.display()
        )));
    }
    if names.is_empty() {
        let selected = config.measured_experiments();
        if selected.is_empty() {
            return Err(CliError::Usage(format!(
                "{} defines no metric, so a campaign would run no experiment; add a [[metric]] \
                 table, or name the experiments to run",
                path.display()
            )));
        }
        return Ok(selected);
    }
    let known = |name: &String| {
        config
            .experiments
            .iter()
            .any(|experiment| experiment.name == *name)
    };
    if let Some(unknown) = names.iter().find(|name| !known(name)) {
        let all: Vec<&str> = config
            .experiments
            .iter()
            .map(|experiment| experiment.name.as_str())
            .collect();
        return Err(CliError::Usage(format!(
            "there is no experiment named {unknown:?}; the experiments are: {}",
            all.join(", ")
        )));
    }
    Ok(config
        .experiments
        .iter()
        .filter(|experiment| names.contains(&experiment.name))
        .cloned()
        .collect())
}

/// What is wrong with the value of a metric on the tree as it is, with
/// nothing to compare it with: there is none, or it is outside the bounds
/// the campaign set.
fn metric_trouble(metric: &MetricConfig, measured: &Measured) -> Option<String> {
    match measured.value {
        None => Some("has no value".to_owned()),
        Some(value) => judge_metric(metric, Some(value), None).map(|problem| problem.to_string()),
    }
}

/// `treadmill experiment run`
pub(crate) fn experiment_run(
    args: &ExperimentRunArgs,
    now: Timestamp,
    io: &mut Io<'_>,
) -> Result<(), CliError> {
    let path = &args.file.config;
    let config = load(path)?;
    let experiments = select_experiments(&config, &args.names, path)?;
    let time_limit = time_limit_of(args.time_limit.as_deref())?;
    let workdir = workdir_of(args.workdir.as_ref(), path);
    let out_dir = match &args.out_dir {
        Some(dir) => dir.clone(),
        None => fresh_out_dir("experiments", now)?,
    };

    let cancel = cancel_on_termination()?;
    let sandbox = sandbox_of(&config.sandbox, home_dir().as_deref(), &[]);
    let mut run = ExperimentRun::new(&experiments, &workdir, &out_dir);
    run.env_allow = &config.sandbox.env_allow;
    run.sandbox = &sandbox;
    run.time_limit = time_limit;
    let report = run_experiments(&run, &cancel)?;

    // The metrics of the experiments that ran, and what each comes to.
    let metrics: Vec<MetricConfig> = config
        .metrics
        .iter()
        .filter(|metric| {
            let ran = |name: &str| experiments.iter().any(|experiment| experiment.name == name);
            match &config.surface {
                // The surface is filled in when everything that tries its
                // scenarios ran.
                Some(surface) if metric.experiment() == SURFACE => {
                    surface.capabilities.iter().all(|one| ran(&one.experiment))
                }
                _ => ran(metric.experiment()),
            }
        })
        .cloned()
        .collect();
    let summary = config.summarize(&report.by_experiment());
    let measured: Vec<Measured> = summary
        .metrics
        .into_iter()
        .filter(|measured| metrics.iter().any(|metric| metric.name == measured.name))
        .collect();
    let troubles: Vec<Option<String>> = metrics
        .iter()
        .zip(&measured)
        .map(|(metric, measured)| metric_trouble(metric, measured))
        .collect();

    if args.json {
        let metrics: Vec<_> = metrics
            .iter()
            .zip(&measured)
            .zip(&troubles)
            .map(|((metric, measured), trouble)| {
                json!({
                    "name": metric.name,
                    "value": measured.value,
                    "note": measured.note,
                    "rule": metric.rule(),
                    "decides": metric.decides(),
                    "problem": trouble,
                })
            })
            .collect();
        io.json(&json!({
            "config": path,
            "workdir": workdir,
            "out_dir": out_dir,
            "report": report,
            "metrics": metrics,
            "surface": summary.surface,
        }))?;
    } else {
        if let (Some(surface), Some(coverage)) = (&config.surface, &summary.surface) {
            io.say(format_args!("{}", surface.describe(coverage)))?;
        }
        for line in render_experiments(&report, &metrics, &measured, &troubles, &out_dir) {
            io.say(format_args!("{line}"))?;
        }
    }

    if report.cancelled {
        return Err(CliError::Interrupted("experiments"));
    }
    if report.out_of_time {
        return Err(CliError::ExperimentsFailed(
            "the time limit was reached before every trial had run".to_owned(),
        ));
    }
    let mut wrong: Vec<String> = metrics
        .iter()
        .zip(&troubles)
        .filter_map(|(metric, trouble)| Some(format!("{} {}", metric.name, trouble.as_ref()?)))
        .collect();
    // An experiment that was named and that no metric reads still has to
    // work.
    for experiment in &experiments {
        let silent = report
            .trials
            .iter()
            .any(|trial| trial.experiment == experiment.name && trial.values.is_none());
        let read = metrics
            .iter()
            .any(|metric| metric.experiment() == experiment.name);
        if silent && !read {
            wrong.push(format!("the experiment {} gave nothing", experiment.name));
        }
    }
    if wrong.is_empty() {
        Ok(())
    } else {
        Err(CliError::ExperimentsFailed(wrong.join("; ")))
    }
}

fn render_experiments(
    report: &ExperimentReport,
    metrics: &[MetricConfig],
    measured: &[Measured],
    troubles: &[Option<String>],
    out_dir: &Path,
) -> Vec<String> {
    let width = report
        .trials
        .iter()
        .map(|trial| trial.experiment.len())
        .max()
        .unwrap_or(0);
    let mut lines = Vec::new();
    for trial in &report.trials {
        let (word, detail) = match (&trial.values, trial.end) {
            (Some(values), _) => (
                "ok",
                format!(
                    "{}, {}",
                    if values.len() == 1 {
                        "1 number".to_owned()
                    } else {
                        format!("{} numbers", values.len())
                    },
                    seconds(trial.duration_ms)
                ),
            ),
            (None, "not_run") => ("not run", trial.note.clone().unwrap_or_default()),
            (None, _) => (
                "NOTHING",
                format!(
                    "{}, {}",
                    trial.note.as_deref().unwrap_or("it gave nothing"),
                    seconds(trial.duration_ms)
                ),
            ),
        };
        lines.push(format!(
            "{:<width$}  trial {:<3}  {word:<7}  {}",
            trial.experiment,
            trial.trial,
            strip_control_sequences(&detail)
        ));
    }

    // What a trial that gave nothing printed is the first place to look.
    for trial in &report.trials {
        if trial.values.is_some() || trial.end == "not_run" {
            continue;
        }
        let file =
            |stream: &str| out_dir.join(format!("{}.{}.{stream}", trial.experiment, trial.trial));
        let (stream, tail) = ["stderr", "stdout"]
            .into_iter()
            .find_map(|stream| {
                let tail = tail_of(&file(stream));
                (!tail.is_empty()).then_some((stream, tail))
            })
            .unwrap_or(("stderr", String::new()));
        lines.push(String::new());
        let name = format!("{}, trial {}", trial.experiment, trial.trial);
        if tail.is_empty() {
            lines.push(format!("--- {name}: no output ---"));
        } else {
            lines.push(format!("--- {name}: the end of its {stream} ---"));
            lines.extend(tail.lines().map(str::to_owned));
        }
    }

    if !metrics.is_empty() {
        lines.push(String::new());
        let width = metrics
            .iter()
            .map(|metric| metric.name.len())
            .max()
            .unwrap_or(0);
        for ((metric, measured), trouble) in metrics.iter().zip(measured).zip(troubles) {
            let value = measured
                .value
                .map_or_else(|| "no value".to_owned(), show_number);
            let mut text = format!("{:<width$}  {value:<10}  {}", metric.name, metric.rule());
            if !metric.decides() {
                text.push_str("; written down, decides nothing");
            }
            match (trouble, &measured.note) {
                (Some(_), Some(note)) => text.push_str(&format!("  <- {note}")),
                (Some(trouble), None) => text.push_str(&format!("  <- {trouble}")),
                (None, _) => {}
            }
            lines.push(strip_control_sequences(&text));
        }
    }

    lines.push(String::new());
    lines.push(format!("took     {}", seconds(report.duration_ms)));
    lines.push(format!("output   {}", out_dir.display()));
    lines
}

fn summarize(failed: &[String], not_run: &[String]) -> String {
    let mut parts = Vec::new();
    if !failed.is_empty() {
        parts.push(format!("{} failed", failed.join(", ")));
    }
    if !not_run.is_empty() {
        parts.push(format!("{} not run", not_run.join(", ")));
    }
    parts.join("; ")
}

fn status_word(result: &GateResult) -> &'static str {
    match (result.status, result.required) {
        (GateStatus::Failed, true) => "FAILED",
        (status, _) => match status {
            GateStatus::Passed => "passed",
            GateStatus::Flaky => "flaky",
            GateStatus::Failed => "failed",
            GateStatus::NotRun => "not run",
        },
    }
}

fn render_report(report: &GateReport, out_dir: &Path) -> Vec<String> {
    let width = report
        .results
        .iter()
        .map(|result| result.name.len())
        .max()
        .unwrap_or(0);
    let mut lines = Vec::new();

    for result in &report.results {
        let mut detail = Vec::new();
        if !result.required {
            detail.push("optional".to_owned());
        }
        if let Some(last) = result.attempts.last() {
            if !last.passed() {
                detail.push(last.describe());
            }
            if result.attempts.len() > 1 {
                detail.push(format!("{} attempts", result.attempts.len()));
            }
            detail.push(seconds(result.duration_ms()));
        }
        if let Some(note) = &result.note {
            detail.push(note.clone());
        }
        lines.push(format!(
            "{:<width$}  {:<7}  {}",
            result.name,
            status_word(result),
            detail.join(", ")
        ));
    }

    for result in &report.results {
        if result.status != GateStatus::Failed {
            continue;
        }
        let Some(last) = result.attempts.last() else {
            continue;
        };
        // Errors usually go to stderr; a tool that prints them to stdout
        // leaves stderr empty.
        let (stream, tail) = [("stderr", &last.stderr), ("stdout", &last.stdout)]
            .into_iter()
            .find_map(|(stream, file)| {
                let tail = tail_of(file);
                (!tail.is_empty()).then_some((stream, tail))
            })
            .unwrap_or(("stderr", String::new()));
        lines.push(String::new());
        if tail.is_empty() {
            lines.push(format!("--- {}: no output ---", result.name));
        } else {
            lines.push(format!("--- {}: the end of its {stream} ---", result.name));
            lines.extend(tail.lines().map(str::to_owned));
        }
    }

    lines.push(String::new());
    lines.push(match &report.verdict {
        Verdict::Pass { flaky } if flaky.is_empty() => "verdict  pass".to_owned(),
        Verdict::Pass { flaky } => format!(
            "verdict  pass (needed a retry: {}; a flaky gate wants repair)",
            flaky.join(", ")
        ),
        Verdict::Fail { failed, not_run } => {
            format!("verdict  fail: {}", summarize(failed, not_run))
        }
    });
    if let Some(failure) = &report.failure {
        let text = failure.to_string();
        lines.push(format!(
            "failure  {}  (the same value means the same failure)",
            &text[..16]
        ));
    }
    lines.push(format!("took     {}", seconds(report.duration_ms)));
    lines.push(format!("output   {}", out_dir.display()));
    lines
}

/// The last lines of a captured stream, safe to print on a terminal.
fn tail_of(file: &Path) -> String {
    let Ok(bytes) = fs::read(file) else {
        return String::new();
    };
    let text = strip_control_sequences(&String::from_utf8_lossy(&bytes));
    let lines: Vec<&str> = text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect();
    let mut tail = lines[lines.len().saturating_sub(TAIL_LINES)..].join("\n");
    if tail.len() > TAIL_BYTES {
        let mut cut = tail.len() - TAIL_BYTES;
        while !tail.is_char_boundary(cut) {
            cut += 1;
        }
        tail = format!("...{}", &tail[cut..]);
    }
    tail
}

/// What the `[sandbox]` table leaves of the network, in words.
pub(crate) fn network_in_words(sandbox: &treadmill_core::SandboxConfig) -> String {
    match sandbox.network {
        treadmill_core::SandboxNetwork::Allowlist => {
            format!("allowlist ({})", sandbox.allow.join(", "))
        }
        other => other.as_str().to_owned(),
    }
}

/// What the configuration bounds for a confined command, in words. `None`
/// when it bounds nothing.
pub(crate) fn bounds_in_words(sandbox: &treadmill_core::SandboxConfig) -> Option<String> {
    let mut parts = Vec::new();
    if let Some(bytes) = sandbox.memory_max {
        parts.push(format!("memory {}", bytes_in_words(bytes)));
    }
    if let Some(percent) = sandbox.cpu_percent {
        parts.push(format!("processor time {percent}%"));
    }
    if let Some(tasks) = sandbox.tasks_max {
        parts.push(format!("{tasks} tasks"));
    }
    (!parts.is_empty()).then(|| parts.join(", "))
}

/// A number of bytes with the largest binary unit that divides it.
fn bytes_in_words(bytes: u64) -> String {
    for (unit, name) in [(1_u64 << 30, "GiB"), (1 << 20, "MiB"), (1 << 10, "KiB")] {
        if bytes.is_multiple_of(unit) {
            return format!("{} {name}", bytes / unit);
        }
    }
    format!("{bytes} B")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations_read_like_the_configuration_writes_them() {
        for (millis, text) in [
            (0, "0s"),
            (500, "500ms"),
            (45_000, "45s"),
            (600_000, "10m"),
            (5_400_000, "1h30m"),
            (90_061_001, "1d1h1m1s1ms"),
        ] {
            assert_eq!(human_duration(Duration::from_millis(millis)), text);
            if millis > 0 {
                assert_eq!(parse_duration(text), Ok(Duration::from_millis(millis)));
            }
        }
        assert_eq!(seconds(1234), "1.2s");
        assert_eq!(seconds(40), "0.0s");
    }

    #[test]
    fn money_shows_cents_unless_it_needs_more() {
        assert_eq!(dollars(5_000_000), "$5.00");
        assert_eq!(dollars(100_000), "$0.10");
        assert_eq!(dollars(30_250_000), "$30.25");
        assert_eq!(dollars(12_345_678), "$12.345678");
        assert_eq!(dollars(1), "$0.000001");
        assert_eq!(dollars(1_500), "$0.0015");
    }

    #[test]
    fn limits_are_described_in_words() {
        let limits = Limits {
            wall_clock_ms: Some(7_200_000),
            tokens: Some(2_000_000),
            cost_micros: Some(5_000_000),
            agent_runs: Some(12),
            iterations: Some(40),
        };
        assert_eq!(
            describe_limits(&limits),
            "wall clock 2h, 2000000 tokens, cost $5.00, 12 agent runs, 40 iterations"
        );
        assert_eq!(describe_limits(&Limits::NONE), "");
    }

    #[test]
    fn the_tail_is_short_and_has_no_escape_sequences() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("out");
        let mut text = String::new();
        for line in 1..=50 {
            text.push_str(&format!("\u{1b}[31mline {line}\u{1b}[0m\n\n"));
        }
        fs::write(&file, text).unwrap();
        let tail = tail_of(&file);
        assert_eq!(tail.lines().count(), TAIL_LINES);
        assert!(tail.starts_with("line 31\n"));
        assert!(tail.ends_with("line 50"));
        assert!(!tail.contains('\u{1b}'));

        // One enormous line is cut from the front, on a character boundary.
        fs::write(&file, "é".repeat(10_000)).unwrap();
        let tail = tail_of(&file);
        assert!(tail.len() <= TAIL_BYTES + 3);
        assert!(tail.starts_with("..."));

        assert_eq!(tail_of(&dir.path().join("missing")), "");
    }

    #[test]
    fn a_failed_run_is_summed_up_in_a_line() {
        assert_eq!(
            summarize(&["test".into(), "lint".into()], &["docs".into()]),
            "test, lint failed; docs not run"
        );
        assert_eq!(summarize(&[], &["docs".into()]), "docs not run");
    }
}
