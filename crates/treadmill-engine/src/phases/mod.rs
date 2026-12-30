//! The four phase runners and what they share.
//!
//! Each runner is a method of [`Run`] that returns the outcome of its
//! phase. A runner is written as if it always started from the top; the
//! steps it has already taken answer from the ledger (see [`crate::run`]).

mod build;
mod experiment;
mod feedback;
mod plan;

pub use feedback::{MAX_MERGE_ROUNDS, holds_the_line};
pub(crate) use feedback::{landing, merge_was_asked_for};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use treadmill_agent::Rendered;
use treadmill_core::{
    Check, Coverage, FailureKind, FileSeen, Lessons, MAX_FINDINGS, MAX_LEARNINGS_MAX_BYTES,
    Measured, Measurements, PathChange, Phase, Plan, SURFACE_PASSING, TOO_LARGE_RULE, judge_metric,
    new_secrets, refused_file, scan_secrets, show_number,
};
use treadmill_git::Oid;

use crate::names::{self, BACKLOG_DIR};
use crate::prompts::Values;
use crate::report::{Summary, failure_excerpt, gate_lines, gate_list, merge_rules, metrics_now};
use crate::run::{Flow, Run, clip};

/// Largest document of an iteration the engine reads, in bytes.
pub(crate) const MAX_DOC_BYTES: usize = 256 * 1024;

/// Largest file that is searched for credentials, in bytes. A larger one
/// is not pushed: nobody has looked at it.
pub(crate) const MAX_SCAN_BYTES: u64 = 32 * 1024 * 1024;

/// How many earlier iterations a planner is told about.
pub(crate) const HISTORY_LEN: u64 = 8;

/// What was measured on a commit, as it is kept below the state directory.
///
/// The record saves measuring a commit twice: the commit a change is
/// compared with was, as often as not, measured when an earlier iteration
/// proposed it. A record that is lost, or that was taken with other
/// experiments than the campaign has now, is no record, and the commit is
/// measured again.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct Measurement {
    /// The commit the numbers are about.
    pub(crate) commit: String,
    /// What was measured and how
    /// ([`treadmill_core::Config::measurement_fingerprint`]).
    pub(crate) fingerprint: String,
    /// One value per metric.
    pub(crate) metrics: Vec<Measured>,
    /// The campaign's surface, filled in, when it has one and its
    /// experiments gave something.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) surface: Option<Coverage>,
    /// The commit the experiments ran on, when that is another one: a
    /// commit that holds the same apart from an iteration's own documents.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) measured_on: Option<String>,
}

/// Where a judgement is made: the phase that pays for it, the directory
/// below the iteration's run directory that keeps what its runs print, and
/// the step it is the action of.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Judging<'a> {
    pub(crate) phase: Phase,
    pub(crate) part: &'a str,
    pub(crate) source: &'a str,
}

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

