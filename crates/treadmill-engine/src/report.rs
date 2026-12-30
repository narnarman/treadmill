//! The texts the engine writes about its own work: for the next prompt, for
//! the change, and for the people who look in later.

use std::fmt::Write as _;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use serde::{Deserialize, Serialize};
use treadmill_core::{
    Config, Coverage, DependencyPolicy, Disposition, GateStatus, IterationOutcome, Measured,
    MergeMode, show_number, strip_control_sequences,
};

use crate::gates::GateReport;
use crate::run::clip;

/// Bytes read from the end of each output file of a failed gate.
const EXCERPT_BYTES: u64 = 1500;

/// The gates of a configuration, one line each, for a prompt.
pub(crate) fn gate_list(config: &Config) -> String {
    if config.gates.is_empty() {
        return "(no gates are defined)".to_owned();
    }
    let mut text = String::new();
    for gate in &config.gates {
        let _ = writeln!(
            text,
            "- `{}` ({} stage, {}): `{}`",
            gate.name,
            gate.stage,
            if gate.required {
                "required"
            } else {
                "optional"
            },
            gate.run
        );
    }
    text.trim_end().to_owned()
}

/// The campaign's own patterns that fit in a line of a prompt.
const LISTED_PATTERNS: usize = 8;

fn own_patterns(patterns: &[String]) -> String {
    if patterns.is_empty() {
        return String::new();
    }
    let shown: Vec<String> = patterns
        .iter()
        .take(LISTED_PATTERNS)
        .map(|pattern| format!("`{pattern}`"))
        .collect();
    let more = patterns.len().saturating_sub(shown.len());
    format!(
        "; in this campaign also {}{}",
        shown.join(", "),
        if more > 0 {
            format!(" and {more} more")
        } else {
            String::new()
        }
    )
}

/// The metrics that fit in a prompt.
const LISTED_METRICS: usize = 20;

/// What becomes of a change whose gates pass, for a prompt: what the engine
/// merges, what it leaves for a person and what it closes.
///
/// The agent that plans and the agent that builds are told this before they
/// work, so that a campaign which takes no new dependency is not handed one
/// every iteration, and one that measures is not handed a change that
/// measures worse.
pub(crate) fn merge_rules(config: &Config) -> String {
    let merge = &config.merge;
    let mut text = String::new();
    let _ = writeln!(
        text,
        "{}",
        match merge.mode {
            MergeMode::Auto =>
                "The engine merges a change by itself once its gates pass, except as follows. A \
                 change left for a person holds the next iteration back until that person has \
                 merged or closed it.",
            MergeMode::Review =>
                "A person decides about every change: the engine merges nothing by itself, and \
                 the next iteration waits for that person. What follows is what they are told \
                 to look at.",
        }
    );
    let _ = writeln!(text);
    let _ = writeln!(
        text,
        "- More than {} changed lines, or more than {} changed files: left for a \
         person. The plan and the report of the iteration do not count.",
        merge.max_changed_lines, merge.max_changed_files
    );
    let _ = writeln!(
        text,
        "- {}: left for a person.",
        match merge.test_removal_limit {
            0 => "Deleting a test file".to_owned(),
            limit => format!("Deleting more than {limit} test files"),
        }
    );
    let _ = writeln!(
        text,
        "- Touching the engine's own files, CI configuration, settings of agents and editors, \
         git's own files or licence texts{}: left for a person.",
        own_patterns(&merge.protected_paths)
    );
    let _ = writeln!(
        text,
        "- Touching dependency files (package manifests, lock files, registry settings, vendored \
         code{}): {}",
        own_patterns(&merge.dependency_paths),
        match merge.dependencies {
            DependencyPolicy::Allow => "judged like any other change.",
            DependencyPolicy::Review =>
                "left for a person. Add, remove or update a dependency only when the work cannot \
                 be done without it.",
            DependencyPolicy::Deny =>
                "the change is closed unmerged, whoever looks at it. Work with what the project \
                 already depends on.",
        }
    );

    let deciding: Vec<_> = config
        .metrics
        .iter()
        .filter(|metric| metric.decides())
        .collect();
    if !deciding.is_empty() {
        let _ = writeln!(
            text,
            "\nThe campaign also measures every change whose gates pass, and compares it with \
             the commit the change would be merged onto. A change that does not keep to the \
             following is closed unmerged, whoever looks at it:\n"
        );
        for metric in deciding.iter().take(LISTED_METRICS) {
            let _ = writeln!(text, "- `{}`: {}.", metric.name, metric.rule());
        }
        if deciding.len() > LISTED_METRICS {
            let _ = writeln!(text, "- And {} more.", deciding.len() - LISTED_METRICS);
        }
    }
    text.trim_end().to_owned()
}

