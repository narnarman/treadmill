//! The four phase runners and what they share.
//!
//! Each runner is a method of [`Run`] that returns the outcome of its
//! phase. A runner is written as if it always started from the top; the
//! steps it has already taken answer from the ledger (see [`crate::run`]).

mod build;
mod experiment;
mod feedback;
mod plan;

pub use feedback::MAX_MERGE_ROUNDS;

use serde_json::{Value, json};
use treadmill_agent::Rendered;
use treadmill_core::{Check, FailureKind, MAX_FINDINGS, PathChange, Phase, Plan, scan_secrets};
use treadmill_git::Oid;

use crate::names::{self, BACKLOG_DIR};
use crate::prompts::Values;
use crate::report::{Summary, failure_excerpt, gate_lines, gate_list, merge_rules};
use crate::run::{Flow, Run, clip};

/// Largest document of an iteration the engine reads, in bytes.
pub(crate) const MAX_DOC_BYTES: usize = 256 * 1024;

/// Bytes of a file that the secret scan looks at. A longer file is scanned
/// up to here.
pub(crate) const MAX_SCAN_BYTES: usize = 4 * 1024 * 1024;

/// How many earlier iterations a planner is told about.
pub(crate) const HISTORY_LEN: u64 = 8;

/// The plan of the iteration as the engine accepted it. It is kept in the
/// ledger, so that nothing done to the file afterwards changes what the
/// iteration is held to.
#[derive(Clone, Debug)]
pub(crate) struct Accepted {
    pub(crate) plan: Plan,
    /// The text of `plan.json` as it was accepted.
    pub(crate) text: String,
    /// The file name of the backlog item.
    pub(crate) item_file: String,
}

