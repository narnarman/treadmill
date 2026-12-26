//! PLAN: one piece of work, chosen and written down so that a machine can
//! check it.
//!
//! ```text
//! plan.tree       a fresh working tree on a fresh branch, at the base
//! plan.agent.<n>  the planner is called; what it wrote is checked, and
//!                 what is wrong with it goes into the next call
//! plan.accept     the plan as accepted, kept in the ledger
//! ```
//!
//! Which item a plan may be about is not the planner's choice alone: see
//! [`treadmill_core::Candidates`]. The order is worked out from the
//! backlog as the base branch has it and from the ledger, told to the
//! planner before it starts, and checked on what it wrote.

use serde_json::json;
use treadmill_core::{
    BacklogItem, Candidates, Check, FailureKind, MAX_ITEM_BYTES, MAX_PLAN_BYTES, PLAN_ACCEPT_STEP,
    PathChange, Phase, PhaseOutcome, Plan, is_item_file, refuse_duplicate,
};
use treadmill_git::Oid;

use super::{Accepted, MAX_DOC_BYTES};
use crate::names::{self, BACKLOG_DIR};
use crate::report::{bullet_list, section};
use crate::run::{Flow, Run, clip};

impl Run<'_, '_> {
    pub(crate) fn plan(&mut self, iter: u64) -> Result<PhaseOutcome, Flow> {
        let start = self.loaded()?.base.clone();
        self.step(iter, "plan.tree", json!({"start": start.as_str()}), |run| {
            let workspace = run.world.workspace;
            // Nothing of this iteration has been used yet, so whatever
            // carries its name is left over and goes.
            workspace.wipe(iter)?;
            let base = workspace.ensure_tree(iter, &start)?;
            Ok(json!({"base": base.as_str()}))
        })?;
        if self.done(PLAN_ACCEPT_STEP).is_some() {
            return Ok(PhaseOutcome::Passed);
        }

        let attempts = self.loaded()?.config.max_agent_attempts;
        for attempt in 1..=attempts {
            let key = format!("plan.agent.{attempt}");
            if self.done(&key).is_some() {
                continue;
            }
            // What the calls before this one left behind decides whether
            // this one is needed, and what it is told.
            let mut problems = Vec::new();
            if attempt > 1 {
                match self.check_plan(iter)? {
                    Ok(accepted) => return self.accept(iter, &accepted),
                    Err(found) => problems = found,
                }
            }
            self.require_budget(iter, Phase::Plan)?;

            let mut values = self.values(iter, attempt)?;
            values.history = self.history(iter);
            let base = self.base()?;
            values.candidates = self.candidates(iter, &base)?.0.describe();
            values.metrics = self.metrics_at(&base)?;
            values.problems = section(
                "What was wrong with the previous attempt",
                &if problems.is_empty() {
                    String::new()
                } else {
                    format!(
                        "{}\n\nThe files of the previous attempt are still there. Fix them.",
                        bullet_list(&problems, 20)
                    )
                },
            );
            let prompt = self.render(Phase::Plan, &values)?;
            self.step(iter, &key, json!({"attempt": attempt}), |run| {
                run.call_agent(iter, Phase::Plan, attempt, &key, &prompt)
            })?;
        }

        match self.check_plan(iter)? {
            Ok(accepted) => self.accept(iter, &accepted),
            Err(problems) => Err(Flow::failed(
                FailureKind::InvalidOutput,
                format!(
                    "no acceptable plan after {attempts} calls; last problems: {}",
                    problems
                        .iter()
                        .take(3)
                        .cloned()
                        .collect::<Vec<_>>()
                        .join("; ")
                ),
            )),
        }
    }

    fn accept(&mut self, iter: u64, accepted: &Accepted) -> Result<PhaseOutcome, Flow> {
        self.step(iter, PLAN_ACCEPT_STEP, json!({}), |_| {
            Ok(json!({
                "item": accepted.plan.item,
                "title": accepted.plan.title,
                "kind": accepted.plan.kind.as_str(),
                "item_file": accepted.item_file,
                "file": accepted.text,
            }))
        })?;
        Ok(PhaseOutcome::Passed)
    }

