//! Commands that need only the configuration file: `config check`,
//! `gate list` and `gate run`.
//!
//! None of them touches a campaign's state. They answer the questions an
//! operator has before letting the engine loose: is my configuration what I
//! think it is, and do the gates behave when the engine runs them?

use std::fs;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::json;
use treadmill_core::{
    AGENT_PHASES, Config, Dimension, ExecutorConfig, GateConfig, GateStatus, Limits, Phase, Scope,
    Stage, Timestamp, UsageParser, Verdict, parse_duration, strip_control_sequences,
};
use treadmill_engine::gates::{GateReport, GateResult, GateRun, run_gates};

use crate::cli::{GateRunArgs, StageArg};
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
    Config::from_toml_str(&text).map_err(|error| CliError::Config {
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
fn dollars(micros: u64) -> String {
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
            "{} attempts per phase, {}, {}",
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
    if !config.sandbox.env_allow.is_empty() {
        row(
            "environment",
            format!("gates also see {}", config.sandbox.env_allow.join(", ")),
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

/// A directory of our own for the output of one run.
fn fresh_out_dir(now: Timestamp) -> Result<PathBuf, CliError> {
    let dir = std::env::temp_dir().join(format!(
        "treadmill-gates-{}-{}",
        std::process::id(),
        now.as_micros()
    ));
    // Not recursive: the directory must not exist yet, so nobody can have
    // put anything in our way. Owner-only: gate output may quote the tree.
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&dir)
        .map_err(CliError::io(format!("cannot create {}", dir.display())))?;
    Ok(dir)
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

    let time_limit = args
        .time_limit
        .as_deref()
        .map(|text| match parse_duration(text) {
            Ok(limit) if limit.is_zero() => Err("must be longer than zero".to_owned()),
            other => other,
        })
        .transpose()
        .map_err(|message| CliError::Usage(format!("--time-limit: {message}")))?;

    let workdir = match &args.workdir {
        Some(dir) => dir.clone(),
        None => match path.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent.to_owned(),
            _ => PathBuf::from("."),
        },
    };
    let out_dir = match &args.out_dir {
        Some(dir) => dir.clone(),
        None => fresh_out_dir(now)?,
    };

    let cancel = cancel_on_termination()?;
    let mut run = GateRun::new(&gates, &workdir, &out_dir);
    run.env_allow = &config.sandbox.env_allow;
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
        return Err(CliError::Interrupted);
    }
    match &report.verdict {
        Verdict::Pass { .. } => Ok(()),
        Verdict::Fail { failed, not_run } => Err(CliError::GatesFailed(summarize(failed, not_run))),
    }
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