impl Run<'_> {
    /// The commit the iteration's branch started from.
    pub(crate) fn base(&self) -> Result<Oid, Flow> {
        self.done_oid("plan.tree", "base").ok_or_else(|| {
            Flow::failed(
                FailureKind::Internal,
                "the iteration has no record of the commit it started from",
            )
        })
    }

    /// The plan the planning phase ended with.
    pub(crate) fn accepted_plan(&self) -> Result<Accepted, Flow> {
        let lost = |what: &str| {
            Flow::failed(
                FailureKind::Internal,
                format!("the accepted plan cannot be read back from the ledger: {what}"),
            )
        };
        let text = self
            .done_text("plan.accept", "file")
            .ok_or_else(|| lost("there is none"))?
            .to_owned();
        let item_file = self
            .done_text("plan.accept", "item_file")
            .ok_or_else(|| lost("it names no item file"))?
            .to_owned();
        let config = &self.loaded()?.config;
        let gates: Vec<&str> = config.gates.iter().map(|gate| gate.name.as_str()).collect();
        let plan = Plan::from_json(text.as_bytes(), &gates).map_err(|problems| {
            lost(
                &problems
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join("; "),
            )
        })?;
        Ok(Accepted {
            plan,
            text,
            item_file,
        })
    }

    /// The values every prompt of the iteration starts from.
    pub(crate) fn values(&self, iter: u64, attempt: u32) -> Result<Values, Flow> {
        let loaded = self.loaded()?;
        Ok(Values {
            mission: loaded.mission.clone(),
            campaign: loaded.campaign.clone(),
            iteration: iter.to_string(),
            attempt: attempt.to_string(),
            iteration_dir: names::iteration_dir(iter),
            plan_file: names::plan_file(iter),
            plan_doc: names::plan_doc(iter),
            report_file: names::report_file(iter),
            backlog_dir: BACKLOG_DIR.to_owned(),
            gates: gate_list(&loaded.config),
            merge_rules: merge_rules(&loaded.config),
            ..Values::default()
        })
    }

    pub(crate) fn render(&self, phase: Phase, values: &Values) -> Result<Rendered, Flow> {
        self.loaded()?
            .prompts
            .render(phase, values)
            .map_err(|error| Flow::failed(FailureKind::Internal, error.to_string()))
    }

    /// How the iterations before `iter` ended, newest first, one line each.
    pub(crate) fn history(&self, iter: u64) -> String {
        let lines: Vec<String> = (iter.saturating_sub(HISTORY_LEN)..iter)
            .rev()
            .filter(|earlier| *earlier > 0)
            .filter_map(|earlier| {
                let path = names::summary_file(earlier);
                let bytes = self.world.host.read_record(&path).ok()??;
                let summary: Summary = serde_json::from_slice(&bytes).ok()?;
                Some(summary.line())
            })
            .collect();
        if lines.is_empty() {
            "(nothing is on record: this is the first iteration, or the records are gone)"
                .to_owned()
        } else {
            lines.join("\n")
        }
    }

    /// Looks for credentials in what `commit` adds to `base`. This is the
    /// action of a scan step; the result lists what was found, without the
    /// text that was found.
    ///
    /// A file is looked at as a whole, and a finding counts when the file
    /// has more of that kind than it had in `base`: what was in the
    /// repository before is not this change's doing.
    pub(crate) fn scan(&self, base: &Oid, commit: &Oid) -> Result<Value, Flow> {
        let workspace = self.world.workspace;
        let known: Vec<&[u8]> = self.loaded()?.secrets.iter().map(Vec::as_slice).collect();
        let cut = |content: &mut Vec<u8>| content.truncate(MAX_SCAN_BYTES);
        let mut findings = Vec::new();
        'files: for changed in workspace.diff(base, commit)? {
            if changed.change == PathChange::Deleted || changed.nested_repository {
                continue;
            }
            let Some(mut content) = workspace.file_at(commit, &changed.path)? else {
                continue;
            };
            cut(&mut content);
            let found = scan_secrets(&content, &known);
            if found.is_empty() {
                continue;
            }
            let mut before = match changed.change {
                PathChange::Modified => {
                    let mut old = workspace.file_at(base, &changed.path)?.unwrap_or_default();
                    cut(&mut old);
                    scan_secrets(&old, &known)
                }
                _ => Vec::new(),
            };
            for finding in found {
                // One finding of the same rule in the old file pays for one
                // in the new file.
                if let Some(position) = before.iter().position(|old| old.rule == finding.rule) {
                    before.swap_remove(position);
                    continue;
                }
                findings.push(json!({
                    "path": clip(&changed.path, 200),
                    "rule": finding.rule,
                    "line": finding.line,
                }));
                if findings.len() >= MAX_FINDINGS {
                    break 'files;
                }
            }
        }
        Ok(json!({"commit": commit.as_str(), "findings": findings}))
    }

    /// Runs every gate on exactly `commit` and checks the plan's criteria
    /// against the result. This is the action of a judging step.
    pub(crate) fn judge(
        &mut self,
        iter: u64,
        phase: Phase,
        part: &str,
        source: &str,
        commit: &Oid,
        accepted: &Accepted,
    ) -> Result<Value, Flow> {
        let workspace = self.world.workspace;
        // A tree that was lost with its disk comes back from the branch.
        workspace.ensure_tree(iter, commit)?;
        let head = workspace.restore(iter)?;
        if head != *commit {
            return Err(Flow::failed(
                FailureKind::Internal,
                format!(
                    "the branch of the iteration is at {}, and {} was to be judged",
                    head.short(12),
                    commit.short(12)
                ),
            ));
        }
        let gates = self.loaded()?.config.gates.clone();
        let report = self.run_gates(iter, phase, part, &gates, true, source)?;

        let passed = report.verdict.passed();
        let mut criteria = Vec::new();
        let mut unmet = 0_u32;
        for criterion in &accepted.plan.acceptance {
            let (check, met) = match &criterion.check {
                Check::Gate(name) => (
                    format!("gate `{name}`"),
                    report
                        .results
                        .iter()
                        .any(|result| result.name == *name && result.status.passed()),
                ),
                Check::File(path) => (
                    format!("file `{path}`"),
                    workspace.file_at(commit, path)?.is_some(),
                ),
            };
            if !met {
                unmet += 1;
            }
            criteria.push(json!({"text": clip(&criterion.text, 300), "check": check, "met": met}));
        }

        // The whole report is kept next to the output of the gates.
        if let Ok(bytes) = serde_json::to_vec_pretty(&report) {
            let path = format!("{}/gates.json", names::run_dir(iter, part));
            let _ = self.world.host.write_record(&path, &bytes);
        }
        let (failed, not_run): (Vec<String>, Vec<String>) = match &report.verdict {
            treadmill_core::Verdict::Pass { .. } => (Vec::new(), Vec::new()),
            treadmill_core::Verdict::Fail { failed, not_run } => (failed.clone(), not_run.clone()),
        };
        Ok(json!({
            "head": commit.as_str(),
            "verdict": if passed { "pass" } else { "fail" },
            "failed": failed,
            "not_run": not_run,
            "unmet": unmet,
            "criteria": criteria,
            "gates": clip(&gate_lines(&report), 2000),
            "excerpt": if passed { String::new() } else { failure_excerpt(&report, 1500) },
        }))
    }
}