    /// What this iteration may take up, and the items the base branch has,
    /// whatever their state.
    fn candidates(&self, iter: u64, base: &Oid) -> Result<(Candidates, Vec<BacklogItem>), Flow> {
        let items = self.backlog_at(iter, base)?;
        // What other open iterations work on is not this one's to plan.
        let candidates = Candidates::beside(
            &items,
            &self.state().work,
            &self.loaded()?.config.selection_in_force(),
            self.state().taken_beside(iter),
        );
        Ok((candidates, items))
    }

    /// The valid items of the backlog, whatever their state.
    ///
    /// The backlog is read as the commit `base` has it. A file of the
    /// working tree stands for the one in that commit as long as the two
    /// do not differ; the others are read from the commit. What the
    /// planner added, changed or removed therefore counts for nothing
    /// here.
    pub(super) fn backlog_at(&self, iter: u64, base: &Oid) -> Result<Vec<BacklogItem>, Flow> {
        let workspace = self.world.workspace;
        let prefix = format!("{BACKLOG_DIR}/");
        let name_of = |path: &str| {
            path.strip_prefix(&prefix)
                .filter(|name| !name.contains('/'))
                .map(str::to_owned)
        };
        let tree = workspace.snapshot(iter)?;
        let mut touched = Vec::new();
        let mut added = Vec::new();
        for changed in workspace.diff(base, &tree)? {
            let Some(name) = name_of(&changed.path) else {
                continue;
            };
            match changed.change {
                PathChange::Added => added.push(name),
                PathChange::Modified | PathChange::Deleted => touched.push(name),
            }
        }

        let mut items = Vec::new();
        let mut take = |bytes: Option<Vec<u8>>| {
            let text = bytes
                .filter(|bytes| bytes.len() <= MAX_ITEM_BYTES)
                .and_then(|bytes| String::from_utf8(bytes).ok());
            // A file that is no valid item is nothing that can be chosen,
            // and nothing that stands in the way of what can.
            let Some(text) = text else {
                return;
            };
            if let Ok((item, _)) = BacklogItem::parse(&text) {
                items.push(item);
            }
        };
        for name in workspace.list(iter, BACKLOG_DIR)? {
            if !name.ends_with(".md") || added.contains(&name) || touched.contains(&name) {
                continue;
            }
            take(workspace.read(iter, &format!("{prefix}{name}"), MAX_ITEM_BYTES)?);
        }
        for name in touched.iter().filter(|name| name.ends_with(".md")) {
            take(workspace.file_at(base, &format!("{prefix}{name}"))?);
        }
        items.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(items)
    }

