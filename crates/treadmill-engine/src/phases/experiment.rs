//! EXPERIMENT: every gate judges the commit that would be merged, the
//! plan's criteria are checked against the result, and the campaign's
//! metrics are measured on it and compared with the commit it started from.
//!
//! ```text
//! experiment.gates    the tree is made equal to the commit, all gates run;
//!                     then the experiments, here and on the base commit
//!                     when that one was not measured before
//! experiment.comment  the result is put on the change
//! ```
//!
//! The result is on record with the id of the commit it is about. A merge
//! later asks the ledger for exactly that.

use serde_json::json;
use treadmill_core::{FailureKind, Phase, PhaseOutcome};
use treadmill_forge::{ChangeId, Forge as _};

use super::{Judging, judgement_text, metric_problems, unmet_criteria};
use crate::names;
use crate::run::{Flow, Run, clip};

impl Run<'_> {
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
            return Err(Flow::failed(
                FailureKind::GateFailed,
                match (failed.is_empty(), not_run.is_empty()) {
                    (false, true) => format!("failed: {failed}"),
                    (false, false) => format!("failed: {failed}; not run: {not_run}"),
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
}