/// Where the campaign's metrics stand on the commit an iteration starts
/// from, as a section of the plan prompt. `measured` is what is on record
/// for that commit, if anything is. Empty in a campaign without metrics.
///
/// The planner is told the numbers so that it can choose work that moves
/// them, and stay away from work that cannot keep to them. Nothing is
/// measured for this: a commit without a record is said to have none.
pub(crate) fn metrics_now(
    config: &Config,
    measured: Option<&[Measured]>,
    coverage: Option<&Coverage>,
) -> String {
    if config.metrics.is_empty() {
        return String::new();
    }
    let mut text = String::from("## Where the measurements stand\n\n");
    let _ = writeln!(
        text,
        "{}\n",
        match measured {
            Some(_) => "On the commit this iteration starts from, the campaign measured:",
            None =>
                "The commit this iteration starts from has not been measured yet. The campaign \
                 measures:",
        }
    );
    for metric in config.metrics.iter().take(LISTED_METRICS) {
        let found = measured.and_then(|all| all.iter().find(|one| one.name == metric.name));
        let value = match found {
            Some(Measured {
                value: Some(value), ..
            }) => format!("{} ", show_number(*value)),
            Some(Measured {
                note: Some(note), ..
            }) => format!("no value ({note}) "),
            Some(_) => "no value ".to_owned(),
            None => String::new(),
        };
        let _ = writeln!(
            text,
            "- `{}`: {value}({}{})",
            metric.name,
            metric.rule(),
            if metric.decides() {
                ""
            } else {
                "; recorded, and decides nothing"
            }
        );
    }
    if config.metrics.len() > LISTED_METRICS {
        let _ = writeln!(
            text,
            "- And {} more.",
            config.metrics.len() - LISTED_METRICS
        );
    }
    if let (Some(surface), Some(coverage)) = (&config.surface, coverage) {
        text.push('\n');
        text.push_str(&surface.describe(coverage));
        if coverage.passing() < surface.scenarios() {
            text.push_str(
                "\nWhen you write a new item, take the largest gap first. A scenario that is not \
                 tried needs somebody to teach the experiment to try it, and what is under a \
                 protected path goes to a person.\n",
            );
        }
    }
    text.trim_end().to_owned()
}

/// How each gate of a run came out, one line each.
pub(crate) fn gate_lines(report: &GateReport) -> String {
    let mut text = String::new();
    for result in &report.results {
        let how = match (result.status, result.attempts.last(), &result.note) {
            (GateStatus::Passed, ..) => "passed".to_owned(),
            (GateStatus::Flaky, ..) => {
                format!("passed after {} tries (flaky)", result.attempts.len())
            }
            (GateStatus::Failed, Some(last), _) => format!("FAILED ({})", last.describe()),
            (GateStatus::Failed, None, _) => "FAILED".to_owned(),
            (GateStatus::NotRun, _, Some(note)) => format!("not run ({note})"),
            (GateStatus::NotRun, _, None) => "not run".to_owned(),
        };
        let _ = writeln!(
            text,
            "- `{}`{}: {how}",
            result.name,
            if result.required { "" } else { " (optional)" }
        );
    }
    text.trim_end().to_owned()
}

