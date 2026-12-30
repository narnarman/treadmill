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
//! feedback.sync.0      what has reached the base branch since the plan is
//!                      taken into the branch
//! feedback.push
//! then, up to three rounds:
//!   feedback.gates.<r>   all gates, when the head is not covered by a
//!                        judgement that is on record
//!   feedback.policy.<r>  merge, leave to a person, or close
//!   feedback.ready       the change is no longer a draft
//!   feedback.checks.<r>  the forge's own checks have passed on the head
//!                        (only with `merge.require_ci`)
//!   (a look at whether the campaign was asked to rest: see
//!   `crate::steering`)
//!   feedback.merge.<r>   the forge merges, or says why not
//!   feedback.sync.<r>    the base branch moved: it is taken into the
//!                        branch, and the next round judges the result
//! ```
//!
//! # Several lanes
//!
//! With several lanes the base branch usually has moved by the time an
//! iteration gets here, because another one was merged. So the base branch
//! is taken in before the first look at the final commit, and not only
//! after the forge has refused it: the gates and the forge's checks then
//! run once, on what would be merged. A change that conflicts with the base
//! branch is still put to the policy first, because a change that is a
//! person's to decide is not the engine's to close.
//!
//! Only one iteration is in this phase at a time, but while one waits for
//! the forge's checks another may be merged. That is allowed once: an
//! iteration that was sent back because the base branch moved
//! holds the line until it is done ([`holds_the_line`]). Otherwise the one
//! with the slowest checks would be overtaken until its rounds are used up.
//!
//! A change that is closed because of what came in ahead of it says so in
//! `feedback.close` (`outrun`). When it was the campaign's own work that
//! came in, that is no failure: see [`IterationState::came_second`].
//!
//! # After a phase that failed
//!
//! There is nothing to merge:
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
//! # After the merge
//!
//! A merge puts one commit on the base branch, and the engine answers for
//! what that commit holds. Usually it holds exactly what the gates passed
//! on, and then there is nothing to do. It holds something else when the
//! forge joined the change with a base branch that had moved in the moment
//! between the engine's look and the merge. Nobody has judged that content,
//! so the engine does, on the commit that landed:
//!
//! ```text
//! feedback.verify          the merged commit holds what was judged, or the
//!                          gates run on it now
//! when they fail:
//!   feedback.revert.push     one commit that puts back what the base branch
//!                            held before the merge, on a branch of its own
//!   feedback.revert.change   that branch is proposed
//!   feedback.revert.checks   the forge's own checks (with `merge.require_ci`)
//!   feedback.revert.merge    the forge merges it (with `merge.auto_revert`)
//! ```
//!
//! The undoing is the exact inverse of the engine's merge and nothing
//! else, so it is made only while that merge is still the last commit of
//! the base branch. When somebody has built on it since, putting back the
//! old content would throw their work away, and the engine does not guess
//! at a three-way undoing of its own: it says what it found and the
//! campaign pauses ([`Disposition::Broken`]). A merge that was undone
//! counts as a failed iteration ([`Disposition::Reverted`]). An undoing
//! that the engine may not merge, or cannot, waits for a person like any
//! change that is left to one.
//!
//! Once the merge is on record, the iteration does not end without a word
//! on what became of it. A step that fails for good before the merge ends
//! the phase and leaves the change open, for a person. After the merge
//! nothing is open, and an iteration without that word would count as one
//! that left the base branch alone: the next would start on a base branch
//! that fails the gates, or that nobody has looked at. So a step that fails
//! for good here is written down (`feedback.gave_up`), and the iteration
//! ends by what the records say was reached, which is
//! [`Disposition::Broken`] unless the gates passed or the undoing got as
//! far as a change. The tick does the same for a phase it closes without
//! running it, after too many deaths ([`Run::left_by_merge`]).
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

use serde_json::{Map, Value, json};
use std::time::Duration;

use treadmill_core::{
    BacklogItem, CLOSE_STEP, CampaignState, Concern, Disposition, Event, FailureKind, ItemSource,
    ItemStatus, IterationState, MAX_ITEM_BYTES, MergeDecision, MergeInput, MetricConfig,
    PathChange, Phase, PhaseOutcome, PhaseState, STANDING_FIELD, Standing, StepState, Timestamp,
    WAIT_CHECKS, evaluate, refuse_duplicate, set_source, set_status,
};
use treadmill_forge::{
    ChangeId, ChangeSpec, ChangeState, CheckState, Forge as _, ForgeError, MergeRequest,
    MergeResult,
};
use treadmill_git::Oid;

use super::{
    Accepted, Judging, MAX_DOC_BYTES, findings_text, judgement_text, let_through, metric_problems,
    refused_text, unmet_criteria,
};
use crate::names::{self, BACKLOG_DIR};
use crate::ports::TakeIn;
use crate::report::{Summary, bullet_list, failure_excerpt, gate_lines, outcome_word};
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

/// The step that notes that a step after the merge failed for good, and
/// what the iteration ends as because of it.
const GAVE_UP: &str = "feedback.gave_up";

/// The step that takes in the base branch before the final commit is
/// judged.
const CATCH_UP_STEP: &str = "feedback.sync.0";

/// The steps that follow a merge, in the order they are gone through.
const AFTER_MERGE: [&str; 7] = [
    "feedback.verify",
    "feedback.revert.push",
    "feedback.revert.change",
    "feedback.revert.checks.start",
    "feedback.revert.checks",
    "feedback.revert.merge",
    "feedback.comment",
];

/// How much of a plan's title goes into the first line of a commit
/// message, in bytes. With the words around it the line stays within
/// [`treadmill_forge::MAX_SUBJECT_BYTES`], which a forge keeps as it is.
const MAX_TITLE_BYTES: usize = 200;

/// The first line of the message the engine gives the one commit of its
/// merge. The engine knows its own merge by it afterwards.
fn merge_subject(iter: u64, title: &str) -> String {
    format!("{} (iteration {iter})", clip(title.trim(), MAX_TITLE_BYTES))
}

/// The first line of the message of the commit that undoes that merge,
/// and the title of the change that proposes it.
fn revert_subject(iter: u64, title: &str) -> String {
    format!(
        "Revert \"{}\" (iteration {iter})",
        clip(title.trim(), MAX_TITLE_BYTES)
    )
}

