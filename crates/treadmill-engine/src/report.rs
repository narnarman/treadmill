//! The texts the engine writes about its own work: for the next prompt, for
//! the change, and for the people who look in later.

use std::fmt::Write as _;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use serde::{Deserialize, Serialize};
use treadmill_core::{Config, GateStatus, IterationOutcome, strip_control_sequences};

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
}