/// The last bytes of a file, as text without control sequences. Empty when
/// the file cannot be read.
fn tail(path: &Path, bytes: u64) -> String {
    let Ok(mut file) = File::open(path) else {
        return String::new();
    };
    let Ok(len) = file.seek(SeekFrom::End(0)) else {
        return String::new();
    };
    if file
        .seek(SeekFrom::Start(len.saturating_sub(bytes)))
        .is_err()
    {
        return String::new();
    }
    let mut buffer = Vec::new();
    if file.take(bytes).read_to_end(&mut buffer).is_err() {
        return String::new();
    }
    let text = String::from_utf8_lossy(&buffer);
    // A cut in the middle of a line reads better without the torn part.
    let text = match text.split_once('\n') {
        Some((_, rest)) if len > bytes => rest,
        _ => &text,
    };
    strip_control_sequences(text).trim().to_owned()
}

/// What the required gates that failed printed last, for the next attempt
/// to read. At most `max` bytes.
pub(crate) fn failure_excerpt(report: &GateReport, max: usize) -> String {
    let mut text = String::new();
    for result in &report.results {
        if result.status != GateStatus::Failed || !result.required {
            continue;
        }
        let Some(last) = result.attempts.last() else {
            continue;
        };
        for (stream, path) in [("stdout", &last.stdout), ("stderr", &last.stderr)] {
            let output = tail(path, EXCERPT_BYTES);
            if !output.is_empty() {
                let _ = writeln!(
                    text,
                    "End of the {stream} of `{}`:\n\n{}\n",
                    result.name,
                    indent(&output)
                );
            }
        }
    }
    clip(text.trim_end(), max)
}

