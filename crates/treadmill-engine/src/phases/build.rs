//! BUILD: the plan is carried out until the fast gates pass, and the result
//! is proposed as a change.
//!
//! ```text
//! build.start      the tree the loop starts from, for the no-progress rules
//! build.agent.<n>  the builder is called, and stock is taken of what it left
//! build.check.<n>  the build-stage gates judge exactly that
//!                  ... until a check passes, the attempts are used up, or
//!                  the attempts stop getting anywhere
//! build.commit     what the passing check looked at becomes one commit
//! build.scan       the commit is searched for credentials
//! build.push       the branch goes to the remote
//! build.change     the branch is proposed as a draft change
//! ```
//!
//! Nothing reaches the remote before the scan, and what is pushed is the
//! commit that was scanned, by its id.
//!
//! # What the gates leave behind
//!
//! A gate writes into the tree it judges: logs, reports, build output. None
//! of that is the builder's work. Stock is taken of the tree when the
//! builder returns, the tree is put back to that state before the gates run
//! and again after them, and it is that state which is committed. Files the
//! repository ignores are left alone throughout, so that a build cache
//! survives from one attempt to the next.

use serde_json::{Value, json};
use treadmill_core::{
    Attempt, FailureKind, Fingerprint, GateConfig, Hollow, PLAN_ACCEPT_STEP, PathChange, Phase,
    PhaseOutcome, Stage, Tracker, WorkKind, same_but_for_blanks,
};
use treadmill_forge::{ChangeSpec, Forge as _};
use treadmill_git::Oid;

use super::{Accepted, findings_text, refused_text};
use crate::names::{self, is_bookkeeping};
use crate::ports::Changed;
use crate::report::{failure_excerpt, gate_lines, section};
use crate::run::{Flow, Run, clip};

/// Of how many files at most the engine asks whether a change to them does
/// anything.
const MAX_HOLLOW_FILES: usize = 200;

/// The text of a commit message for the work of an iteration.
fn commit_message(iter: u64, campaign: &str, accepted: &Accepted) -> String {
    format!(
        "{}\n\n{}\n\nIteration: {iter}\nItem: {}\nCampaign: {campaign}\n",
        accepted.plan.title,
        accepted.plan.rationale.trim(),
        accepted.plan.item
    )
}

/// `1 attempt`, `3 attempts`.
fn counted(attempts: u32) -> String {
    format!(
        "{attempts} {}",
        if attempts == 1 { "attempt" } else { "attempts" }
    )
}

fn tree_fingerprint(tree: &str) -> Fingerprint {
    Fingerprint::of(&["tree", tree])
}

impl Run<'_, '_> {
    pub(crate) fn build(&mut self, iter: u64) -> Result<PhaseOutcome, Flow> {
        let accepted = self.accepted_plan()?;
        let base = self.base()?;

        let campaign = self.loaded()?.campaign.clone();
        if self.done("build.commit").is_none() {
            let start = self.step(iter, "build.start", json!({}), |run| {
                let workspace = run.world.workspace;
                // A tree that was lost with its disk comes back from the
                // branch, without the plan; the checks below then say so.
                workspace.ensure_tree(iter, &base)?;
                let tree = workspace.snapshot(iter)?;
                Ok(json!({"tree": tree.as_str()}))
            })?;
            let start = start["tree"].as_str().unwrap_or_default().to_owned();
            let tree = self.build_until_it_passes(iter, &accepted, &start, &base)?;

            // What is committed is the tree the gates passed on, by its id.
            let message = commit_message(iter, &campaign, &accepted);
            self.step(
                iter,
                "build.commit",
                json!({"tree": tree.as_str()}),
                |run| {
                    let commit = run
                        .world
                        .workspace
                        .commit_tree(iter, &tree, &base, &message)?;
                    Ok(json!({"commit": commit.as_str()}))
                },
            )?;
        }
        let Some(commit) = self.done_oid("build.commit", "commit") else {
            return Err(Flow::failed(
                FailureKind::Internal,
                "the commit step has no commit on record",
            ));
        };

        let scan = self.step(
            iter,
            "build.scan",
            json!({"commit": commit.as_str()}),
            |run| run.scan(&base, &commit),
        )?;
        if let Some(found) = findings_text(&scan) {
            return Err(Flow::failed(
                FailureKind::SecretFound,
                format!("{found}; nothing was pushed"),
            ));
        }
        if let Some(found) = refused_text(&scan) {
            return Err(Flow::failed(
                FailureKind::FileRefused,
                format!("{found}; nothing was pushed"),
            ));
        }

        self.step(
            iter,
            "build.push",
            json!({"commit": commit.as_str()}),
            |run| {
                run.world.workspace.push(iter, &commit)?;
                Ok(json!({"commit": commit.as_str()}))
            },
        )?;

        let base_branch = self.loaded()?.config.campaign.base_branch.clone();
        let spec = ChangeSpec {
            head: names::branch(iter),
            base: base_branch,
            title: accepted.plan.title.clone(),
            body: format!(
                "{}\n\nIteration {iter} of the campaign `{campaign}`, backlog item `{}`.\n\
                 The plan is in `{}`.\n",
                accepted.plan.rationale.trim(),
                accepted.plan.item,
                names::plan_doc(iter)
            ),
            draft: true,
        };
        self.step(iter, "build.change", json!({"head": spec.head}), |run| {
            let change = run.forge()?.open_change(&spec)?;
            Ok(json!({"id": change.id.as_str(), "url": change.url}))
        })?;
        Ok(PhaseOutcome::Passed)
    }