impl Run<'_, '_> {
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
            learnings: self.learnings(iter)?,
            learnings_file: names::LEARNINGS_FILE.to_owned(),
            ..Values::default()
        })
    }

    /// What the campaign learned so far, as the agents of the iteration
    /// are told it: the lessons file as the working tree has it now, or
    /// its end when it is longer than the campaign passes on.
    fn learnings(&self, iter: u64) -> Result<String, Flow> {
        let max_bytes = self.loaded()?.config.learnings_max_bytes;
        if max_bytes == 0 {
            return Ok(format!(
                "(This campaign does not pass on what is in `{}`: loop.learnings_max_bytes is 0.)",
                names::LEARNINGS_FILE
            ));
        }
        // The end of the file is what is passed on, so the end is what is
        // read, however long the file has grown.
        let (end, length) = self
            .world
            .workspace
            .read_end(iter, names::LEARNINGS_FILE, MAX_LEARNINGS_MAX_BYTES)?
            .unwrap_or_default();
        let lessons = Lessons::of_end(&String::from_utf8_lossy(&end), length, max_bytes);
        Ok(lessons.describe(names::LEARNINGS_FILE, max_bytes))
    }

    /// Where the campaign's metrics stand on `base`, for the plan prompt.
    /// Read from the record; nothing is measured for it.
    pub(crate) fn metrics_at(&self, base: &Oid) -> Result<String, Flow> {
        let config = &self.loaded()?.config;
        if config.metrics.is_empty() {
            return Ok(String::new());
        }
        let fingerprint = config.measurement_fingerprint().to_string();
        let found = self.measurement_on_record(base, &fingerprint);
        Ok(metrics_now(
            config,
            found.as_ref().map(|found| found.metrics.as_slice()),
            found.as_ref().and_then(|found| found.surface.as_ref()),
        ))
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

    /// Looks for credentials, and for kinds of file that are not pushed, in
    /// what `commit` adds to `base`. This is the action of a scan step; the
    /// result lists what was found, without the text that was found.
    ///
    /// A file is looked at as a whole, and a finding counts when the file
    /// has more of that kind than it had in `base`: what was in the
    /// repository before is not this change's doing. In the same way a
    /// file of a kind that is not pushed counts when it was not of that
    /// kind in `base`. A file that is too large to be looked at counts
    /// whatever it was before.
    pub(crate) fn scan(&self, base: &Oid, commit: &Oid) -> Result<Value, Flow> {
        let workspace = self.world.workspace;
        let known: Vec<&[u8]> = self.loaded()?.secrets.iter().map(Vec::as_slice).collect();
        let max_binary_bytes = self.loaded()?.config.merge.max_binary_bytes;
        let refuse = |files: &mut Vec<Value>, path: &str, rule: &str| {
            if files.len() < MAX_FINDINGS {
                files.push(json!({"path": clip(path, 200), "rule": rule}));
            }
        };
        let mut findings = Vec::new();
        let mut files = Vec::new();
        'files: for changed in workspace.diff(base, commit)? {
            if changed.change == PathChange::Deleted || changed.nested_repository {
                continue;
            }
            match workspace.size_at(commit, &changed.path)? {
                None => continue,
                Some(size) if size > MAX_SCAN_BYTES => {
                    refuse(&mut files, &changed.path, TOO_LARGE_RULE);
                    continue;
                }
                Some(_) => {}
            }
            let Some(content) = workspace.file_at(commit, &changed.path)? else {
                continue;
            };
            let found = scan_secrets(&content, &known);
            let refused = refused_file(
                &FileSeen {
                    path: &changed.path,
                    content: &content,
                    size: content.len() as u64,
                    symlink: changed.symlink,
                },
                max_binary_bytes,
            );
            if found.is_empty() && refused.is_none() {
                continue;
            }
            let old = match changed.change {
                // One that was too large to be looked at vouches for nothing.
                PathChange::Modified
                    if workspace
                        .size_at(base, &changed.path)?
                        .is_some_and(|size| size <= MAX_SCAN_BYTES) =>
                {
                    workspace.file_at(base, &changed.path)?
                }
                _ => None,
            };
            if let Some(rule) = refused {
                let was = old.as_ref().and_then(|old| {
                    refused_file(
                        &FileSeen {
                            path: &changed.path,
                            content: old,
                            size: old.len() as u64,
                            symlink: changed.was_symlink,
                        },
                        max_binary_bytes,
                    )
                });
                if was != Some(rule) {
                    refuse(&mut files, &changed.path, rule);
                }
            }
            if found.is_empty() {
                continue;
            }
            for finding in new_secrets(&content, old.as_deref().unwrap_or_default(), &known) {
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
        Ok(json!({"commit": commit.as_str(), "findings": findings, "files": files}))
    }

    /// The measurement of `commit` on record, when it was taken the way
    /// the campaign measures now.
    fn measurement_on_record(&self, commit: &Oid, fingerprint: &str) -> Option<Measurement> {
        let path = names::measurement_file(commit.as_str());
        let bytes = self.world.host.read_record(&path).ok()??;
        let found: Measurement = serde_json::from_slice(&bytes).ok()?;
        (found.commit == commit.as_str() && found.fingerprint == fingerprint).then_some(found)
    }

    /// The campaign's metrics on `commit`: from the record when the commit
    /// was measured before, and otherwise measured now, in the iteration's
    /// working tree.
    ///
    /// To measure, the tree is made to hold exactly the commit, whichever
    /// commit that is, and is put back on the iteration's branch afterwards.
    /// Ignored files go as well: build output of the change would otherwise
    /// be there when the commit it started from is measured. The branch
    /// itself is not touched.
    pub(crate) fn measured(
        &mut self,
        iter: u64,
        at: Judging<'_>,
        commit: &Oid,
    ) -> Result<Measurements, Flow> {
        let fingerprint = {
            let config = &self.loaded()?.config;
            config.measurement_fingerprint().to_string()
        };
        if let Some(found) = self.measurement_on_record(commit, &fingerprint) {
            return Ok(Measurements {
                metrics: found.metrics,
                surface: found.surface,
            });
        }

        let workspace = self.world.workspace;
        workspace.lay_out(iter, commit)?;
        let part = format!("{}/metrics-{}", at.part, commit.short(12));
        let report = self.run_experiments(iter, at.phase, &part, at.source);
        // What the experiments left lying around goes with this; the tree
        // is the branch again, whatever became of the run.
        let restored = workspace.restore(iter);
        let report = report?;
        restored?;

        let measured = self.loaded()?.config.summarize(&report.by_experiment());
        // The whole report is kept next to the output of the trials.
        if let Ok(bytes) = serde_json::to_vec_pretty(&report) {
            let path = format!("{}/experiments.json", names::run_dir(iter, &part));
            let _ = self.world.host.write_record(&path, &bytes);
        }
        let record = Measurement {
            commit: commit.as_str().to_owned(),
            fingerprint,
            metrics: measured.metrics.clone(),
            surface: measured.surface.clone(),
            measured_on: None,
        };
        if let Ok(bytes) = serde_json::to_vec_pretty(&record) {
            let _ = self
                .world
                .host
                .write_record(&names::measurement_file(commit.as_str()), &bytes);
        }
        Ok(measured)
    }

    /// Notes that `commit` measures as `like` does: it holds the same apart
    /// from an iteration's own documents. The commit a merge puts on the
    /// base branch gets the numbers of the commit that was judged this way,
    /// and the next iteration finds its baseline measured.
    pub(crate) fn measured_like(&self, commit: &Oid, like: &Oid) {
        let Ok(loaded) = self.loaded() else {
            return;
        };
        let config = &loaded.config;
        if config.metrics.is_empty() || commit == like {
            return;
        }
        let fingerprint = config.measurement_fingerprint().to_string();
        let Some(found) = self.measurement_on_record(like, &fingerprint) else {
            return;
        };
        let record = Measurement {
            commit: commit.as_str().to_owned(),
            measured_on: Some(found.measured_on.unwrap_or(found.commit)),
            ..found
        };
        if let Ok(bytes) = serde_json::to_vec_pretty(&record) {
            let _ = self
                .world
                .host
                .write_record(&names::measurement_file(commit.as_str()), &bytes);
        }
    }

    /// Runs every gate on exactly `commit`, checks the plan's criteria
    /// against the result and, when the campaign has metrics, measures the
    /// commit and compares it with `base`, the commit it would be merged
    /// onto. This is the action of a judging step.
    ///
    /// The metrics are measured only on a commit that passed everything
    /// else: an experiment on a tree that does not build says little, and
    /// costs as much.
    pub(crate) fn judge(
        &mut self,
        iter: u64,
        at: Judging<'_>,
        base: &Oid,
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
        let report = self.run_gates(iter, at.phase, at.part, &gates, true, at.source)?;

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

        let (failed, not_run): (Vec<String>, Vec<String>) = match &report.verdict {
            treadmill_core::Verdict::Pass { .. } => (Vec::new(), Vec::new()),
            treadmill_core::Verdict::Fail { failed, not_run } => (failed.clone(), not_run.clone()),
        };

        let mut metrics = Vec::new();
        let mut worse: Vec<String> = Vec::new();
        let defined = self.loaded()?.config.metrics.clone();
        if passed && unmet == 0 && !defined.is_empty() {
            let now = self.measured(iter, at, commit)?;
            let before = self.measured(iter, at, base)?;
            let of = |measured: &[Measured], name: &str| {
                measured
                    .iter()
                    .find(|one| one.name == name)
                    .cloned()
                    .unwrap_or_else(|| Measured {
                        name: name.to_owned(),
                        value: None,
                        note: Some("it was not measured".to_owned()),
                    })
            };
            for metric in &defined {
                let (value, baseline) = (
                    of(&now.metrics, &metric.name),
                    of(&before.metrics, &metric.name),
                );
                let problem = judge_metric(metric, value.value, baseline.value).map(|problem| {
                    // Which ones, and not only how many.
                    let lost = match (&now.surface, &before.surface) {
                        (Some(now), Some(before)) if metric.name == SURFACE_PASSING => {
                            now.lost_since(before)
                        }
                        _ => Vec::new(),
                    };
                    if lost.is_empty() {
                        format!("{} {problem}", metric.name)
                    } else {
                        let named: Vec<&str> = lost.iter().take(10).copied().collect();
                        format!(
                            "{} {problem} (no longer passing: {}{})",
                            metric.name,
                            named.join(", "),
                            if lost.len() > named.len() {
                                ", …"
                            } else {
                                ""
                            }
                        )
                    }
                });
                metrics.push(json!({
                    "name": metric.name,
                    "value": value.value,
                    "baseline": baseline.value,
                    "rule": metric.rule(),
                    "note": value.note.as_deref().map(|note| clip(note, 200)),
                    "problem": problem,
                }));
                worse.extend(problem);
            }
        }

        Ok(json!({
            "head": commit.as_str(),
            "base": base.as_str(),
            "verdict": if passed { "pass" } else { "fail" },
            "failed": failed,
            "not_run": not_run,
            "unmet": unmet,
            "criteria": criteria,
            "metrics": metrics,
            "worse": worse,
            "gates": clip(&gate_lines(&report), 2000),
            "excerpt": if passed { String::new() } else { failure_excerpt(&report, 1500) },
        }))
    }
}

/// What a judging step found wrong with the campaign's metrics, one
/// sentence per metric, such as `play.rate is 0.75, worse than the 0.8 it
/// was before`. Empty when no metric turns the change down.
///
/// This is the third part of a judgement, after the gates and the plan's
/// criteria. A judgement lets a change through only when all three do.
pub(crate) fn metric_problems(judged: &Value) -> Vec<String> {
    judged["worse"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|problem| problem.as_str().map(str::to_owned))
        .collect()
}

/// Whether a judging step let the commit through: the gates passed, the
/// plan's criteria are met, and no metric turns the change down.
pub(crate) fn let_through(judged: &Value) -> bool {
    judged["verdict"].as_str() == Some("pass")
        && unmet_criteria(judged).is_empty()
        && metric_problems(judged).is_empty()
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

/// The files a scan step found that are of a kind that is not pushed, as a
/// sentence. `None` when it found none.
pub(crate) fn refused_text(scan: &Value) -> Option<String> {
    let files = scan.get("files")?.as_array()?;
    if files.is_empty() {
        return None;
    }
    let listed: Vec<String> = files
        .iter()
        .take(5)
        .map(|file| {
            format!(
                "{} ({})",
                file["path"].as_str().unwrap_or("?"),
                file["rule"].as_str().unwrap_or("?"),
            )
        })
        .collect();
    let more = files.len().saturating_sub(listed.len());
    Some(format!(
        "a kind of file that is not pushed: {}{}",
        listed.join(", "),
        if more > 0 {
            format!(" and {more} more")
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
    if let Some(metrics) = judged["metrics"].as_array()
        && !metrics.is_empty()
    {
        text.push_str("\n\nMetrics, against the commit the change would be merged onto:\n");
        for metric in metrics {
            let number = |field: &str| metric[field].as_f64().map(show_number);
            let value = match (number("value"), metric["note"].as_str()) {
                (Some(value), _) => value,
                (None, Some(note)) => format!("no value ({note})"),
                (None, None) => "no value".to_owned(),
            };
            text.push_str(&format!(
                "\n- [{}] `{}`: {value}, was {} ({})",
                if metric["problem"].is_null() {
                    "x"
                } else {
                    " "
                },
                metric["name"].as_str().unwrap_or("?"),
                number("baseline").unwrap_or_else(|| "not measured before".to_owned()),
                metric["rule"].as_str().unwrap_or(""),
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
