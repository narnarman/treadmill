//! FEEDBACK: the change is disposed of, and the iteration leaves its notes.
//!
//! Feedback always runs. After three phases that passed it tries to get
//! the change merged:
//!
//! ```text
//! feedback.tidy        the tree is made equal to the judged commit
//! feedback.agent       the agent looks back (one call; optional)
//! feedback.report      the report exists, the backlog item is marked done
//! feedback.commit      report and backlog become one more commit
//! feedback.scan        the change is searched for credentials once more
//! feedback.push
//! then, up to three rounds:
//!   feedback.gates.<r>   all gates, when the head is not covered by a
//!                        judgement that is on record
//!   feedback.policy.<r>  merge, leave to a person, or close
//!   feedback.ready       the change is no longer a draft
//!   feedback.checks.<r>  the forge's own checks have passed on the head
//!                        (only with `merge.require_ci`)
//!   feedback.merge.<r>   the forge merges, or says why not
//!   feedback.sync.<r>    the base branch moved: it is taken into the
//!                        branch, and the next round judges the result
//! ```
//!
//! After a phase that failed there is nothing to merge:
//!
//! ```text
//! feedback.close       an open change is closed
//! feedback.keep        work that never reached a commit is committed to the
//!                      local branch; with no work at all the branch goes
//! ```
//!
//! Both ways end with `change.disposed` (when there was a change) and
//! `feedback.cleanup`, which removes the working tree and the branches that
//! are no longer needed.
//!
//! # Waiting for the forge's checks
//!
//! The engine's gates are not the only judges of a change: a forge may run
//! checks of its own (continuous integration). With `merge.require_ci` the
//! engine merges only what those have passed. They take time, and nothing
//! tells the engine when they are done, so it asks, and while the answer
//! is "not yet" it lets go of the phase with a wait and asks again later.
//!
//! * All checks passed: the merge goes on.
//! * A check failed: the change is closed, as after a gate that failed.
//! * Nothing is settled when `merge.ci_timeout` has passed since the first
//!   look: the change is left to a person. Checks that hang say nothing
//!   about the work, so the work is not thrown away for them.
//!
//! No check at all counts as "not yet": checks appear a moment after a
//! push, and a change merged in that moment would be merged unjudged.
//!
//! # What counts as judged
//!
//! A merge needs a passing judgement of the commit that is merged. The
//! report commit comes after the experiment, so the head is by then not the
//! commit the experiment judged. It still counts as judged when everything
//! that differs lies in the iteration's own documents and the backlog (see
//! [`names::is_bookkeeping`]). Anything else, and all gates run again on
//! the head.

use serde_json::{Value, json};
use std::time::Duration;

use treadmill_core::{
    Concern, Disposition, Event, FailureKind, ItemStatus, MAX_ITEM_BYTES, MergeDecision,
    MergeInput, Phase, PhaseOutcome, PhaseState, StepState, Timestamp, WAIT_CHECKS, evaluate,
    set_status,
};
use treadmill_forge::{ChangeId, ChangeState, CheckState, MergeRequest, MergeResult};
use treadmill_git::Oid;

use super::{Accepted, MAX_DOC_BYTES, findings_text, judgement_text, unmet_criteria};
use crate::names::{self, BACKLOG_DIR};
use crate::ports::TakeIn;
use crate::report::{Summary, bullet_list, outcome_word};
use crate::run::{Flow, Run, clip};

/// How often a change is brought up to date with a base branch that moved
/// before it is left to a person.
pub const MAX_MERGE_ROUNDS: u32 = 3;

/// How long to leave the forge's checks alone before asking again, when
/// the engine has been waiting for `waited` already: half a minute at
/// first, then a quarter of the time waited so far, five minutes at most.
fn checks_poll_delay(waited: Duration) -> Duration {
    (waited / 4).clamp(Duration::from_secs(30), Duration::from_secs(5 * 60))
}