/// Indents every line by four spaces, which sets it apart as quoted in
/// Markdown without any marker the text could close.
pub(crate) fn indent(text: &str) -> String {
    text.lines()
        .map(|line| {
            if line.is_empty() {
                String::new()
            } else {
                format!("    {line}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// A section of a prompt: a heading and a body. Empty when the body is.
pub(crate) fn section(heading: &str, body: &str) -> String {
    let body = body.trim();
    if body.is_empty() {
        String::new()
    } else {
        format!("## {heading}\n\n{body}")
    }
}

/// A list of problems, one line each. At most `max` of them are shown.
pub(crate) fn bullet_list(items: &[String], max: usize) -> String {
    let mut text = String::new();
    for item in items.iter().take(max) {
        let _ = writeln!(text, "- {}", clip(&item.replace('\n', " "), 300));
    }
    if items.len() > max {
        let _ = writeln!(text, "- and {} more", items.len() - max);
    }
    text.trim_end().to_owned()
}

/// How an iteration ended, kept in the state directory for the planners of
/// later iterations and for people.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Summary {
    pub(crate) iter: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) item: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) title: Option<String>,
    pub(crate) outcome: String,
    /// What stood in the way, when the change was not merged.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(crate) detail: String,
}

impl Summary {
    /// The line of this iteration in the history a planner reads.
    pub(crate) fn line(&self) -> String {
        let what = match (&self.item, &self.title) {
            (Some(item), Some(title)) => format!(" ({item}: {title})"),
            (Some(item), None) => format!(" ({item})"),
            (None, Some(title)) => format!(" ({title})"),
            (None, None) => String::new(),
        };
        let detail = if self.detail.is_empty() {
            String::new()
        } else {
            format!(". {}", self.detail)
        };
        clip(
            &format!("- iteration {}{what}: {}{detail}", self.iter, self.outcome),
            400,
        )
    }

    /// Takes in what a person made of the change that was left to them.
    /// Returns false when that changes nothing here.
    pub(crate) fn decided_by_a_person(&mut self, change: Disposition) -> bool {
        if self.outcome != outcome_word(IterationOutcome::Escalated) {
            return false;
        }
        self.outcome = match change {
            Disposition::Merged => "left for a person, who merged it",
            Disposition::Closed => "left for a person, who closed it without merging",
            Disposition::Reverted => "merged, and undone by a person",
            _ => return false,
        }
        .to_owned();
        true
    }
}

/// The word for an outcome in summaries and reports.
pub(crate) const fn outcome_word(outcome: IterationOutcome) -> &'static str {
    match outcome {
        IterationOutcome::Merged => "merged",
        IterationOutcome::Rejected => "rejected",
        IterationOutcome::Abandoned => "abandoned",
        IterationOutcome::Escalated => "left for a person to decide",
        IterationOutcome::Reverted => "merged and undone",
        IterationOutcome::Broken => "merged, and left on a base branch that needs a look",
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use treadmill_core::Verdict;

    use super::*;
    use crate::gates::{GateAttempt, GateResult};

    fn attempt(dir: &Path, name: &str, code: i32) -> GateAttempt {
        GateAttempt {
            end: "exited",
            exit_code: Some(code),
            signal: None,
            duration_ms: 10,
            timeout_ms: 1000,
            stdout: dir.join(format!("{name}.stdout")),
            stderr: dir.join(format!("{name}.stderr")),
            output_bytes: 0,
            truncated: false,
            needed_kill: false,
            leftover: false,
        }
    }

    fn report(dir: &Path) -> GateReport {
        GateReport {
            results: vec![
                GateResult {
                    name: "build".to_owned(),
                    required: true,
                    status: GateStatus::Passed,
                    attempts: vec![attempt(dir, "build", 0)],
                    note: None,
                },
                GateResult {
                    name: "test".to_owned(),
                    required: true,
                    status: GateStatus::Failed,
                    attempts: vec![attempt(dir, "test", 101)],
                    note: None,
                },
                GateResult {
                    name: "lint".to_owned(),
                    required: false,
                    status: GateStatus::NotRun,
                    attempts: Vec::new(),
                    note: Some("the gate test failed".to_owned()),
                },
            ],
            verdict: Verdict::Fail {
                failed: vec!["test".to_owned()],
                not_run: Vec::new(),
            },
            failure: None,
            cancelled: false,
            duration_ms: 20,
        }
    }

    #[test]
    fn a_gate_run_is_told_line_by_line() {
        let lines = gate_lines(&report(&PathBuf::from("/nonexistent")));
        assert_eq!(
            lines,
            "- `build`: passed\n\
             - `test`: FAILED (exited with code 101)\n\
             - `lint` (optional): not run (the gate test failed)"
        );
    }

    #[test]
    fn the_excerpt_is_the_end_of_what_failed_gates_printed() {
        let dir = tempfile::tempdir().unwrap();
        let long = format!(
            "{}\nassertion failed: left == right\n",
            "noise\n".repeat(1000)
        );
        std::fs::write(dir.path().join("test.stdout"), long).unwrap();
        std::fs::write(
            dir.path().join("test.stderr"),
            "\u{1b}[31merror\u{1b}[0m: 1 test failed\n",
        )
        .unwrap();
        // The gate that passed is not quoted, whatever it printed.
        std::fs::write(dir.path().join("build.stdout"), "all fine\n").unwrap();

        let excerpt = failure_excerpt(&report(dir.path()), 10_000);
        assert!(
            excerpt.starts_with("End of the stdout of `test`:"),
            "{excerpt}"
        );
        assert!(excerpt.contains("    assertion failed: left == right"));
        assert!(excerpt.contains("    error: 1 test failed"), "{excerpt}");
        assert!(!excerpt.contains("all fine"));
        assert!(excerpt.len() < 2 * 1500 + 200);

        assert!(failure_excerpt(&report(dir.path()), 100).len() <= 100);
        // Files that are not there leave nothing behind.
        assert_eq!(
            failure_excerpt(&report(Path::new("/nonexistent")), 1000),
            ""
        );
    }

    #[test]
    fn a_summary_is_one_line_of_history() {
        let merged = Summary {
            iter: 6,
            item: Some("0003-advantage".to_owned()),
            title: Some("Advantage for the dice roller".to_owned()),
            outcome: "merged".to_owned(),
            detail: String::new(),
        };
        assert_eq!(
            merged.line(),
            "- iteration 6 (0003-advantage: Advantage for the dice roller): merged"
        );
        let abandoned = Summary {
            iter: 7,
            item: None,
            title: None,
            outcome: "abandoned".to_owned(),
            detail: "plan failed: invalid_output".to_owned(),
        };
        assert_eq!(
            abandoned.line(),
            "- iteration 7: abandoned. plan failed: invalid_output"
        );
        let json = serde_json::to_string(&abandoned).unwrap();
        assert_eq!(serde_json::from_str::<Summary>(&json).unwrap(), abandoned);
    }

    #[test]
    fn a_summary_takes_in_what_a_person_decided_once() {
        let mut left = Summary {
            iter: 3,
            item: Some("0002-list".to_owned()),
            title: Some("List the tasks".to_owned()),
            outcome: outcome_word(IterationOutcome::Escalated).to_owned(),
            detail: "it changes 900 lines".to_owned(),
        };
        // Nothing a person decides about a change that waits for them.
        assert!(!left.decided_by_a_person(Disposition::Broken));
        assert!(left.decided_by_a_person(Disposition::Merged));
        assert_eq!(
            left.line(),
            "- iteration 3 (0002-list: List the tasks): left for a person, who merged it. it \
             changes 900 lines"
        );
        assert!(!left.decided_by_a_person(Disposition::Closed));

        let mut rejected = Summary {
            outcome: outcome_word(IterationOutcome::Rejected).to_owned(),
            ..left
        };
        assert!(!rejected.decided_by_a_person(Disposition::Merged));
    }

    #[test]
    fn sections_and_lists_are_empty_when_there_is_nothing_to_say() {
        assert_eq!(section("What was wrong", "  \n"), "");
        assert_eq!(
            section("What was wrong", "- a\n"),
            "## What was wrong\n\n- a"
        );
        assert_eq!(bullet_list(&[], 5), "");
        let many: Vec<String> = (1..=7).map(|n| format!("problem {n}")).collect();
        let list = bullet_list(&many, 5);
        assert_eq!(list.lines().count(), 6);
        assert!(list.ends_with("- and 2 more"));
        assert_eq!(indent("a\n\nb"), "    a\n\n    b");
    }

    #[test]
    fn the_planner_is_told_where_the_measurements_stand() {
        let parsed = |more: &str| {
            Config::from_toml_str(&format!(
                "version = 1\n\n[campaign]\nname = \"demo\"\n\n[[gate]]\nname = \"test\"\nrun = \
                 \"true\"\n{more}"
            ))
            .unwrap()
        };
        // A campaign that measures nothing has no such section.
        assert_eq!(metrics_now(&parsed(""), None, None), "");

        let config = parsed(
            "\n[[experiment]]\nname = \"play\"\nrun = \"true\"\n\n\
             [[metric]]\nname = \"play.rate\"\ndirection = \"up\"\nratchet = true\n\
             tolerance = 0.02\n\n\
             [[metric]]\nname = \"play.size\"\ndirection = \"down\"\n\n\
             [[metric]]\nname = \"play.time\"\ndirection = \"down\"\nat_most = 30\n",
        );
        let measured = [
            Measured {
                name: "play.rate".to_owned(),
                value: Some(0.75),
                note: None,
            },
            Measured {
                name: "play.size".to_owned(),
                value: None,
                note: Some("trial 2 reported no number".to_owned()),
            },
        ];
        assert_eq!(
            metrics_now(&config, Some(&measured), None),
            "## Where the measurements stand\n\n\
             On the commit this iteration starts from, the campaign measured:\n\n\
             - `play.rate`: 0.75 (higher is better, may not fall by more than 0.02)\n\
             - `play.size`: no value (trial 2 reported no number) (lower is better; recorded, \
             and decides nothing)\n\
             - `play.time`: (lower is better, at most 30)"
        );
        let unmeasured = metrics_now(&config, None, None);
        assert!(
            unmeasured.contains("has not been measured yet. The campaign measures:"),
            "{unmeasured}"
        );
        assert!(
            unmeasured
                .contains("- `play.rate`: (higher is better, may not fall by more than 0.02)"),
            "{unmeasured}"
        );
    }

    #[test]
    fn the_merge_rules_say_what_the_campaign_does_with_a_change() {
        let parsed = |merge: &str| {
            Config::from_toml_str(&format!(
                "version = 1\n\n[campaign]\nname = \"demo\"\n\n[[gate]]\nname = \"test\"\nrun = \
                 \"true\"\n\n[merge]\n{merge}\n"
            ))
            .unwrap()
        };
        let by_default = merge_rules(&parsed(""));
        assert_eq!(
            by_default,
            "A person decides about every change: the engine merges nothing by itself, and \
             the next iteration waits for that person. What follows is what they are told to \
             look at.\n\n- More than 800 changed lines, \
             or more than 40 changed files: left for a person. The plan and the report of the \
             iteration do not count.\n- Deleting a test file: left \
             for a person.\n- Touching the engine's own files, CI configuration, settings of \
             agents and editors, git's own files or licence texts: left for a person.\n- \
             Touching dependency files (package manifests, lock files, registry settings, \
             vendored code): left for a person. Add, remove or update a dependency only when \
             the work cannot be done without it."
        );

        let strict = merge_rules(&parsed(
            "mode = \"auto\"\nmax_changed_lines = 120\nmax_changed_files = 6\n\
             test_removal_limit = 2\ndependencies = \"deny\"\n\
             protected_paths = [\"db/schema.sql\"]\n\
             dependency_paths = [\"third/**\", \"deps.txt\"]",
        ));
        assert!(strict.starts_with("The engine merges a change by itself once its gates pass"));
        assert!(strict.contains("- More than 120 changed lines, or more than 6 changed files:"));
        assert!(strict.contains("- Deleting more than 2 test files: left for a person."));
        assert!(strict.contains("licence texts; in this campaign also `db/schema.sql`: left"));
        assert!(strict.contains(
            "vendored code; in this campaign also `third/**`, `deps.txt`): the change is closed \
             unmerged, whoever looks at it. Work with what the project already depends on."
        ));

        let open = merge_rules(&parsed("dependencies = \"allow\""));
        assert!(open.ends_with("vendored code): judged like any other change."));

        // A campaign that measures says what it asks of the numbers, and
        // nothing of the numbers it only writes down.
        let measuring = merge_rules(&parsed(
            "mode = \"auto\"\n\n[[experiment]]\nname = \"play\"\nrun = \"./play\"\n\n\
             [[metric]]\nname = \"play.rate\"\ndirection = \"up\"\nratchet = true\n\
             tolerance = 0.02\n\n[[metric]]\nname = \"play.ms\"\ndirection = \"down\"\n\
             at_most = 250\n\n[[metric]]\nname = \"play.turns\"\ndirection = \"down\"",
        ));
        assert!(
            measuring.ends_with(
                "the work cannot be done without it.\n\nThe campaign also measures every change whose \
                 gates pass, and compares it with the commit the change would be merged onto. A \
                 change that does not keep to the following is closed unmerged, whoever looks \
                 at it:\n\n- `play.rate`: higher is better, may not fall by more than 0.02.\n- \
                 `play.ms`: lower is better, at most 250."
            ),
            "{measuring}"
        );
        assert!(!by_default.contains("measures"));

        // A long list of the campaign's own patterns is cut.
        let many: Vec<String> = (0..11).map(|n| format!("\"own-{n}/**\"")).collect();
        let long = merge_rules(&parsed(&format!("protected_paths = [{}]", many.join(", "))));
        assert!(
            long.contains("`own-7/**` and 3 more: left for a person."),
            "{long}"
        );
        assert!(!long.contains("own-8"));
    }
}