/// What the gates found on the base branch after a merge, in one line,
/// from the result of the step that ran them.
fn broke_text(verified: &Value) -> String {
    let gates = verified["gates"].as_str().unwrap_or("").trim();
    clip(
        &format!(
            "the gates did not pass on the base branch with the merged change ({})",
            gates.replace('\n', "; ")
        ),
        400,
    )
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

/// The steps in which the engine asked the forge to merge the change of an
/// iteration, as far as there are any.
fn merge_steps(iteration: &IterationState) -> impl Iterator<Item = &StepState> {
    (1..=MAX_MERGE_ROUNDS)
        .filter_map(|round| iteration.steps.get(&format!("feedback.merge.{round}")))
}

/// The result of the merge step that merged the change, when one did.
fn own_merge(iteration: &IterationState) -> Option<&Value> {
    merge_steps(iteration).find_map(|step| match step {
        StepState::Done { result } if result["result"].as_str() == Some("merged") => Some(result),
        _ => None,
    })
}

/// Whether a request to merge the change was begun and what became of it is
/// not on record.
fn deciding_merge(iteration: &IterationState) -> bool {
    merge_steps(iteration).any(|step| matches!(step, StepState::Intent | StepState::Failed { .. }))
}

/// Whether the engine has asked the forge to merge the change of an open
/// iteration, as far as the ledger can say: a merge of its own is on
/// record, or a request for one was begun and what became of it is not.
/// What follows from there is the look at what the merge left on the base
/// branch, and that is not put off for a request to rest.
pub(crate) fn merge_was_asked_for(iteration: &IterationState) -> bool {
    own_merge(iteration).is_some() || deciding_merge(iteration)
}

/// Whether the change of an open iteration was sent back once because the
/// base branch had moved, and nothing has become of it yet.
fn was_overtaken(iteration: &IterationState) -> bool {
    iteration.disposition.is_none()
        && merge_steps(iteration).any(|step| {
            matches!(step, StepState::Done { result }
                if result["result"].as_str() == Some("behind"))
        })
}

/// The open iteration that has asked the forge to merge its change and has
/// not said yet that the base branch is sound with it.
pub(crate) fn landing(state: &CampaignState) -> Option<u64> {
    state
        .open
        .values()
        .find(|iteration| {
            merge_was_asked_for(iteration)
                && matches!(
                    iteration.disposition,
                    None | Some(Disposition::Escalated | Disposition::Broken)
                )
        })
        .map(|iteration| iteration.iter)
}

/// The open iteration that no other may get ahead of on the way to the
/// base branch, when there is one: the one whose merge is not over, or else
/// the one that was sent back already because the base branch had moved.
/// There is one answer, so two iterations never stand back for each other.
#[must_use]
pub fn holds_the_line(state: &CampaignState) -> Option<u64> {
    landing(state).or_else(|| {
        state
            .open
            .values()
            .find(|iteration| was_overtaken(iteration))
            .map(|iteration| iteration.iter)
    })
}

/// A change on its way to the base branch.
struct Candidate {
    /// The commit of the base branch it is judged against.
    base: Oid,
    /// The commit that would be merged.
    head: Oid,
    /// Whether `head` took in work the experiment has not seen.
    joined: bool,
    /// Why the change cannot be merged onto `base`, when it cannot.
    clash: Option<String>,
}

/// Merges the commit `base`, which the repository holds, into the branch of
/// the iteration, whose last commit on record is `head`. The branch may be
/// further than that already: an engine that died in this step had taken
/// the base in.
fn take_in(
    run: &Run<'_, '_>,
    iter: u64,
    head: &Oid,
    base: &Oid,
    message: &str,
) -> Result<Value, Flow> {
    let workspace = run.world.workspace;
    workspace.ensure_tree(iter, head)?;
    let at = workspace.restore(iter)?;
    let (result, now) = match workspace.take_in(iter, base, message)? {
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
        TakeIn::UpToDate if at == *head => ("up_to_date", at),
        TakeIn::UpToDate => ("merged", at),
        TakeIn::Merged { commit } => ("merged", commit),
    };
    Ok(json!({"result": result, "head": now.as_str()}))
}

/// What the result of a step that took in the base branch says about a
/// conflict.
fn clash(synced: &Value) -> Option<String> {
    (synced["result"].as_str() == Some("conflict")).then(|| {
        let paths: Vec<&str> = synced["paths"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        format!(
            "the base branch moved, and the change conflicts with it in: {}",
            paths.join(", ")
        )
    })
}

impl Run<'_, '_> {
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
        // The change is in the base branch by the engine's own merge.
        let landed = self.own_merge().is_some();
        // A revert branch may be at the remote, even when the step that
        // pushes it never got to say so.
        let reverting = self.step_state("feedback.revert.push").is_some();
        self.step(
            iter,
            "feedback.cleanup",
            json!({"disposition": disposition.map(|disposition| snake(&disposition))}),
            |run| {
                let workspace = run.world.workspace;
                workspace.discard_tree(iter)?;
                let (remote, local) = match disposition {
                    // The work is on the base branch, or was: its history
                    // is there either way.
                    Some(Disposition::Merged | Disposition::Reverted | Disposition::Broken) => {
                        (true, true)
                    }
                    // The work was not taken; somebody may want to look.
                    Some(Disposition::Closed) | None => (true, secret || bare),
                    // A person decides, and needs both. After a merge the
                    // decision is about the change that undoes it, and the
                    // merged branch is of no more use.
                    Some(Disposition::Escalated) => (landed, landed),
                };
                if remote {
                    workspace.drop_remote_branch(iter)?;
                }
                if local {
                    workspace.drop_local_branch(iter)?;
                }
                let word = |gone: bool| if gone { "deleted" } else { "kept" };
                let mut result =
                    json!({"remote_branch": word(remote), "local_branch": word(local)});
                if reverting {
                    // The undoing stays only while a person decides about it.
                    let gone = disposition != Some(Disposition::Escalated);
                    if gone {
                        workspace.drop_revert_branch(iter)?;
                    }
                    result["revert_branch"] = json!(word(gone));
                }
                // Housekeeping, so that a campaign of ten thousand
                // iterations is not ten thousand times the files of one.
                // It is no part of what the iteration did: a failure here
                // is tried again after the next iteration.
                if workspace.tidy().unwrap_or(false) {
                    result["repository"] = json!("packed");
                }
                let kept = u64::from(run.loaded()?.config.run_files_kept);
                if kept > 0 {
                    // An older iteration may still be at work in another
                    // lane.
                    let oldest = run.state().open.keys().next().copied().unwrap_or(iter);
                    let before = (iter + 1).saturating_sub(kept).min(oldest);
                    let forgotten = run.world.host.forget_runs(before).unwrap_or(0);
                    if forgotten > 0 {
                        result["run_files_forgotten"] = json!(forgotten);
                    }
                }
                Ok(result)
            },
        )?;
        self.write_summary(iter);
        Ok(PhaseOutcome::Passed)
    }

    /// Whether a step that decides the change was begun and not recorded
    /// as done: an engine died while it closed or merged, or was told that
    /// its request to merge failed.
    ///
    /// The change may show as merged or closed already. That is then the
    /// engine's own doing, not a person's, and the step has to be gone
    /// through again so that its result reaches the ledger. Looking at the
    /// change first would take the engine's own act for somebody else's:
    /// the record would be left without the reason, and a merge without
    /// the look at what it left on the base branch.
    ///
    /// A request to merge that failed counts as begun, because a failure
    /// says nothing about whether the request arrived: the forge may have
    /// merged and its answer been lost on the way. A request to close that
    /// failed does not. Whatever closed the change, the iteration ends the
    /// same way, and going through the step again would fail for good on a
    /// change a person merged in the meantime.
    fn deciding(&self) -> bool {
        matches!(self.step_state("feedback.close"), Some(StepState::Intent))
            || self.deciding_merge()
    }

    /// Whether a request to merge the change was begun and what became of
    /// it is not on record.
    fn deciding_merge(&self) -> bool {
        self.iteration().is_some_and(deciding_merge)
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
        self.step(iter, CLOSE_STEP, json!({"reason": reason}), |run| {
            run.forge()?.close(id, &reason)?;
            Ok(json!({"reason": reason}))
        })?;
        Ok(Disposition::Closed)
    }

    /// Closes a change whose work had passed, because of what has reached
    /// the base branch since, and says so in the result of the step.
    fn close_outrun(
        &mut self,
        iter: u64,
        id: &ChangeId,
        reason: &str,
    ) -> Result<Disposition, Flow> {
        let reason = clip(reason, 500);
        self.step(iter, CLOSE_STEP, json!({"reason": reason}), |run| {
            run.forge()?.close(id, &reason)?;
            Ok(json!({"reason": reason, "outrun": true}))
        })?;
        Ok(Disposition::Closed)
    }

    /// Closes a change that did not pass on its final commit.
    fn turn_down(
        &mut self,
        iter: u64,
        id: &ChangeId,
        joined: bool,
        reason: &str,
    ) -> Result<Disposition, Flow> {
        if joined {
            self.close_outrun(iter, id, reason)
        } else {
            self.close(iter, id, reason)
        }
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
            let mut result = json!({"reason": reason});
            run.flag(id, &mut result)?;
            Ok(result)
        })?;
        Ok(Disposition::Escalated)
    }

    /// Marks a change that is left to a person, so that people find it
    /// among the others, and notes in the result of the step whether that
    /// worked. A forge that does not let the engine mark changes holds
    /// nothing up: the comment says what there is to say. A forge that
    /// cannot be reached fails the step like any other, and the step is
    /// done again.
    fn flag(&self, id: &ChangeId, result: &mut Value) -> Result<(), Flow> {
        match self.forge()?.flag(id) {
            Ok(()) => result["flagged"] = json!(true),
            Err(ForgeError::Refused { status, reason }) => {
                result["flagged"] = json!(false);
                result["not_flagged"] =
                    json!(clip(&format!("the forge answered {status}: {reason}"), 300));
            }
            Err(other) => return Err(other.into()),
        }
        Ok(())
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

        // The engine merged the change in an earlier tick and was let go of,
        // or died, on its way through what follows a merge. That goes on
        // where it stopped. The change shows as merged by now, and taking
        // that for a person's doing would end the iteration without the
        // look at what the merge left on the base branch.
        if let Some(merged) = self.own_merge().cloned() {
            return self.after_merge(iter, &accepted, &id, &merged);
        }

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
                    .check(self.state(), self.now(), iter, Phase::Feedback)
                    .is_none()
            };
            if within_budget {
                let mut values = self.values(iter, 1)?;
                values.build = self.build_story();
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
            let commit = run.world.workspace.commit(iter, &judged, &message)?;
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
        if let Some(found) = findings_text(&scan).or_else(|| refused_text(&scan)) {
            return self.close(iter, &id, &format!("{found}; the commit was not pushed"));
        }
        let candidate = self.catch_up(iter, base, head)?;
        let head = candidate.head.clone();
        self.step(
            iter,
            "feedback.push",
            json!({"commit": head.as_str()}),
            |run| {
                run.world.workspace.push(iter, &head)?;
                Ok(json!({"commit": head.as_str()}))
            },
        )?;

        self.merge_rounds(iter, &accepted, &id, &branch, candidate)
    }

    /// Takes what has reached the base branch since the plan into the
    /// branch, before the final commit is judged. A conflict leaves the
    /// branch as it is.
    fn catch_up(&mut self, iter: u64, base: Oid, head: Oid) -> Result<Candidate, Flow> {
        // An engine that did not know this step may have pushed the branch,
        // and what follows is on record for that commit.
        if self.step_state(CATCH_UP_STEP).is_none() && self.step_state("feedback.push").is_some() {
            return Ok(Candidate {
                base,
                head,
                joined: false,
                clash: None,
            });
        }
        let message = self.sync_message(iter)?;
        let synced = self.step(iter, CATCH_UP_STEP, json!({"head": head.as_str()}), |run| {
            let workspace = run.world.workspace;
            let now = match workspace.fetch_base()? {
                Some(now) if now != base => now,
                _ => {
                    return Ok(json!({
                        "result": "up_to_date",
                        "base": base.as_str(),
                        "head": head.as_str(),
                    }));
                }
            };
            let mut synced = take_in(run, iter, &head, &now, &message)?;
            synced["base"] = json!(now.as_str());
            Ok(synced)
        })?;
        let clash = clash(&synced);
        if clash.is_some() {
            return Ok(Candidate {
                base,
                head,
                joined: false,
                clash,
            });
        }
        let (Some(base), Some(head)) = (oid_of(&synced, "base"), oid_of(&synced, "head")) else {
            return Err(Flow::failed(
                FailureKind::Internal,
                "taking in the base branch left no commit on record",
            ));
        };
        Ok(Candidate {
            base,
            head,
            joined: synced["result"].as_str() == Some("merged"),
            clash: None,
        })
    }

    fn sync_message(&self, iter: u64) -> Result<String, Flow> {
        Ok(format!(
            "Take in the base branch\n\nIteration: {iter}\nCampaign: {}\n",
            self.loaded()?.campaign
        ))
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
        let (sources, repeated) = self.tidy_backlog(iter)?;
        // The plan stays what was accepted.
        workspace.write(iter, &names::plan_file(iter), accepted.text.as_bytes())?;
        Ok(json!({
            "written_by_engine": missing,
            "item": item,
            "sources": sources,
            "repeated": repeated,
        }))
    }

    /// Writes into the backlog items that this iteration's agents added
    /// where they come from, and puts it back in those they changed.
    /// A new one that says the same as an item that is there already is
    /// marked as dropped, so that no later iteration takes it up. Returns
    /// the files whose source it had to correct, and the files it dropped.
    ///
    /// The source decides what is worked on first, and an item without one
    /// counts as a person's. What an agent thought of is not, whatever the
    /// agent says.
    fn tidy_backlog(&self, iter: u64) -> Result<(Vec<String>, Vec<String>), Flow> {
        let workspace = self.world.workspace;
        let base = self.base()?;
        let tree = workspace.snapshot(iter)?;
        let prefix = format!("{BACKLOG_DIR}/");
        let source_of = |bytes: Vec<u8>| {
            let text = String::from_utf8(bytes).ok()?;
            let (item, _) = BacklogItem::parse(&text).ok()?;
            Some((item.id, item.source))
        };
        let mut before = Vec::new();
        let mut written = Vec::new();
        for changed in workspace.diff(&base, &tree)? {
            if !changed.path.starts_with(&prefix) {
                continue;
            }
            if changed.change != PathChange::Added {
                before.extend(workspace.file_at(&base, &changed.path)?.and_then(source_of));
            }
            if changed.change != PathChange::Deleted {
                written.push(changed.path);
            }
        }
        let mut corrected = Vec::new();
        let mut added = Vec::new();
        for path in written {
            let text = workspace
                .read(iter, &path, MAX_ITEM_BYTES)?
                .and_then(|bytes| String::from_utf8(bytes).ok());
            let Some(text) = text else {
                continue;
            };
            // What is no valid item cannot be chosen, and is left alone.
            let Ok((item, _)) = BacklogItem::parse(&text) else {
                continue;
            };
            let known = before.iter().find(|(id, _)| *id == item.id);
            let source = known.map_or(ItemSource::Ideation, |(_, source)| *source);
            let mut text = text;
            match set_source(&text, source) {
                Ok(edited) if edited != text => {
                    workspace.write(iter, &path, edited.as_bytes())?;
                    corrected.push(path.clone());
                    text = edited;
                }
                _ => {}
            }
            if known.is_none() {
                added.push((path, item, text));
            }
        }

        let mut repeated = Vec::new();
        if !added.is_empty() {
            let mut there = self.backlog_at(iter, &base)?;
            // The item of this iteration is done by now, and what an agent
            // adds beside it is held against it as well.
            let (open, closed): (Vec<_>, Vec<_>) = added
                .into_iter()
                .partition(|(_, item, _)| item.status.is_selectable());
            there.extend(closed.into_iter().map(|(_, item, _)| item));
            for (path, item, text) in open {
                if refuse_duplicate(&item, &there).is_none() {
                    there.push(item);
                } else if let Ok(dropped) = set_status(&text, ItemStatus::Dropped) {
                    workspace.write(iter, &path, dropped.as_bytes())?;
                    repeated.push(path);
                }
            }
        }
        Ok((corrected, repeated))
    }

    /// Whether a passing judgement on record covers `head`.
    fn covered(&self, iter: u64, head: &Oid) -> Result<bool, Flow> {
        Ok(self.covering(iter, head)?.is_some())
    }

    /// The commit of a judgement on record that let its commit through and
    /// covers `head`: the commit is `head`, or `head` holds the same apart
    /// from the iteration's own documents.
    fn covering(&self, iter: u64, head: &Oid) -> Result<Option<Oid>, Flow> {
        Ok(self
            .covering_judgement(iter, head)?
            .map(|(commit, _)| commit))
    }

    /// What the campaign's ratcheted metrics are on `head`, by the
    /// judgement that covers it, in the form
    /// [`treadmill_core::Headway`] is kept from. Empty when the campaign
    /// ratchets none.
    fn standing(&self, iter: u64, head: &Oid) -> Result<Map<String, Value>, Flow> {
        let mut standing = Map::new();
        let ratcheted: Vec<&MetricConfig> = self
            .loaded()?
            .config
            .metrics
            .iter()
            .filter(|metric| metric.ratchet)
            .collect();
        if ratcheted.is_empty() {
            return Ok(standing);
        }
        let Some((_, judged)) = self.covering_judgement(iter, head)? else {
            return Ok(standing);
        };
        for metric in ratcheted {
            let value = judged["metrics"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|one| one["name"].as_str() == Some(metric.name.as_str()))
                .and_then(|one| one["value"].as_f64());
            if let Some(value) = value {
                standing.insert(metric.name.clone(), json!(Standing::of(metric, value)));
            }
        }
        Ok(standing)
    }

    /// The judgement [`covering`](Self::covering) names the commit of,
    /// with that commit.
    fn covering_judgement(&self, iter: u64, head: &Oid) -> Result<Option<(Oid, &Value)>, Flow> {
        let keys = std::iter::once("experiment.gates".to_owned())
            .chain((1..=MAX_MERGE_ROUNDS).map(|round| format!("feedback.gates.{round}")));
        for key in keys {
            let Some(judged) = self.done(&key) else {
                continue;
            };
            if !let_through(judged) {
                continue;
            }
            let Some(commit) = oid_of(judged, "head") else {
                continue;
            };
            if commit == *head {
                return Ok(Some((commit, judged)));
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
                return Ok(Some((commit, judged)));
            }
        }
        Ok(None)
    }

    /// Asks the forge what its own checks say about the change, until they
    /// say something final or `merge.ci_timeout` has passed. The result
    /// has a `state`: `passed`, `failed` or `timed_out`. `key` names the
    /// step; the step that notes when the wait began is `<key>.start`.
    fn await_checks(
        &mut self,
        iter: u64,
        id: &ChangeId,
        key: &str,
        head: &Oid,
    ) -> Result<Value, Flow> {
        let timeout = self.loaded()?.config.merge.ci_timeout;
        // The clock of the wait starts with the first look, and the ledger
        // is where a later tick finds out when that was.
        let started = self.step(
            iter,
            &format!("{key}.start"),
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
        self.step(iter, key, json!({"head": head.as_str()}), |run| {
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
        })
    }

    fn merge_rounds(
        &mut self,
        iter: u64,
        accepted: &Accepted,
        id: &ChangeId,
        branch: &str,
        candidate: Candidate,
    ) -> Result<Disposition, Flow> {
        let Candidate {
            mut base,
            mut head,
            mut joined,
            clash: at_odds,
        } = candidate;
        let campaign = self.loaded()?.campaign.clone();
        let message = format!(
            "{}\n\n{}\n\nItem: {}\nCampaign: {campaign}\n",
            merge_subject(iter, &accepted.plan.title),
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
                    let at = Judging {
                        phase: Phase::Feedback,
                        part: &part,
                        source: &key,
                    };
                    run.judge(iter, at, &base, &head, accepted)
                })?;
                if judged["verdict"].as_str() != Some("pass") {
                    return self.turn_down(
                        iter,
                        id,
                        joined,
                        &format!(
                            "the gates did not pass on the final commit{}: {}",
                            // Then the base branch may be what fails them.
                            if joined {
                                ", which took in a base branch that had moved"
                            } else {
                                ""
                            },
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
                    return self.turn_down(
                        iter,
                        id,
                        joined,
                        &format!(
                            "the plan's acceptance criteria are not met on the final commit: {}",
                            unmet.join(", ")
                        ),
                    );
                }
                // And so are the campaign's metrics: against the base
                // branch as it is now, which is what the change would be
                // merged onto.
                let worse = metric_problems(&judged);
                if !worse.is_empty() {
                    return self.turn_down(
                        iter,
                        id,
                        joined,
                        &format!(
                            "the campaign's metrics turn the final commit down: {}",
                            worse.join("; ")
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
                        .map(|changed| changed.as_policy_input(iter))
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
                        MergeDecision::Escalate { concerns }
                        | MergeDecision::Reject { concerns } => {
                            concerns.iter().map(ToString::to_string).collect()
                        }
                        MergeDecision::Merge => Vec::new(),
                    };
                    Ok(json!({
                        "head": head.as_str(),
                        "decision": decision.name(),
                        "concerns": concerns,
                    }))
                },
            )?;
            let mut concerns: Vec<String> = policy["concerns"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|concern| concern.as_str().map(str::to_owned))
                .collect();
            match policy["decision"].as_str() {
                Some("merge") => {}
                Some("escalate") => {
                    concerns.extend(at_odds);
                    return self.escalate(iter, id, &concerns);
                }
                // The campaign takes no change of this kind, whoever looks
                // at it: there is nothing for a person to decide.
                _ if concerns.is_empty() => {
                    return self.close(iter, id, "the merge policy rejected the change");
                }
                _ => {
                    return self.close(
                        iter,
                        id,
                        &format!(
                            "the campaign does not take a change like this: {}",
                            concerns.join("; ")
                        ),
                    );
                }
            }

            // Nobody but the engine has a say in this change, and it cannot
            // be merged as it is. The forge's checks are not waited for:
            // some forges run none on a change that conflicts.
            if let Some(reason) = &at_odds {
                return self.close_outrun(iter, id, reason);
            }

            self.step(iter, "feedback.ready", json!({}), |run| {
                run.forge()?.set_draft(id, false)?;
                Ok(json!({}))
            })?;
            if self.loaded()?.config.merge.require_ci {
                let checked =
                    self.await_checks(iter, id, &format!("feedback.checks.{round}"), &head)?;
                match checked["state"].as_str() {
                    Some("passed") => {}
                    Some("failed") => {
                        return self.turn_down(
                            iter,
                            id,
                            joined,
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
            // The last moment at which a request to rest keeps the change
            // out of the base branch. A merge that is on record is past
            // that, and its step answers from the ledger.
            let asked_before = self.step_state(&merge_key).is_some();
            if !asked_before {
                self.unless_asked_to_rest()?;
            }
            let merged = self.step(iter, &merge_key, json!({"head": head.as_str()}), |run| {
                // The policy looked at the hold once, and its answer is on
                // record. This step can be done again much later, after a
                // failure and a wait, and a person may have put the change
                // on hold in between. A change that is merged already is
                // past holding: the forge answers for it below.
                let open_now = run
                    .forge()?
                    .find_change(branch)?
                    .filter(|change| matches!(change.state, ChangeState::Open));
                if open_now.as_ref().is_some_and(|change| change.held) {
                    return Ok(json!({"result": "held"}));
                }
                // The same goes for a request to rest. An engine that asks
                // a second time, after it died or was told that the first
                // request failed, asks only when the first one did not
                // arrive: the change is open, and whoever wants the
                // campaign to rest by now wants it kept out as well.
                if asked_before && open_now.is_some() {
                    run.unless_asked_to_rest()?;
                }
                let request = MergeRequest {
                    expected_head: head.clone(),
                    message: message.clone(),
                };
                let standing = run.standing(iter, &head)?;
                Ok(match run.forge()?.merge(id, &request)? {
                    MergeResult::Merged { commit } => {
                        let mut merged = json!({
                            "result": "merged",
                            "commit": commit.as_ref().map(Oid::as_str),
                        });
                        if !standing.is_empty() {
                            merged[STANDING_FIELD] = Value::Object(standing);
                        }
                        merged
                    }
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
                Some("merged") => return self.after_merge(iter, accepted, id, &merged),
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
            let message = self.sync_message(iter)?;
            let synced = self.step(
                iter,
                &format!("feedback.sync.{round}"),
                json!({"base": moved.as_str()}),
                |run| {
                    // The forge names the commit the base branch is at. The
                    // repository holds that commit only once it was
                    // fetched, and a forge that is a service elsewhere
                    // fetches nothing for the engine.
                    run.world.workspace.fetch_base()?;
                    let synced = take_in(run, iter, &head, &moved, &message)?;
                    if let Some(now) = oid_of(&synced, "head") {
                        run.world.workspace.push(iter, &now)?;
                    }
                    Ok(synced)
                },
            )?;
            if let Some(reason) = clash(&synced) {
                return self.close_outrun(iter, id, &reason);
            }
            let Some(new_head) = oid_of(&synced, "head") else {
                return Err(Flow::failed(
                    FailureKind::Internal,
                    "taking in the base branch left no head on record",
                ));
            };
            head = new_head;
            base = moved;
            joined = true;
        }
        // The loop returns from its last round in every branch.
        self.escalate(
            iter,
            id,
            &["the change could not be merged in the rounds allowed".to_owned()],
        )
    }

    /// The result of the merge step that merged the change, when one did.
    fn own_merge(&self) -> Option<&Value> {
        own_merge(self.iteration()?)
    }

    /// What became of a change the engine merged, as far as the records of
    /// the steps say. `None` when the engine merged nothing.
    ///
    /// This is for a feedback phase that ends after the merge without a
    /// disposition: a step failed for good, or the engine died in the phase
    /// too often. Whatever was not reached counts against the merge. A
    /// base branch nobody has looked at is treated like one that fails the
    /// gates, because the next iteration would build on it either way.
    pub(crate) fn left_by_merge(&self) -> Option<Disposition> {
        let merged = self.own_merge()?;
        if let Some(noted) = self
            .done(GAVE_UP)
            .and_then(|gave_up| serde_json::from_value(gave_up["result"].clone()).ok())
        {
            return Some(noted);
        }
        if oid_of(merged, "commit").is_none() {
            return Some(Disposition::Merged);
        }
        let Some(verified) = self.done("feedback.verify") else {
            return Some(Disposition::Broken);
        };
        if verified["result"].as_str() != Some("failed") {
            return Some(Disposition::Merged);
        }
        let undone = self
            .done("feedback.revert.merge")
            .is_some_and(|undone| undone["result"].as_str() == Some("merged"));
        Some(if undone {
            Disposition::Reverted
        } else if self.done("feedback.revert.change").is_some() {
            // The undoing is proposed, and a person has the word.
            Disposition::Escalated
        } else {
            Disposition::Broken
        })
    }

    /// What follows a merge of the engine's own: the commit that landed is
    /// looked at, and undone when the base branch does not pass the gates
    /// with it. See the module documentation.
    ///
    /// However that goes, it ends with a word on what became of the merge.
    fn after_merge(
        &mut self,
        iter: u64,
        accepted: &Accepted,
        id: &ChangeId,
        merged: &Value,
    ) -> Result<Disposition, Flow> {
        if self.done(GAVE_UP).is_none() {
            let said = match self.look_after_merge(iter, accepted, id, merged) {
                Err(Flow::Finished(PhaseOutcome::Failed { detail, .. })) => detail,
                other => return other,
            };
            // The step that failed and its last error, without the number
            // of tries: an engine that died right after the last of them
            // tries once more, and is to end up with the same words.
            let why = AFTER_MERGE
                .into_iter()
                .find_map(|key| match self.step_state(key) {
                    Some(StepState::Failed { error }) => {
                        Some(format!("the step {key} kept failing, last with: {error}"))
                    }
                    _ => None,
                })
                .unwrap_or(said);
            // Written down first: the step that failed may work when it is
            // tried again in a later tick, and the iteration is not to end
            // one way in the comment and another way in the ledger.
            let left = self.left_by_merge().unwrap_or(Disposition::Broken);
            self.step(iter, GAVE_UP, json!({}), |_| {
                Ok(json!({"result": snake(&left), "reason": why}))
            })?;
        }
        let left = self.left_by_merge().unwrap_or(Disposition::Broken);
        let why = format!(
            "the engine could not finish what follows a merge ({})",
            self.done_text(GAVE_UP, "reason")
                .unwrap_or("no reason on record")
        );
        let broke = match self.done("feedback.verify") {
            Some(verified) => broke_text(verified),
            None => "it is not known whether the gates pass on the base branch with the merged \
                     change"
                .to_owned(),
        };
        let said = match left {
            Disposition::Broken => {
                let landed = merged["commit"].as_str().unwrap_or("unknown").to_owned();
                let reason = clip(&format!("the merge was not undone: {why}; {broke}"), 500);
                let body = format!(
                    "## The base branch needs a look\n\nThis change was merged as `{landed}`. \
                     Afterwards {why}.\n\nThe merge was not undone, and {broke}.\n\nThe \
                     campaign pauses. Look at the base branch and repair it if it needs that, \
                     then run `treadmill resume`.\n"
                );
                self.step(iter, "feedback.comment", json!({}), |run| {
                    run.forge()?
                        .upsert_comment(id, &names::marker(iter, "verify"), &body)?;
                    Ok(json!({"reason": reason}))
                })
                .map(|_| left)
            }
            Disposition::Escalated => match self
                .done_text("feedback.revert.change", "id")
                .map(ChangeId::new)
            {
                Some(undoing) => self.leave_revert(iter, &undoing, &broke, &why),
                None => Ok(left),
            },
            _ => Ok(left),
        };
        match said {
            // The comment is for the person who comes to look. One that
            // cannot be posted changes nothing about how the iteration ends.
            Err(Flow::Finished(PhaseOutcome::Failed { .. })) => Ok(left),
            other => other,
        }
    }

    /// The way from a merge to a word on it, while every step works.
    fn look_after_merge(
        &mut self,
        iter: u64,
        accepted: &Accepted,
        id: &ChangeId,
        merged: &Value,
    ) -> Result<Disposition, Flow> {
        let Some(landed) = oid_of(merged, "commit") else {
            // The forge knows no commit of its own that carries the change:
            // the branch reached the base by other means than this merge.
            // Nothing here is the engine's to judge or to undo.
            return Ok(Disposition::Merged);
        };
        let verified = self.step(
            iter,
            "feedback.verify",
            json!({"commit": landed.as_str()}),
            |run| run.verify(iter, &landed),
        )?;
        if verified["result"].as_str() != Some("failed") {
            return Ok(Disposition::Merged);
        }
        self.revert(iter, accepted, id, &landed, &verified)
    }

    /// Makes sure the gates have passed on what the merge put on the base
    /// branch. This is the action of the verifying step. The result says
    /// `judged` when the commit holds what a judgement on record covers,
    /// and `passed` or `failed` when the gates had to run on it.
    fn verify(&mut self, iter: u64, landed: &Oid) -> Result<Value, Flow> {
        let workspace = self.world.workspace;
        // The forge made the commit. The repository holds it once the base
        // branch was fetched.
        workspace.fetch_base()?;
        if let Some(judged) = self.covering(iter, landed)? {
            // What was measured on the judged commit holds for this one,
            // which the next iteration starts from.
            self.measured_like(landed, &judged);
            return Ok(json!({"result": "judged", "head": landed.as_str()}));
        }

        // A tree that was lost with its disk comes back from the branch.
        workspace.ensure_tree(iter, landed)?;
        workspace.lay_out(iter, landed)?;
        let gates = self.loaded()?.config.gates.clone();
        let part = "feedback/verify";
        let report =
            self.run_gates(iter, Phase::Feedback, part, &gates, true, "feedback.verify")?;
        // What the gates left lying around goes with the tree; until then
        // the tree is the branch again.
        workspace.restore(iter)?;

        let passed = report.verdict.passed();
        let (failed, not_run): (Vec<String>, Vec<String>) = match &report.verdict {
            treadmill_core::Verdict::Pass { .. } => (Vec::new(), Vec::new()),
            treadmill_core::Verdict::Fail { failed, not_run } => (failed.clone(), not_run.clone()),
        };
        Ok(json!({
            "result": if passed { "passed" } else { "failed" },
            "head": landed.as_str(),
            "failed": failed,
            "not_run": not_run,
            "gates": clip(&gate_lines(&report), 2000),
            "excerpt": if passed { String::new() } else { failure_excerpt(&report, 1500) },
        }))
    }

    /// Undoes the engine's merge `landed`, on which the gates did not pass:
    /// the undoing is pushed and proposed, and merged when the campaign
    /// lets the engine do that by itself.
    fn revert(
        &mut self,
        iter: u64,
        accepted: &Accepted,
        id: &ChangeId,
        landed: &Oid,
        verified: &Value,
    ) -> Result<Disposition, Flow> {
        let (campaign, auto, require_ci, base_branch) = {
            let loaded = self.loaded()?;
            (
                loaded.campaign.clone(),
                loaded.config.merge.auto_revert,
                loaded.config.merge.require_ci,
                loaded.config.campaign.base_branch.clone(),
            )
        };
        let gates = verified["gates"].as_str().unwrap_or("").trim().to_owned();
        let broke = broke_text(verified);
        let subject = merge_subject(iter, &accepted.plan.title);
        let title = revert_subject(iter, &accepted.plan.title);
        let message = format!(
            "{title}\n\nThis undoes commit {landed}. The gates did not pass on the base branch \
             with it:\n\n{gates}\n\nIteration: {iter}\nItem: {}\nCampaign: {campaign}\n",
            accepted.plan.item
        );

        let pushed = self.step(
            iter,
            "feedback.revert.push",
            json!({"commit": landed.as_str()}),
            |run| {
                let workspace = run.world.workspace;
                // Only a merge that is still the last word on the base
                // branch is undone: the undoing puts back what was there
                // before it, whole, and would take with it whatever
                // somebody has built on the merge since.
                let tip = workspace.fetch_base()?;
                if tip.as_ref() != Some(landed) {
                    return Ok(json!({
                        "result": "moved",
                        "base": tip.as_ref().map(Oid::as_str),
                    }));
                }
                Ok(
                    match workspace.push_revert(iter, landed, &subject, &message)? {
                        Some(commit) => json!({"result": "pushed", "commit": commit.as_str()}),
                        None => json!({"result": "not_plain"}),
                    },
                )
            },
        )?;
        let Some(revert) = oid_of(&pushed, "commit") else {
            let why = if pushed["result"].as_str() == Some("moved") {
                "the base branch has moved on since the merge, and putting back what was there \
                 before the merge would undo that as well"
            } else {
                "the commit on the base branch is not the one commit the engine asked the forge \
                 to make, so there is no single content to go back to"
            };
            // What became of the merge comes first: a reader of a line
            // that was cut short still learns it.
            let reason = clip(&format!("the merge was not undone: {why}; {broke}"), 500);
            let body = format!(
                "## The base branch does not pass the gates\n\nThis change was merged as \
                 `{landed}`. With it, the gates do not pass on the base branch:\n\n{}\n\nThe \
                 engine did not undo the merge: {why}.\n\nThe campaign pauses. Repair the base \
                 branch, then run `treadmill resume`.\n",
                bullet_list(&gates.lines().map(str::to_owned).collect::<Vec<_>>(), 20)
            );
            self.step(iter, "feedback.comment", json!({}), |run| {
                run.forge()?
                    .upsert_comment(id, &names::marker(iter, "verify"), &body)?;
                Ok(json!({"reason": reason}))
            })?;
            return Ok(Disposition::Broken);
        };

        let spec = ChangeSpec {
            head: names::revert_branch(iter),
            base: base_branch,
            title,
            body: format!(
                "This undoes the merge of iteration {iter} of the campaign `{campaign}` (commit \
                 `{landed}`, backlog item `{}`).\n\nThe engine ran the gates on the base branch \
                 after that merge, and they did not pass:\n\n{}\n\nThe one commit of this \
                 change puts back exactly what the base branch held before the merge.\n",
                accepted.plan.item,
                bullet_list(&gates.lines().map(str::to_owned).collect::<Vec<_>>(), 20)
            ),
            draft: false,
        };
        let opened = self.step(
            iter,
            "feedback.revert.change",
            json!({"head": spec.head}),
            |run| {
                let change = run.forge()?.open_change(&spec)?;
                Ok(json!({"id": change.id.as_str(), "url": change.url}))
            },
        )?;
        let Some(undoing) = opened["id"].as_str().map(ChangeId::new) else {
            return Err(Flow::failed(
                FailureKind::Internal,
                "the change that undoes the merge has no name on record",
            ));
        };

        if !auto {
            return self.leave_revert(iter, &undoing, &broke, "merge.auto_revert is off");
        }
        if require_ci {
            let checked = self.await_checks(iter, &undoing, "feedback.revert.checks", &revert)?;
            match checked["state"].as_str() {
                Some("passed") => {}
                Some("failed") => {
                    let why = format!(
                        "the forge's checks failed on it: {}",
                        checked["failed"].as_str().unwrap_or("")
                    );
                    return self.leave_revert(iter, &undoing, &broke, &why);
                }
                _ => {
                    let why = checked["concern"]
                        .as_str()
                        .unwrap_or("the forge's checks did not finish in time")
                        .to_owned();
                    return self.leave_revert(iter, &undoing, &broke, &why);
                }
            }
        }

        let merged = self.step(
            iter,
            "feedback.revert.merge",
            json!({"head": revert.as_str()}),
            |run| {
                let forge = run.forge()?;
                let held_now = forge
                    .find_change(&spec.head)?
                    .is_some_and(|change| change.held && matches!(change.state, ChangeState::Open));
                if held_now {
                    return Ok(json!({"result": "held"}));
                }
                let request = MergeRequest {
                    expected_head: revert.clone(),
                    message: message.clone(),
                };
                Ok(match forge.merge(&undoing, &request)? {
                    MergeResult::Merged { commit } => json!({
                        "result": "merged",
                        "commit": commit.as_ref().map(Oid::as_str),
                        "reason": clip(&format!("the merge was undone: {broke}"), 500),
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
            },
        )?;
        let why = match merged["result"].as_str() {
            Some("merged") => return Ok(Disposition::Reverted),
            Some("behind") => "the base branch moved while it was being merged".to_owned(),
            Some("head_moved") => "somebody else pushed to its branch".to_owned(),
            Some("held") => Concern::Held.to_string(),
            _ => format!(
                "the forge would not merge it: {}",
                merged["reason"].as_str().unwrap_or("no reason given")
            ),
        };
        self.leave_revert(iter, &undoing, &broke, &why)
    }

    /// Leaves the change that undoes a merge to a person, with a comment
    /// that says why the engine does not merge it.
    fn leave_revert(
        &mut self,
        iter: u64,
        undoing: &ChangeId,
        broke: &str,
        why: &str,
    ) -> Result<Disposition, Flow> {
        let reason = clip(
            &format!("the change that undoes the merge is left for a person: {why}; {broke}"),
            500,
        );
        let body = format!(
            "## Left for a person to merge\n\nThis change undoes a merge that left the base \
             branch failing the gates. The engine does not merge it by itself: {why}.\n\nThe \
             campaign starts no iteration until this change is merged or closed.\n"
        );
        self.step(iter, "feedback.comment", json!({}), |run| {
            run.forge()?
                .upsert_comment(undoing, &names::marker(iter, "revert"), &body)?;
            let mut result = json!({"reason": reason});
            run.flag(undoing, &mut result)?;
            Ok(result)
        })?;
        Ok(Disposition::Escalated)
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
                let commit = workspace.commit(iter, &base, &message)?;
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
            detail = [
                "feedback.close",
                "feedback.comment",
                "feedback.revert.merge",
                GAVE_UP,
            ]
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
        // The attempts of a phase count the engines that worked on it. How
        // often the builder was called again is another number.
        let sent_back = |phase: Phase| {
            let builds = (1u32..)
                .map_while(|attempt| self.done(&format!("build.check.{attempt}")))
                .filter(|check| check["verdict"].as_str() != Some("pass"))
                .count();
            match builds {
                1 if phase == Phase::Build => ", after 1 build that was sent back".to_owned(),
                2.. if phase == Phase::Build => {
                    format!(", after {builds} builds that were sent back")
                }
                _ => String::new(),
            }
        };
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
                } => format!("passed (attempt {attempts}){}", sent_back(phase)),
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
            if phase == Phase::Build
                && matches!(
                    iteration.phase(phase),
                    PhaseState::Finished {
                        outcome: PhaseOutcome::Passed,
                        ..
                    }
                )
                && let Some(status) = self.last_call_cut_short()
            {
                report.push_str(&format!(
                    "  The builder's last call did not run to its end ({status}). What it had \
                     left by then is what was judged.\n"
                ));
            }
        }
        let mut told = |key: &str| {
            if let Some(judged) = self.done(key)
                && judged["gates"].is_string()
            {
                report.push_str(&format!("\n## {key}\n\n{}\n", judgement_text(judged)));
            }
        };
        told("experiment.gates");
        for round in 1..=MAX_MERGE_ROUNDS {
            told(&format!("feedback.gates.{round}"));
        }
        told("feedback.verify");
        if let Some((synced, base)) = self
            .done(CATCH_UP_STEP)
            .filter(|synced| synced["result"].as_str() != Some("up_to_date"))
            .and_then(|synced| Some((synced, oid_of(synced, "base")?)))
        {
            report.push_str(&format!(
                "\nThe base branch had moved since the plan: it is at {}. {}\n",
                base.short(12),
                clash(synced).map_or_else(
                    || "The final commit has it taken in.".to_owned(),
                    |reason| format!("It was not taken in: {reason}."),
                )
            ));
        }
        for round in 1..=MAX_MERGE_ROUNDS {
            if let Some(base) = self
                .done(&format!("feedback.merge.{round}"))
                .and_then(|merged| oid_of(merged, "base"))
            {
                report.push_str(&format!(
                    "\nThe base branch had moved when the change was to be merged (round \
                     {round}): it is at {}.\n",
                    base.short(12)
                ));
            }
        }
        let _ = host.write_record(&names::run_report_file(iter), report.as_bytes());
    }
}

#[cfg(test)]
mod tests {
    use treadmill_core::MAX_TITLE_CHARS;
    use treadmill_forge::MAX_SUBJECT_BYTES;

    use super::*;

    #[test]
    fn the_first_line_of_a_merge_is_one_that_every_forge_keeps_whole() {
        // The longest title a plan may have, in the widest characters, and
        // the largest number an iteration can have.
        let title = "\u{1d11e}".repeat(MAX_TITLE_CHARS);
        for subject in [
            merge_subject(u64::MAX, &title),
            revert_subject(u64::MAX, &title),
        ] {
            assert!(subject.len() <= MAX_SUBJECT_BYTES, "{}", subject.len());
            assert!(subject.ends_with(&format!("(iteration {})", u64::MAX)));
        }
        // An ordinary title is not touched.
        assert_eq!(
            merge_subject(7, " Roll with advantage "),
            "Roll with advantage (iteration 7)"
        );
        assert_eq!(
            revert_subject(7, "Roll with advantage"),
            "Revert \"Roll with advantage\" (iteration 7)"
        );
    }
}