    /// The attempt loop. Returns the tree of the check that passed; every
    /// other way out is the end of the phase.
    fn build_until_it_passes(
        &mut self,
        iter: u64,
        accepted: &Accepted,
        start: &str,
        base: &Oid,
    ) -> Result<Oid, Flow> {
        let config = &self.loaded()?.config;
        let attempts = config.max_agent_attempts;
        let gates: Vec<GateConfig> = config.gates_for(Stage::Build).cloned().collect();
        // The tracker is rebuilt from the recorded checks, so an engine
        // that takes over counts as the dead one did.
        let mut tracker = Tracker::new(config.no_progress, tree_fingerprint(start));
        let mut last: Option<Value> = None;

        for attempt in 1..=attempts {
            let agent_key = format!("build.agent.{attempt}");
            let check_key = format!("build.check.{attempt}");
            if self.done(&check_key).is_none() {
                if self.done(&agent_key).is_none() {
                    self.require_budget(iter, Phase::Build)?;
                    let mut values = self.values(iter, attempt)?;
                    values.plan = accepted.text.trim().to_owned();
                    let mut wrong = last
                        .as_ref()
                        .and_then(|check| check["summary"].as_str())
                        .unwrap_or_default()
                        .to_owned();
                    if let Some(status) = self.cut_short(attempt - 1) {
                        wrong.push_str(&format!(
                            "\n\nThe call of that attempt did not run to its end: {status}. \
                             Whatever it was in the middle of is unfinished."
                        ));
                    }
                    values.problems =
                        section("What was wrong after the previous attempt", wrong.trim());
                    let prompt = self.render(Phase::Build, &values)?;
                    self.step(iter, &agent_key, json!({"attempt": attempt}), |run| {
                        let mut result =
                            run.call_agent(iter, Phase::Build, attempt, &agent_key, &prompt)?;
                        let workspace = run.world.workspace;
                        // The plan stays what was accepted, whatever the
                        // builder did to the file.
                        workspace.write(iter, &names::plan_file(iter), accepted.text.as_bytes())?;
                        let tree = workspace.snapshot(iter)?;
                        result["tree"] = Value::String(tree.as_str().to_owned());
                        Ok(result)
                    })?;
                }
                let Some(tree) = self.done_oid(&agent_key, "tree") else {
                    return Err(Flow::failed(
                        FailureKind::Internal,
                        format!("the step {agent_key} has no tree on record"),
                    ));
                };
                self.step(
                    iter,
                    &check_key,
                    json!({"attempt": attempt, "tree": tree.as_str()}),
                    |run| run.check_build(iter, attempt, &tree, start, base, &gates),
                )?;
            }
            let Some(check) = self.done(&check_key).cloned() else {
                return Err(Flow::failed(
                    FailureKind::Internal,
                    format!("the step {check_key} left no result"),
                ));
            };

            let passed = check["verdict"].as_str() == Some("pass");
            let stall = tracker.observe(&Attempt {
                tree: tree_fingerprint(check["tree"].as_str().unwrap_or_default()),
                failure: if passed {
                    None
                } else {
                    Some(
                        check["failure"]
                            .as_str()
                            .and_then(|text| text.parse().ok())
                            .unwrap_or_else(|| Fingerprint::of(&["unknown failure"])),
                    )
                },
            });
            if passed {
                return check["tree"]
                    .as_str()
                    .and_then(|tree| tree.parse().ok())
                    .ok_or_else(|| {
                        Flow::failed(
                            FailureKind::Internal,
                            format!("the step {check_key} has no tree on record"),
                        )
                    });
            }
            if let Some(stall) = stall {
                if let Some(refused) = refused_text(&check) {
                    return Err(Flow::failed(
                        FailureKind::FileRefused,
                        format!("{refused}; nothing was pushed"),
                    ));
                }
                return Err(Flow::failed(
                    FailureKind::NoProgress,
                    format!(
                        "after {}: {stall}{}",
                        counted(attempt),
                        self.call_ended(attempt)
                    ),
                ));
            }
            last = Some(check);
        }

        if let Some(refused) = last.as_ref().and_then(refused_text) {
            return Err(Flow::failed(
                FailureKind::FileRefused,
                format!("{refused}; nothing was pushed"),
            ));
        }
        let empty = last
            .as_ref()
            .is_some_and(|check| check["verdict"].as_str() == Some("empty"));
        let ended = self.call_ended(attempts);
        Err(if empty {
            Flow::failed(
                FailureKind::NoProgress,
                format!(
                    "{}, and the last one changed nothing{ended}",
                    counted(attempts)
                ),
            )
        } else {
            Flow::failed(
                FailureKind::GateFailed,
                format!(
                    "the build gates did not pass in {}; last: {}{ended}",
                    counted(attempts),
                    last.as_ref()
                        .and_then(|check| check["gates"].as_str())
                        .unwrap_or("nothing on record")
                        .replace('\n', "; ")
                ),
            )
        })
    }

