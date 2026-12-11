//! PLAN: one piece of work, chosen and written down so that a machine can
//! check it.
//!
//! ```text
//! plan.tree       a fresh working tree on a fresh branch, at the base
//! plan.agent.<n>  the planner is called; what it wrote is checked, and
//!                 what is wrong with it goes into the next call
//! plan.accept     the plan as accepted, kept in the ledger
//! ```

use serde_json::json;
use treadmill_core::{
    BacklogItem, FailureKind, MAX_ITEM_BYTES, MAX_PLAN_BYTES, Phase, PhaseOutcome, Plan,
    is_item_file,
};

use super::{Accepted, MAX_DOC_BYTES};
use crate::names::{self, BACKLOG_DIR};
use crate::report::{bullet_list, section};
use crate::run::{Flow, Run};

impl Run<'_> {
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
        if self.done("plan.accept").is_some() {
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
            self.require_budget(Phase::Plan)?;

            let mut values = self.values(iter, attempt)?;
            values.history = self.history(iter);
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
        self.step(iter, "plan.accept", json!({}), |_| {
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
