//! EXPERIMENT: every gate judges the commit that would be merged, the
//! plan's criteria are checked against the result, and the campaign's
//! metrics are measured on it and compared with the commit it started from.
//!
//! ```text
//! experiment.gates    the tree is made what a fresh checkout of the commit
//!                     would be, all gates run;
//!                     then the experiments, here and on the base commit
//!                     when that one was not measured before
//! experiment.comment  the result is put on the change
//! ```
//!
//! The result is on record with the id of the commit it is about. A merge
//! later asks the ledger for exactly that.

use serde_json::{Value, json};
use treadmill_core::{FailureKind, Phase, PhaseOutcome, Stage};
use treadmill_forge::{ChangeId, Forge as _};

use super::{Judging, judgement_text, metric_problems, unmet_criteria};
use crate::names;
use crate::run::{Flow, Run, clip};

impl Run<'_, '_> {
    pub(crate) fn experiment(&mut self, iter: u64) -> Result<PhaseOutcome, Flow> {
        let accepted = self.accepted_plan()?;
        let (Some(commit), Some(change)) = (
            self.done_oid("build.commit", "commit"),
            self.done_text("build.change", "id").map(ChangeId::new),
        ) else {
            return Err(Flow::failed(
                FailureKind::Internal,
                "the build left no commit or no change on record",
            ));
        };

        let base = self.base()?;

        let judged = self.step(
            iter,
            "experiment.gates",
            json!({"head": commit.as_str()}),
            |run| {
                let at = Judging {
                    phase: Phase::Experiment,
                    part: "experiment",
                    source: "experiment.gates",
                };
                run.judge(iter, at, &base, &commit, &accepted)
            },
        )?;

        let body = format!(
            "## Experiment of iteration {iter}\n\n{}\n",
            judgement_text(&judged)
        );
        self.step(iter, "experiment.comment", json!({}), |run| {
            run.forge()?
                .upsert_comment(&change, &names::marker(iter, "experiment"), &body)?;
            Ok(json!({}))
        })?;

        let list = |field: &str| -> String {
            judged[field]
                .as_array()
                .map(|names| {
                    names
                        .iter()
                        .filter_map(|name| name.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .unwrap_or_default()
        };
        if judged["verdict"].as_str() != Some("pass") {
            let (failed, not_run) = (list("failed"), list("not_run"));
            let hint = self.passed_beside_ignored_files(&judged)?;
            return Err(Flow::failed(
                FailureKind::GateFailed,
                match (failed.is_empty(), not_run.is_empty()) {
                    (false, true) => format!("failed: {failed}{hint}"),
                    (false, false) => format!("failed: {failed}; not run: {not_run}{hint}"),
                    (true, _) => format!("not run: {not_run}"),
                },
            ));
        }
        let unmet = unmet_criteria(&judged);
        if !unmet.is_empty() {
            return Err(Flow::failed(
                FailureKind::AcceptanceUnmet,
                format!("not met: {}", unmet.join(", ")),
            ));
        }
        let worse = metric_problems(&judged);
        if !worse.is_empty() {
            return Err(Flow::failed(
                FailureKind::Regression,
                clip(&worse.join("; "), 500),
            ));
        }
        Ok(PhaseOutcome::Passed)
    }

    /// A word on required gates that failed here and had passed in the
    /// build loop, on the same content. The one thing that differs is what
    /// the repository ignores: the builder's tree had it, a checkout of the
    /// commit does not. Empty when there is no such gate.
    fn passed_beside_ignored_files(&self, judged: &Value) -> Result<String, Flow> {
        let config = &self.loaded()?.config;
        let names: Vec<&str> = judged["failed"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .filter(|name| {
                config
                    .gates_for(Stage::Build)
                    .any(|gate| gate.required && gate.name == *name)
            })
            .collect();
        if names.is_empty() {
            return Ok(String::new());
        }
        Ok(format!(
            " ({} had passed in the builder's working tree, which also holds the files that \
             .gitignore excludes; the commit is judged without them)",
            names.join(", ")
        ))
    }
}