    /// Reads what the planner left in the working tree and checks all of
    /// it. Returns the plan, or everything that is wrong.
    fn check_plan(&self, iter: u64) -> Result<Result<Accepted, Vec<String>>, Flow> {
        let workspace = self.world.workspace;
        let config = &self.loaded()?.config;
        let mut problems: Vec<String> = Vec::new();

        let plan_path = names::plan_file(iter);
        let gates: Vec<&str> = config.gates.iter().map(|gate| gate.name.as_str()).collect();
        let mut plan = None;
        match workspace.read(iter, &plan_path, MAX_PLAN_BYTES)? {
            None => problems.push(format!("the file {plan_path} does not exist")),
            Some(bytes) if bytes.len() > MAX_PLAN_BYTES => problems.push(format!(
                "the file {plan_path} is longer than {MAX_PLAN_BYTES} bytes"
            )),
            Some(bytes) => match Plan::from_json(&bytes, &gates) {
                Ok(checked) => {
                    plan = Some((checked, String::from_utf8_lossy(&bytes).into_owned()));
                }
                Err(found) => {
                    problems.extend(
                        found
                            .iter()
                            .map(|problem| format!("{plan_path}: {problem}")),
                    );
                }
            },
        }

        // A file that is already there says nothing about the work: the
        // criterion would be met before anything was done.
        if let Some((plan, _)) = &plan {
            let base = self.base()?;
            for criterion in &plan.acceptance {
                if let Check::File(path) = &criterion.check
                    && workspace.file_at(&base, path)?.is_some()
                {
                    problems.push(format!(
                        "{plan_path}: the criterion {:?} names the file {path}, which exists \
                         already; name a gate, or a file that the work will add",
                        clip(&criterion.text, 120)
                    ));
                }
            }
        }

        let doc_path = names::plan_doc(iter);
        let has_doc = workspace
            .read(iter, &doc_path, MAX_DOC_BYTES)?
            .is_some_and(|bytes| !bytes.trim_ascii().is_empty());
        if !has_doc {
            problems.push(format!("the file {doc_path} does not exist or is empty"));
        }

        let mut item_file = None;
        if let Some((plan, _)) = &plan {
            let id = &plan.item;
            let mut found = Vec::new();
            for name in workspace.list(iter, BACKLOG_DIR)? {
                if !is_item_file(&name, id) {
                    continue;
                }
                let path = format!("{BACKLOG_DIR}/{name}");
                let Some(bytes) = workspace.read(iter, &path, MAX_ITEM_BYTES)? else {
                    continue;
                };
                if bytes.len() > MAX_ITEM_BYTES {
                    problems.push(format!("{path} is longer than {MAX_ITEM_BYTES} bytes"));
                    continue;
                }
                let Ok(text) = String::from_utf8(bytes) else {
                    problems.push(format!("{path} is not UTF-8 text"));
                    continue;
                };
                match BacklogItem::parse(&text) {
                    Ok((item, _)) if item.id == *id => found.push((name, item)),
                    // The file of another item whose identifier starts the
                    // same way.
                    Ok(_) => {}
                    Err(wrong) => {
                        problems.extend(wrong.iter().map(|problem| format!("{path}: {problem}")));
                    }
                }
            }
            // The plan and its item are one piece of work, and of one
            // kind: the limit on kinds counts what the plan says.
            if let [(name, item)] = found.as_slice() {
                if item.kind != plan.kind {
                    problems.push(format!(
                        "{plan_path} says the work is of the kind {:?}, and \
                         {BACKLOG_DIR}/{name} says {:?}; make them agree",
                        plan.kind.as_str(),
                        item.kind.as_str()
                    ));
                }
                if item.status.is_selectable() {
                    let (candidates, on_base) = self.candidates(iter, &self.base()?)?;
                    let is_there = on_base.iter().any(|known| known.id == *id);
                    let refused = candidates.refuse(id, is_there, item.kind);
                    // An item somebody put on the base branch is theirs to
                    // repeat. One the planner writes has to be new.
                    let repeated = (refused.is_none() && !is_there)
                        .then(|| {
                            refuse_duplicate(item, &on_base)
                                .or_else(|| candidates.refuse_title(&item.title))
                                .or_else(|| candidates.refuse_title(&plan.title))
                        })
                        .flatten();
                    problems.extend(refused.or(repeated));
                }
            }
            match found.as_slice() {
                [] => problems.push(format!(
                    "the plan names the backlog item {id:?}, and {BACKLOG_DIR}/ has no valid \
                     file for it: {id}.md or {id}-<words>.md, with id = {id:?} in its head"
                )),
                [(name, item)] if item.status.is_selectable() => item_file = Some(name.clone()),
                [(name, item)] => problems.push(format!(
                    "{BACKLOG_DIR}/{name}: the item has the status {:?}; only an item that is \
                     open or in_progress can be planned",
                    item.status.as_str()
                )),
                several => problems.push(format!(
                    "{} files in {BACKLOG_DIR}/ claim the item {id:?}: {}",
                    several.len(),
                    several
                        .iter()
                        .map(|(name, _)| name.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                )),
            }
        }

        // Planning writes the plan and the backlog, and nothing else.
        let base = self.base()?;
        let tree = workspace.snapshot(iter)?;
        let outside: Vec<String> = workspace
            .diff(&base, &tree)?
            .into_iter()
            .map(|changed| changed.path)
            .filter(|path| !names::is_bookkeeping(path, iter))
            .collect();
        if !outside.is_empty() {
            problems.push(format!(
                "the planning phase may only write under {}/ and {BACKLOG_DIR}/; undo the \
                 changes to: {}{}",
                names::iteration_dir(iter),
                outside
                    .iter()
                    .take(10)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", "),
                if outside.len() > 10 {
                    format!(" and {} more", outside.len() - 10)
                } else {
                    String::new()
                }
            ));
        }

        Ok(match (plan, item_file) {
            (Some((plan, text)), Some(item_file)) if problems.is_empty() => Ok(Accepted {
                plan,
                text,
                item_file,
            }),
            _ => Err(problems),
        })
    }
}