    /// How the builder's call of this attempt ended, for the end of a
    /// sentence, or nothing when it ran to its end. A builder that was cut
    /// short explains an attempt that got nowhere better than the gates do.
    fn call_ended(&self, attempt: u32) -> String {
        self.cut_short(attempt)
            .map(|status| format!("; the last call of the builder ended as {status}"))
            .unwrap_or_default()
    }

    /// What became of the builder's call of this attempt, when it did not
    /// run to its end.
    fn cut_short(&self, attempt: u32) -> Option<&str> {
        self.done_text(&format!("build.agent.{attempt}"), "status")
            .filter(|status| *status != "completed")
    }

    /// The same for the last call of the builder there was.
    pub(crate) fn last_call_cut_short(&self) -> Option<&str> {
        let last = (1u32..)
            .take_while(|attempt| self.done(&format!("build.agent.{attempt}")).is_some())
            .last()?;
        self.cut_short(last)
    }

    /// What it took to build the change, for the agent that looks back on
    /// it and was not there: one entry for each call of the builder.
    pub(crate) fn build_story(&self) -> String {
        let mut story = String::new();
        for attempt in 1u32.. {
            let Some(check) = self.done(&format!("build.check.{attempt}")) else {
                break;
            };
            let ended = self
                .cut_short(attempt)
                .map(|status| format!(" (the call ended as {status})"))
                .unwrap_or_default();
            let what = if check["verdict"].as_str() == Some("pass") {
                "passed the build gates.".to_owned()
            } else {
                format!(
                    "sent back.\n\n{}\n",
                    clip(check["summary"].as_str().unwrap_or_default().trim(), 1500)
                )
            };
            story.push_str(&format!("- Call {attempt}{ended}: {what}\n"));
        }
        story.trim_end().to_owned()
    }

    /// The kind of work the accepted plan calls for.
    fn planned_kind(&self) -> Option<WorkKind> {
        WorkKind::parse(self.done(PLAN_ACCEPT_STEP)?["kind"].as_str()?)
    }