/// Up to ten names of checks in one line.
fn check_names(names: &[String]) -> String {
    let mut text = names
        .iter()
        .take(10)
        .map(|name| clip(name, 80))
        .collect::<Vec<_>>()
        .join(", ");
    if names.len() > 10 {
        text.push_str(&format!(" and {} more", names.len() - 10));
    }
    text
}

fn oid_of(value: &Value, field: &str) -> Option<Oid> {
    value.get(field)?.as_str()?.parse().ok()
}

/// A length of time the way a configuration file writes it: `1h`, `20m`,
/// `90s`.
fn humantime(duration: Duration) -> String {
    let seconds = duration.as_secs();
    if seconds >= 3600 && seconds.is_multiple_of(3600) {
        format!("{}h", seconds / 3600)
    } else if seconds >= 60 && seconds.is_multiple_of(60) {
        format!("{}m", seconds / 60)
    } else {
        format!("{seconds}s")
    }
}

fn snake(value: &impl serde::Serialize) -> String {
    match serde_json::to_value(value) {
        Ok(Value::String(name)) => name,
        _ => "unknown".to_owned(),
    }
}

impl Run<'_> {
    pub(crate) fn feedback(&mut self, iter: u64) -> Result<PhaseOutcome, Flow> {
        let Some(iteration) = self.iteration() else {
            return Err(Flow::failed(FailureKind::Internal, "no iteration is open"));
        };
        let passed = [Phase::Plan, Phase::Build, Phase::Experiment]
            .into_iter()
            .all(|phase| iteration.phase(phase).has_passed());
        let mut disposition = iteration.disposition;
        if disposition.is_none() {
            disposition = if passed {
                Some(self.settle(iter)?)
            } else {
                self.give_up(iter)?
            };
            if let Some(disposition) = disposition {
                self.record(&Event::ChangeDisposed { iter, disposition })?;
            }
        }

        // A branch that holds something shaped like a credential is not
        // kept, so that nobody pushes it by hand later.
        let secret = ["build.scan", "feedback.scan"].into_iter().any(|key| {
            self.done(key)
                .is_some_and(|scan| findings_text(scan).is_some())
        });
        // A branch that never got a commit has nothing on it to look at.
        let bare = self.done("build.commit").is_none()
            && self
                .done("feedback.keep")
                .is_none_or(|keep| keep["kept"] != true);
        self.step(
            iter,
            "feedback.cleanup",
            json!({"disposition": disposition.map(|disposition| snake(&disposition))}),
            |run| {
                let workspace = run.world.workspace;
                workspace.discard_tree(iter)?;
                let (remote, local) = match disposition {
                    Some(Disposition::Merged) => (true, true),
                    // The work was not taken; somebody may want to look.
                    Some(Disposition::Closed) | None => (true, secret || bare),
                    // A person decides, and needs both.
                    Some(Disposition::Escalated) => (false, false),
                };
                if remote {
                    workspace.drop_remote_branch(iter)?;
                }
                if local {
                    workspace.drop_local_branch(iter)?;
                }
                let word = |gone: bool| if gone { "deleted" } else { "kept" };
                Ok(json!({"remote_branch": word(remote), "local_branch": word(local)}))
            },
        )?;
        self.write_summary(iter);
        Ok(PhaseOutcome::Passed)
    }

    /// Whether a step that decides the change was begun and not recorded
    /// as done: an engine died while it merged or closed.
    ///
    /// The change may show as merged or closed already. That is then the
    /// engine's own doing, not a person's, and the step has to be gone
    /// through again so that its result reaches the ledger. Looking at the
    /// change first would take the engine's own act for somebody else's and
    /// leave the record without the reason.
    fn deciding(&self) -> bool {
        let begun = |key: &str| matches!(self.step_state(key), Some(StepState::Intent));
        begun("feedback.close")
            || (1..=MAX_MERGE_ROUNDS).any(|round| begun(&format!("feedback.merge.{round}")))
    }

    /// What a person did to the change while the engine was not looking.
    /// `None` when the change is open.
    fn decided_outside(&self, branch: &str) -> Result<Option<Disposition>, Flow> {
        let Some(change) = self.forge()?.find_change(branch)? else {
            return Err(Flow::failed(
                FailureKind::Internal,
                format!("the forge has no change for the branch {branch} any more"),
            ));
        };
        Ok(match change.state {
            ChangeState::Open => None,
            ChangeState::Merged { .. } => Some(Disposition::Merged),
            ChangeState::Closed { .. } => Some(Disposition::Closed),
        })
    }

    fn close(&mut self, iter: u64, id: &ChangeId, reason: &str) -> Result<Disposition, Flow> {
        let reason = clip(reason, 500);
        self.step(iter, "feedback.close", json!({"reason": reason}), |run| {
            run.forge()?.close(id, &reason)?;
            Ok(json!({"reason": reason}))
        })?;
        Ok(Disposition::Closed)
    }

    /// Hands the change to a person: it stops being a draft, and a comment
    /// says what the engine would not decide by itself.
    fn escalate(
        &mut self,
        iter: u64,
        id: &ChangeId,
        concerns: &[String],
    ) -> Result<Disposition, Flow> {
        self.step(iter, "feedback.ready", json!({}), |run| {
            run.forge()?.set_draft(id, false)?;
            Ok(json!({}))
        })?;
        let reason = clip(&concerns.join("; "), 500);
        let body = format!(
            "## Left for a person to decide\n\nThe gates passed. The engine does not merge this \
             change by itself:\n\n{}\n",
            bullet_list(concerns, 20)
        );
        self.step(iter, "feedback.comment", json!({}), |run| {
            run.forge()?
                .upsert_comment(id, &names::marker(iter, "review"), &body)?;
            Ok(json!({"reason": reason}))
        })?;
        Ok(Disposition::Escalated)
    }

    /// The way of an iteration whose three phases passed.
    fn settle(&mut self, iter: u64) -> Result<Disposition, Flow> {
        let accepted = self.accepted_plan()?;
        let branch = names::branch(iter);
        let (Some(id), Some(judged)) = (
            self.done_text("build.change", "id").map(ChangeId::new),
            self.done_oid("experiment.gates", "head"),
        ) else {
            return Err(Flow::failed(
                FailureKind::Internal,
                "the earlier phases left no change or no judged commit on record",
            ));
        };
        let base = self.base()?;

        if !self.deciding()
            && let Some(decided) = self.decided_outside(&branch)?
        {
            return Ok(decided);
        }

        self.step(
            iter,
            "feedback.tidy",
            json!({"head": judged.as_str()}),
            |run| {
                let workspace = run.world.workspace;
                workspace.ensure_tree(iter, &judged)?;
                // What the gates left lying around is not part of the change.
                let head = workspace.restore(iter)?;
                Ok(json!({"head": head.as_str()}))
            },
        )?;

        if self.done("feedback.report").is_none() && self.done("feedback.agent").is_none() {
            let within_budget = {
                let budget = &self.loaded()?.config.policy.budget;
                budget
                    .check(self.state(), self.now(), Some(Phase::Feedback))
                    .is_none()
            };
            if within_budget {
                let mut values = self.values(iter, 1)?;
                values.plan = accepted.text.trim().to_owned();
                values.experiment = self
                    .done("experiment.gates")
                    .map(judgement_text)
                    .unwrap_or_default();
                let prompt = self.render(Phase::Feedback, &values)?;
                let called = self.step(iter, "feedback.agent", json!({}), |run| {
                    run.call_agent(iter, Phase::Feedback, 1, "feedback.agent", &prompt)
                });
                match called {
                    Ok(_) => {}
                    Err(flow @ (Flow::Fatal(_) | Flow::Interrupted(_))) => return Err(flow),
                    // The look back is worth having and not worth holding
                    // up a finished change for: no waiting for a usage
                    // limit, no second try. The engine writes the report.
                    Err(_) => {}
                }
            }
        }

        self.step(iter, "feedback.report", json!({}), |run| {
            run.write_report(iter, &accepted)
        })?;

        let campaign = self.loaded()?.campaign.clone();
        let message = format!(
            "Report on iteration {iter}\n\nItem: {}\nCampaign: {campaign}\n",
            accepted.plan.item
        );
        let committed = self.step(iter, "feedback.commit", json!({}), |run| {
            let commit = run.world.workspace.commit(iter, &message)?;
            Ok(json!({"commit": commit.as_str()}))
        })?;
        let Some(head) = oid_of(&committed, "commit") else {
            return Err(Flow::failed(
                FailureKind::Internal,
                "the commit step has no commit on record",
            ));
        };
        let scan = self.step(
            iter,
            "feedback.scan",
            json!({"commit": head.as_str()}),
            |run| run.scan(&base, &head),
        )?;
        if let Some(found) = findings_text(&scan) {
            return self.close(iter, &id, &format!("{found}; the commit was not pushed"));
        }
        self.step(
            iter,
            "feedback.push",
            json!({"commit": head.as_str()}),
            |run| {
                run.world.workspace.push(iter, &head)?;
                Ok(json!({"commit": head.as_str()}))
            },
        )?;

        self.merge_rounds(iter, &accepted, &id, &branch, base, head)
    }

    /// Makes sure the report exists and marks the backlog item as done.
    /// Both go into the change, so they reach the base branch with the
    /// work or not at all.
    fn write_report(&self, iter: u64, accepted: &Accepted) -> Result<Value, Flow> {
        let workspace = self.world.workspace;
        let path = names::report_file(iter);
        let missing = workspace
            .read(iter, &path, MAX_DOC_BYTES)?
            .is_none_or(|bytes| bytes.trim_ascii().is_empty());
        if missing {
            let text = format!(
                "# Iteration {iter}: {}\n\nBacklog item: `{}`\n\nThe engine wrote this report, \
                 because no agent did.\n\n## What was judged\n\n{}\n",
                accepted.plan.title,
                accepted.plan.item,
                self.done("experiment.gates")
                    .map(judgement_text)
                    .unwrap_or_default()
            );
            workspace.write(iter, &path, text.as_bytes())?;
        }

        let item_path = format!("{BACKLOG_DIR}/{}", accepted.item_file);
        let item = match workspace.read(iter, &item_path, MAX_ITEM_BYTES)? {
            None => "missing",
            Some(bytes) => {
                let updated = String::from_utf8(bytes)
                    .ok()
                    .and_then(|text| set_status(&text, ItemStatus::Done).ok());
                match updated {
                    Some(text) => {
                        workspace.write(iter, &item_path, text.as_bytes())?;
                        "done"
                    }
                    // The head is not what it was when the plan was
                    // accepted. The file is left alone.
                    None => "unchanged",
                }
            }
        };
        // The plan stays what was accepted.
        workspace.write(iter, &names::plan_file(iter), accepted.text.as_bytes())?;
        Ok(json!({"written_by_engine": missing, "item": item}))
    }

    /// Whether a passing judgement on record covers `head`.
    fn covered(&self, iter: u64, head: &Oid) -> Result<bool, Flow> {
        let keys = std::iter::once("experiment.gates".to_owned())
            .chain((1..=MAX_MERGE_ROUNDS).map(|round| format!("feedback.gates.{round}")));
        for key in keys {
            let Some(judged) = self.done(&key) else {
                continue;
            };
            if judged["verdict"].as_str() != Some("pass") || !unmet_criteria(judged).is_empty() {
                continue;
            }
            let Some(commit) = oid_of(judged, "head") else {
                continue;
            };
            if commit == *head {
                return Ok(true);
            }
            let only_books = self
                .world
                .workspace
                .diff(&commit, head)?
                .iter()
                .all(|changed| {
                    !changed.nested_repository && names::is_bookkeeping(&changed.path, iter)
                });
            if only_books {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Asks the forge what its own checks say about the change, until they
    /// say something final or `merge.ci_timeout` has passed. The result
    /// has a `state`: `passed`, `failed` or `timed_out`.
    fn await_checks(
        &mut self,
        iter: u64,
        id: &ChangeId,
        round: u32,
        head: &Oid,
    ) -> Result<Value, Flow> {
        let timeout = self.loaded()?.config.merge.ci_timeout;
        // The clock of the wait starts with the first look, and the ledger
        // is where a later tick finds out when that was.
        let started = self.step(
            iter,
            &format!("feedback.checks.{round}.start"),
            json!({"head": head.as_str()}),
            |run| Ok(json!({"since": run.now().to_rfc3339()})),
        )?;
        let Some(since) = started["since"]
            .as_str()
            .and_then(|text| Timestamp::parse_rfc3339(text).ok())
        else {
            return Err(Flow::failed(
                FailureKind::Internal,
                "the wait for the forge's checks has no start on record",
            ));
        };
        self.step(
            iter,
            &format!("feedback.checks.{round}"),
            json!({"head": head.as_str()}),
            |run| {
                let summary = run.forge()?.checks(id)?;
                let state = summary.state();
                match state {
                    CheckState::Passed => {
                        return Ok(json!({"state": "passed", "checks": summary.passed.len()}));
                    }
                    CheckState::Failed => {
                        return Ok(json!({
                            "state": "failed",
                            "failed": check_names(&summary.failed),
                        }));
                    }
                    CheckState::Pending | CheckState::None => {}
                }
                let now = run.now();
                let waited = Duration::from_micros(
                    u64::try_from(now.as_micros().saturating_sub(since.as_micros())).unwrap_or(0),
                );
                let what = if state == CheckState::None {
                    "no check has reported on the commit".to_owned()
                } else {
                    format!("still running: {}", check_names(&summary.pending))
                };
                if waited >= timeout {
                    let hint = if state == CheckState::None {
                        "; if the repository has no checks, set merge.require_ci = false"
                    } else {
                        ""
                    };
                    return Ok(json!({
                        "state": "timed_out",
                        "concern": format!(
                            "the forge's checks did not finish within {} ({what}){hint}",
                            humantime(timeout)
                        ),
                    }));
                }
                let delay = checks_poll_delay(waited).min(timeout - waited);
                Err(Flow::Wait {
                    until: now.checked_add(delay),
                    reason: WAIT_CHECKS,
                    note: clip(
                        &format!(
                            "waiting for the forge's checks on {}: {what}",
                            head.short(12)
                        ),
                        crate::run::MAX_NOTE_BYTES,
                    ),
                })
            },
        )
    }

    fn merge_rounds(
        &mut self,
        iter: u64,
        accepted: &Accepted,
        id: &ChangeId,
        branch: &str,
        mut base: Oid,
        mut head: Oid,
    ) -> Result<Disposition, Flow> {
        let campaign = self.loaded()?.campaign.clone();
        let message = format!(
            "{} (iteration {iter})\n\n{}\n\nItem: {}\nCampaign: {campaign}\n",
            accepted.plan.title,
            accepted.plan.rationale.trim(),
            accepted.plan.item
        );

        for round in 1..=MAX_MERGE_ROUNDS {
            let merge_key = format!("feedback.merge.{round}");
            // A round whose merge is on record or under way has had its
            // look at the change; looking again would only see the merge.
            if self.step_state(&merge_key).is_none()
                && !self.deciding()
                && let Some(decided) = self.decided_outside(branch)?
            {
                return Ok(decided);
            }

            if !self.covered(iter, &head)? {
                let part = format!("feedback/gates.{round}");
                let key = format!("feedback.gates.{round}");
                let judged = self.step(iter, &key, json!({"head": head.as_str()}), |run| {
                    run.judge(iter, Phase::Feedback, &part, &key, &head, accepted)
                })?;
                if judged["verdict"].as_str() != Some("pass") {
                    return self.close(
                        iter,
                        id,
                        &format!(
                            "the gates did not pass on the final commit: {}",
                            judged["gates"].as_str().unwrap_or("").replace('\n', "; ")
                        ),
                    );
                }
                // The plan's criteria are judged on the commit that would
                // be merged, as the gates are: the look back, or a base
                // branch that was taken in, can undo what the experiment
                // found in place.
                let unmet = unmet_criteria(&judged);
                if !unmet.is_empty() {
                    return self.close(
                        iter,
                        id,
                        &format!(
                            "the plan's acceptance criteria are not met on the final commit: {}",
                            unmet.join(", ")
                        ),
                    );
                }
            }

            let policy = self.step(
                iter,
                &format!("feedback.policy.{round}"),
                json!({"base": base.as_str(), "head": head.as_str()}),
                |run| {
                    let held = run
                        .forge()?
                        .find_change(branch)?
                        .is_some_and(|change| change.held);
                    let changed = run.world.workspace.diff(&base, &head)?;
                    let paths: Vec<_> = changed
                        .iter()
                        .map(crate::ports::Changed::as_policy_input)
                        .collect();
                    let decision = evaluate(
                        &run.loaded()?.config.merge,
                        &MergeInput {
                            gates_passed: true,
                            paths: &paths,
                            held,
                        },
                    );
                    let concerns: Vec<String> = match &decision {
                        MergeDecision::Escalate { concerns } => {
                            concerns.iter().map(ToString::to_string).collect()
                        }
                        _ => Vec::new(),
                    };
                    Ok(json!({
                        "head": head.as_str(),
                        "decision": decision.name(),
                        "concerns": concerns,
                    }))
                },
            )?;
            match policy["decision"].as_str() {
                Some("merge") => {}
                Some("escalate") => {
                    let concerns: Vec<String> = policy["concerns"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|concern| concern.as_str().map(str::to_owned))
                        .collect();
                    return self.escalate(iter, id, &concerns);
                }
                _ => return self.close(iter, id, "the merge policy rejected the change"),
            }

            self.step(iter, "feedback.ready", json!({}), |run| {
                run.forge()?.set_draft(id, false)?;
                Ok(json!({}))
            })?;
            if self.loaded()?.config.merge.require_ci {
                let checked = self.await_checks(iter, id, round, &head)?;
                match checked["state"].as_str() {
                    Some("passed") => {}
                    Some("failed") => {
                        return self.close(
                            iter,
                            id,
                            &format!(
                                "the forge's checks failed on the final commit: {}",
                                checked["failed"].as_str().unwrap_or("")
                            ),
                        );
                    }
                    _ => {
                        return self.escalate(
                            iter,
                            id,
                            &[checked["concern"]
                                .as_str()
                                .unwrap_or("the forge's checks did not finish in time")
                                .to_owned()],
                        );
                    }
                }
            }
            let merged = self.step(iter, &merge_key, json!({"head": head.as_str()}), |run| {
                // The policy looked at the hold once, and its answer is on
                // record. This step can be done again much later, after a
                // failure and a wait, and a person may have put the change
                // on hold in between. A change that is merged already is
                // past holding: the forge answers for it below.
                let held_now = run
                    .forge()?
                    .find_change(branch)?
                    .is_some_and(|change| change.held && matches!(change.state, ChangeState::Open));
                if held_now {
                    return Ok(json!({"result": "held"}));
                }
                let request = MergeRequest {
                    expected_head: head.clone(),
                    message: message.clone(),
                };
                Ok(match run.forge()?.merge(id, &request)? {
                    MergeResult::Merged { commit } => json!({
                        "result": "merged",
                        "commit": commit.as_ref().map(Oid::as_str),
                    }),
                    MergeResult::Behind { base } => {
                        json!({"result": "behind", "base": base.as_str()})
                    }
                    MergeResult::HeadMoved { actual } => json!({
                        "result": "head_moved",
                        "actual": actual.as_ref().map(Oid::as_str),
                    }),
                    MergeResult::NotMergeable { reason } => {
                        json!({"result": "not_mergeable", "reason": clip(&reason, 300)})
                    }
                })
            })?;
            match merged["result"].as_str() {
                Some("merged") => return Ok(Disposition::Merged),
                Some("behind") if round < MAX_MERGE_ROUNDS => {}
                Some("behind") => {
                    return self.escalate(
                        iter,
                        id,
                        &[format!(
                            "the base branch moved {MAX_MERGE_ROUNDS} times while this change \
                             was being merged"
                        )],
                    );
                }
                Some("head_moved") => {
                    return self.escalate(
                        iter,
                        id,
                        &["somebody else pushed to the branch of this change".to_owned()],
                    );
                }
                Some("held") => {
                    return self.escalate(iter, id, &[Concern::Held.to_string()]);
                }
                _ => {
                    return self.escalate(
                        iter,
                        id,
                        &[format!(
                            "the forge would not merge it: {}",
                            merged["reason"].as_str().unwrap_or("no reason given")
                        )],
                    );
                }
            }

            let Some(moved) = oid_of(&merged, "base") else {
                return Err(Flow::failed(
                    FailureKind::Internal,
                    "the forge reported a base branch that moved, without saying where to",
                ));
            };
            let sync_message =
                format!("Take in the base branch\n\nIteration: {iter}\nCampaign: {campaign}\n");
            let synced = self.step(
                iter,
                &format!("feedback.sync.{round}"),
                json!({"base": moved.as_str()}),
                |run| {
                    let workspace = run.world.workspace;
                    // The forge names the commit the base branch is at. The
                    // repository holds that commit only once it was
                    // fetched, and a forge that is a service elsewhere
                    // fetches nothing for the engine.
                    workspace.fetch_base()?;
                    workspace.ensure_tree(iter, &head)?;
                    // The branch may be further than `head` already: an
                    // engine that died in this step had taken the base in.
                    let at = workspace.restore(iter)?;
                    let (result, now) = match workspace.take_in(iter, &moved, &sync_message)? {
                        TakeIn::Conflict { paths } => {
                            return Ok(json!({
                                "result": "conflict",
                                "paths": paths
                                    .iter()
                                    .take(20)
                                    .map(|path| clip(path, 200))
                                    .collect::<Vec<_>>(),
                            }));
                        }
                        TakeIn::UpToDate => ("up_to_date", at),
                        TakeIn::Merged { commit } => ("merged", commit),
                    };
                    workspace.push(iter, &now)?;
                    Ok(json!({"result": result, "head": now.as_str()}))
                },
            )?;
            if synced["result"].as_str() == Some("conflict") {
                let paths: Vec<&str> = synced["paths"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .collect();
                return self.close(
                    iter,
                    id,
                    &format!(
                        "the base branch moved, and the change conflicts with it in: {}",
                        paths.join(", ")
                    ),
                );
            }
            let Some(new_head) = oid_of(&synced, "head") else {
                return Err(Flow::failed(
                    FailureKind::Internal,
                    "taking in the base branch left no head on record",
                ));
            };
            head = new_head;
            base = moved;
        }
        // The loop returns from its last round in every branch.
        self.escalate(
            iter,
            id,
            &["the change could not be merged in the rounds allowed".to_owned()],
        )
    }

    /// The way of an iteration with a phase that failed: an open change is
    /// closed, and what was built is put aside.
    fn give_up(&mut self, iter: u64) -> Result<Option<Disposition>, Flow> {
        let branch = names::branch(iter);
        let why = self.failure_line();
        let disposition = match self.forge()?.find_change(&branch)? {
            None => None,
            Some(change) => match change.state {
                ChangeState::Merged { .. } => Some(Disposition::Merged),
                ChangeState::Open => Some(self.close(iter, &change.id, &why)?),
                ChangeState::Closed { .. } => {
                    // Closed by a dead engine that could not write it down,
                    // or by a person. The record is completed in the first
                    // case.
                    if matches!(self.step_state("feedback.close"), Some(StepState::Intent)) {
                        self.close(iter, &change.id, &why)?;
                    }
                    Some(Disposition::Closed)
                }
            },
        };

        let secret = self
            .done("build.scan")
            .is_some_and(|scan| findings_text(scan).is_some());
        // Work that reached a commit is on the branch already; what is in
        // the tree beyond it was left by the gates.
        let committed = self.done("build.commit").is_some();
        if !secret
            && !committed
            && let Some(base) = self.done_oid("plan.tree", "base")
        {
            let message = format!(
                "Unfinished work of iteration {iter} (not merged)\n\n{}\n",
                clip(&why, 300)
            );
            self.step(iter, "feedback.keep", json!({}), |run| {
                let workspace = run.world.workspace;
                if workspace.head(iter)?.is_none() {
                    return Ok(json!({"kept": false}));
                }
                workspace.ensure_tree(iter, &base)?;
                let commit = workspace.commit(iter, &message)?;
                // With nothing in the tree the branch is still where it
                // started, and there is nothing on it to keep.
                Ok(json!({"kept": commit != base, "commit": commit.as_str()}))
            })?;
        }
        Ok(disposition)
    }

    /// The first phase that failed and why, in one line.
    fn failure_line(&self) -> String {
        let Some(iteration) = self.iteration() else {
            return String::new();
        };
        for phase in [Phase::Plan, Phase::Build, Phase::Experiment] {
            if let PhaseState::Finished {
                outcome: PhaseOutcome::Failed { reason, detail },
                ..
            } = iteration.phase(phase)
            {
                return if detail.is_empty() {
                    format!("the {phase} phase failed: {}", snake(reason))
                } else {
                    format!("the {phase} phase failed: {} ({detail})", snake(reason))
                };
            }
        }
        String::new()
    }

    /// Leaves a summary of the iteration in the state directory, for the
    /// planners of later iterations and for people. A summary that cannot
    /// be written is not worth failing for.
    fn write_summary(&self, iter: u64) {
        let Some(iteration) = self.iteration() else {
            return;
        };
        let outcome = iteration.derive_outcome();
        let mut detail = self.failure_line();
        if detail.is_empty() {
            detail = ["feedback.close", "feedback.comment"]
                .into_iter()
                .find_map(|key| self.done_text(key, "reason"))
                .unwrap_or_default()
                .to_owned();
        }
        let summary = Summary {
            iter,
            item: self.done_text("plan.accept", "item").map(str::to_owned),
            title: self.done_text("plan.accept", "title").map(str::to_owned),
            outcome: outcome_word(outcome).to_owned(),
            detail: clip(&detail, 300),
        };
        let host = self.world.host;
        if let Ok(bytes) = serde_json::to_vec_pretty(&summary) {
            let _ = host.write_record(&names::summary_file(iter), &bytes);
        }

        let mut report = format!("# Iteration {iter}: {}\n\n", outcome_word(outcome));
        if let (Some(item), Some(title)) = (&summary.item, &summary.title) {
            report.push_str(&format!("{title} (backlog item `{item}`)\n\n"));
        }
        if !summary.detail.is_empty() {
            report.push_str(&format!("{}\n\n", summary.detail));
        }
        report.push_str("## Phases\n\n");
        for phase in Phase::ALL {
            let state = match iteration.phase(phase) {
                PhaseState::Pending => "pending".to_owned(),
                // Only the phase that writes this can still be running.
                PhaseState::Running { attempt, .. } => {
                    format!("wrote this report (attempt {attempt})")
                }
                PhaseState::Skipped { reason } => format!("skipped ({reason})"),
                PhaseState::Finished {
                    outcome: PhaseOutcome::Passed,
                    attempts,
                } => format!("passed (attempt {attempts})"),
                PhaseState::Finished {
                    outcome: PhaseOutcome::Failed { reason, detail },
                    ..
                } if detail.is_empty() => format!("failed: {}", snake(reason)),
                PhaseState::Finished {
                    outcome: PhaseOutcome::Failed { reason, detail },
                    ..
                } => format!("failed: {} ({detail})", snake(reason)),
            };
            report.push_str(&format!("- {phase}: {state}\n"));
        }
        for key in ["experiment.gates", "feedback.gates.1"] {
            if let Some(judged) = self.done(key) {
                report.push_str(&format!("\n## {key}\n\n{}\n", judgement_text(judged)));
            }
        }
        let _ = host.write_record(&names::run_report_file(iter), report.as_bytes());
    }
}