/// What a scan step found, as a sentence. `None` when it found nothing.
pub(crate) fn findings_text(scan: &Value) -> Option<String> {
    let findings = scan.get("findings")?.as_array()?;
    if findings.is_empty() {
        return None;
    }
    let listed: Vec<String> = findings
        .iter()
        .take(5)
        .map(|finding| {
            format!(
                "{} line {} ({})",
                finding["path"].as_str().unwrap_or("?"),
                finding["line"].as_u64().unwrap_or(0),
                finding["rule"].as_str().unwrap_or("?"),
            )
        })
        .collect();
    let more = findings.len().saturating_sub(listed.len());
    Some(format!(
        "content shaped like a credential in {}{}",
        listed.join(", "),
        if more > 0 {
            format!(" and {more} more places")
        } else {
            String::new()
        }
    ))
}

/// The checks of the acceptance criteria that a judging step found unmet,
/// such as ``file `src/dice.rs` ``. Empty when all of them are met.
///
/// The gates passing is half of a judgement; this is the other half. A
/// judgement lets a change through only when the verdict is a pass and this
/// list is empty.
pub(crate) fn unmet_criteria(judged: &Value) -> Vec<String> {
    let listed: Vec<String> = judged["criteria"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|criterion| criterion["met"].as_bool() != Some(true))
        .map(|criterion| {
            criterion["check"]
                .as_str()
                .unwrap_or("a criterion")
                .to_owned()
        })
        .collect();
    // The count is what the step recorded; the list explains it. A record
    // with a count and no list is still a record of unmet criteria.
    if listed.is_empty() && judged["unmet"].as_u64().unwrap_or(0) > 0 {
        return vec!["a criterion".to_owned()];
    }
    listed
}

/// The result of a judging step, as the text a person or an agent reads.
pub(crate) fn judgement_text(judged: &Value) -> String {
    let mut text = format!(
        "Judged commit `{}`.\n\n{}",
        judged["head"]
            .as_str()
            .map_or("?", |head| &head[..head.len().min(12)]),
        judged["gates"].as_str().unwrap_or("")
    );
    if let Some(criteria) = judged["criteria"].as_array()
        && !criteria.is_empty()
    {
        text.push_str("\n\nAcceptance criteria:\n");
        for criterion in criteria {
            text.push_str(&format!(
                "\n- [{}] {} ({})",
                if criterion["met"].as_bool() == Some(true) {
                    "x"
                } else {
                    " "
                },
                criterion["text"].as_str().unwrap_or(""),
                criterion["check"].as_str().unwrap_or(""),
            ));
        }
    }
    if let Some(excerpt) = judged["excerpt"].as_str()
        && !excerpt.is_empty()
    {
        text.push_str("\n\n");
        text.push_str(excerpt);
    }
    text
}