    /// What the change from `base` to `tree` comes down to, when that is
    /// nothing. A change of very many files is taken for one that does
    /// something: to be sure of the opposite, all of them would have to be
    /// read.
    fn hollow(&self, iter: u64, base: &Oid, tree: &Oid) -> Result<Option<Hollow>, Flow> {
        let workspace = self.world.workspace;
        let changed: Vec<Changed> = workspace
            .diff(base, tree)?
            .into_iter()
            .filter(|changed| changed.nested_repository || !is_bookkeeping(&changed.path, iter))
            .collect();
        if changed.is_empty() {
            return Ok(Some(Hollow::Nothing));
        }
        let count = |change: PathChange| {
            changed
                .iter()
                .filter(|changed| changed.change == change)
                .count()
        };
        if changed.len() > MAX_HOLLOW_FILES
            || count(PathChange::Added) != count(PathChange::Deleted)
            || changed
                .iter()
                .any(|changed| changed.nested_repository || changed.symlink || changed.was_symlink)
        {
            return Ok(None);
        }
        let mut gone = Vec::new();
        let mut new = Vec::new();
        for changed in &changed {
            let at = |commit: &Oid| workspace.file_at(commit, &changed.path);
            match changed.change {
                PathChange::Deleted => gone.push(at(base)?),
                PathChange::Added => new.push(at(tree)?),
                PathChange::Modified => {
                    let (Some(_), Some(before), Some(after)) =
                        (changed.lines, at(base)?, at(tree)?)
                    else {
                        return Ok(None);
                    };
                    // The same content and a change all the same: whether
                    // the file can be run is another one.
                    if before == after || !same_but_for_blanks(&before, &after) {
                        return Ok(None);
                    }
                }
            }
        }
        if gone.is_empty() {
            return Ok(Some(Hollow::Blank));
        }
        gone.sort_unstable();
        new.sort_unstable();
        Ok((gone == new).then_some(Hollow::Moved))
    }

    /// Judges what one call of the builder left. The action of a check
    /// step.
    fn check_build(
        &mut self,
        iter: u64,
        attempt: u32,
        tree: &Oid,
        start: &str,
        base: &Oid,
        gates: &[GateConfig],
    ) -> Result<Value, Flow> {
        if tree.as_str() == start {
            // Nothing was built. The gates would pass on what the base
            // branch already has, and that is not a result.
            return Ok(json!({
                "tree": tree.as_str(),
                "verdict": "empty",
                "failure": Fingerprint::of(&["empty"]).to_string(),
                "gates": "nothing was changed",
                "summary": "The attempt changed nothing: the working tree is exactly as the \
                            plan left it. Carry out the plan.",
            }));
        }
        let workspace = self.world.workspace;
        // A tree that was lost with its disk comes back from the snapshot.
        workspace.ensure_tree(iter, base)?;
        // A kind of file that is not pushed ends the iteration before the
        // push. The builder hears of it here, while it can still do
        // something about it; more often than not it is build output.
        let scan = self.scan(base, tree)?;
        if let Some(refused) = refused_text(&scan) {
            return Ok(json!({
                "tree": tree.as_str(),
                "verdict": "fail",
                "failure": Fingerprint::of(&["refused", &refused]).to_string(),
                "gates": "not run",
                "files": scan["files"],
                "summary": clip(
                    &format!(
                        "The gates were not run, because the change holds {refused}.\n\nThe \
                         engine takes every file in this directory that `.gitignore` does not \
                         exclude. If these files are the output of a build or a tool, add the \
                         directory they are in to `.gitignore`. If not, remove them."
                    ),
                    4000,
                ),
            }));
        }
        let kind = self.planned_kind();
        if let Some(hollow) = self.hollow(iter, base, tree)?
            && !kind.is_none_or(|kind| hollow.fits(kind))
        {
            return Ok(json!({
                "tree": tree.as_str(),
                "verdict": "fail",
                "failure": Fingerprint::of(&["hollow", hollow.describe()]).to_string(),
                "gates": "not run",
                "summary": format!(
                    "The gates were not run, because the change {}. The plan calls for work of \
                     the kind {:?}, and this is not it. Carry out the plan.",
                    hollow.describe(),
                    kind.map_or("", WorkKind::as_str)
                ),
            }));
        }
        // The gates see what the builder left and nothing else, also when
        // an engine that died ran them before and they left files behind.
        workspace.reset_to(iter, tree)?;
        let part = format!("build/check.{attempt}");
        let source = format!("build.check.{attempt}");
        let report = self.run_gates(iter, Phase::Build, &part, gates, false, &source)?;
        workspace.reset_to(iter, tree)?;
        let passed = report.verdict.passed();
        let lines = gate_lines(&report);
        let summary = if passed {
            String::new()
        } else {
            clip(
                &format!(
                    "The gates did not pass:\n\n{lines}\n\n{}",
                    failure_excerpt(&report, 3000)
                ),
                4000,
            )
        };
        Ok(json!({
            "tree": tree.as_str(),
            "verdict": if passed { "pass" } else { "fail" },
            "failure": report.failure.map(|failure| failure.to_string()),
            "gates": clip(&lines, 1000),
            "summary": summary,
        }))
    }
}
