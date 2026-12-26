//! What the simulated agents do. Each [`Act`] is one way an iteration can
//! go, named after the one thing in it that is not as it should be.
//!
//! An agent here is a function of the iteration, the phase, the attempt and
//! the working tree it finds. It writes file by file, and the world can die
//! between any two files, as a real agent would be killed half way.

use std::time::Duration;

use serde_json::{Value, json};
use treadmill_agent::{AgentError, AgentRequest, AgentStatus};
use treadmill_core::{BacklogItem, Phase};
use treadmill_engine::names;
use treadmill_engine::ports::{Host, PortError, StopAction, StopRequest};

use crate::world::{Sim, text};

/// How an iteration goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Act {
    /// Everything works.
    Good,
    /// The first plan cannot be read; the second can.
    PlanFixedOnSecondTry,
    /// No plan can ever be read.
    PlanHopeless,
    /// The first plan takes an item whatever the engine said may be
    /// planned; the second listens.
    PlanHeedsOrderOnSecondTry,
    /// Every plan takes the first open item, whatever the engine said.
    PlanHeedsNoOrder,
    /// Every plan takes the first open item, and marks every other open
    /// item as dropped in its working tree, as if that made the first one
    /// the next.
    PlanClearsTheWay,
    /// The planner writes code as well.
    PlanTouchesCode,
    /// The plan promises a file nobody writes.
    PlanWantsTheImpossible,
    /// The first plan promises a file that is there already; the second
    /// promises the work.
    PlanPromisesWhatIsThere,
    /// The builder changes nothing.
    BuildNothing,
    /// The builder goes back and forth between two broken states.
    BuildFlipFlop,
    /// The builder breaks the build in a new way every time, and the gates
    /// fail in the same way every time.
    BuildAlwaysBroken,
    /// The first attempt runs out of time half done; the second finishes.
    BuildFixedOnSecondTry,
    /// What is built passes the fast gate and fails the slow one.
    BuildFailsExperiment,
    /// The builder changes the continuous integration as well.
    BuildTouchesProtected,
    /// The builder deletes a test.
    BuildDeletesTest,
    /// The builder adds a dependency to the project's manifest.
    BuildAddsDependency,
    /// When the planner has to write a new item, its first one has the
    /// title of an item that is there already. It does better the second
    /// time, and the first item stays where it is.
    PlanRepeatsAnItem,
    /// The builder adds blank lines to a file at first, gives the file
    /// another name when it is asked again, and does the work after that.
    BuildShufflesFirst,
    /// The builder writes something shaped like a credential.
    BuildLeaksSecret,
    /// What is built passes every gate and scores ten points less in the
    /// campaign's experiment, where it has one.
    BuildLowersScore,
    /// What is built scores ten points more.
    BuildRaisesScore,
    /// What is built scores three points less: less than a campaign that
    /// measures minds.
    BuildNudgesScore,
    /// What is built makes the campaign's experiment fail, so that it
    /// reports nothing.
    BuildSilencesExperiment,
    /// The builder's first call runs into a usage limit.
    BuildLimitedOnce,
    /// The builder cannot be started the first time.
    BuildCannotStartOnce,
    /// The model server of the builder is away for the first eight calls,
    /// which is longer than a step may fail.
    BuildServerAway,
    /// The model server breaks off in the middle of every call.
    BuildServerBreaksOff,
    /// The builder's call kills the engine, every time.
    BuildKillsEngine,
    /// An operator asks for a pause while the builder is at work.
    PausedDuringBuild,
    /// An operator asks for a stop while the builder is at work.
    StoppedDuringBuild,
    /// Nobody writes a report.
    FeedbackSilent,
    /// The look back is cut short by a usage limit.
    FeedbackLimited,
    /// The look back writes down a lesson, in the file the campaign keeps
    /// its lessons in.
    FeedbackAddsLesson,
    /// The look back changes the code, and the code still works.
    FeedbackTouchesCode,
    /// The look back breaks the code.
    FeedbackBreaksCode,
    /// The report contains something shaped like a credential.
    FeedbackLeaksSecret,
    /// The look back removes the file the plan asked for. The gates do not
    /// mind; the plan's criteria do.
    FeedbackRemovesWork,
    /// The look back changes the code so that it scores ten points less.
    /// The gates do not mind, and neither do the plan's criteria.
    FeedbackLowersScore,
    /// Somebody else pushes to the base branch just before the merge.
    BaseMoves,
    /// Somebody else changes the same file on the base branch.
    BaseConflicts,
    /// Somebody else pushes work that scores twenty points more to the
    /// base branch just before the merge. What is built here scores three
    /// points less than what it started from.
    BaseGetsBetter,
    /// The builder also writes the file every builder of this kind writes,
    /// each with other content: two that start from the same base branch
    /// conflict.
    BuildSharesFile,
    /// The same, and it adds a dependency, which is for a person to decide.
    BuildSharesFileAndAddsDependency,
    /// The builder makes a claim that the iteration beside it makes as
    /// well, in another file. Nothing conflicts, each passes the gates
    /// alone, and both together do not.
    BuildSharesClaim,
    /// The forge's own checks run for a while, and start over for every
    /// commit.
    ChecksStartOver,
    /// A person holds the change.
    Held,
    /// The forge cannot be reached for the first merge, and by the time the
    /// engine tries again a person has put the change on hold.
    HeldWhileMergeWaits,
    /// The forge's own checks take their time: nothing at first, then
    /// running, then passed.
    ChecksSlow,
    /// One of the forge's own checks fails.
    ChecksFail,
    /// The forge's own checks never report anything.
    ChecksNeverReport,
    /// One of the forge's own checks never finishes.
    ChecksHang,
    /// A person asks through the forge that the campaign rest, while the
    /// builder is at work.
    RestAskedDuringBuild,
    /// A person asks the same while the look back is written: the last
    /// thing before the change is merged.
    RestAskedBeforeMerge,
    /// A person asks the same after the iteration before this one, at the
    /// moment the engine looks.
    RestAskedBeforeItStarts,
    /// The forge cannot be reached for the first merge, and by the time the
    /// engine tries again a person has asked the campaign to rest.
    RestAskedWhileMergeWaits,
    /// A person asks the same in the moment after the forge has merged the
    /// change: the iteration is all but over.
    RestAskedAfterMerge,
    /// The place the campaign is steered from stops answering while the
    /// look back is written, and stays that way until somebody repairs it.
    PlaceDarkBeforeMerge,
    /// The forge takes no more requests when the merge is first asked for.
    ForgeLimitedOnce,
    /// The work is good and is merged. When the engine next looks at the
    /// change, on its way into the following iteration, the forge takes no
    /// more requests for a while.
    ForgeLimitedBetween,
    /// Somebody else pushes to the base branch in the moment between the
    /// forge's look and its merge. The forge joins the two, and what comes
    /// of it fails a gate that each of them passes alone.
    LandsBroken,
    /// The same, and somebody pushes once more while the engine looks at
    /// what its merge left behind.
    LandsBrokenThenMoves,
    /// The same as [`LandsBroken`](Self::LandsBroken), and the remote takes
    /// no branch that would undo the merge, however often it is offered.
    LandsBrokenUndoRefused,
    /// The same, and the gates kill the engine every time they run on what
    /// the merge left behind.
    LandsBrokenLookKills,
    /// The same as [`LandsBroken`](Self::LandsBroken), and the forge fails
    /// every time it is asked to merge the change that undoes the merge.
    LandsBrokenUndoStuck,
    /// The same as [`LandsBroken`](Self::LandsBroken), and the forge's
    /// answer to the request to merge never arrives: the change is merged,
    /// and the engine is told that the request failed.
    LandsBrokenAnswerLost,
}

impl Act {
    /// Whether somebody else's push gets into the merge of this script, so
    /// that the base branch fails a gate afterwards.
    pub(crate) fn lands_broken(self) -> bool {
        matches!(
            self,
            Self::LandsBroken
                | Self::LandsBrokenThenMoves
                | Self::LandsBrokenUndoRefused
                | Self::LandsBrokenLookKills
                | Self::LandsBrokenUndoStuck
                | Self::LandsBrokenAnswerLost
        )
    }

    /// Every act that leaves the engine alive and the operator out of it:
    /// the ones a script can mix freely.
    pub(crate) const ORDINARY: [Self; 50] = [
        Self::Good,
        Self::PlanFixedOnSecondTry,
        Self::PlanHopeless,
        Self::PlanHeedsOrderOnSecondTry,
        Self::PlanHeedsNoOrder,
        Self::PlanClearsTheWay,
        Self::PlanTouchesCode,
        Self::PlanWantsTheImpossible,
        Self::PlanPromisesWhatIsThere,
        Self::PlanRepeatsAnItem,
        Self::BuildShufflesFirst,
        Self::BuildNothing,
        Self::BuildFlipFlop,
        Self::BuildAlwaysBroken,
        Self::BuildFixedOnSecondTry,
        Self::BuildFailsExperiment,
        Self::BuildTouchesProtected,
        Self::BuildDeletesTest,
        Self::BuildAddsDependency,
        Self::BuildLeaksSecret,
        Self::BuildLowersScore,
        Self::BuildRaisesScore,
        Self::BuildNudgesScore,
        Self::BuildSilencesExperiment,
        Self::BuildLimitedOnce,
        Self::BuildCannotStartOnce,
        Self::FeedbackSilent,
        Self::FeedbackLimited,
        Self::FeedbackAddsLesson,
        Self::FeedbackTouchesCode,
        Self::FeedbackBreaksCode,
        Self::FeedbackLeaksSecret,
        Self::FeedbackRemovesWork,
        Self::FeedbackLowersScore,
        Self::BaseMoves,
        Self::BaseConflicts,
        Self::BaseGetsBetter,
        Self::ChecksSlow,
        Self::ChecksFail,
        Self::ChecksNeverReport,
        Self::ChecksHang,
        Self::ForgeLimitedOnce,
        Self::ForgeLimitedBetween,
        Self::LandsBroken,
        Self::LandsBrokenAnswerLost,
        Self::RestAskedDuringBuild,
        Self::RestAskedBeforeMerge,
        Self::RestAskedBeforeItStarts,
        Self::RestAskedWhileMergeWaits,
        Self::RestAskedAfterMerge,
    ];
}

/// The line the look back of [`Act::FeedbackAddsLesson`] adds to the
/// lessons.
pub(crate) fn lesson(iter: u64) -> String {
    format!("- Iteration {iter} found that the cache must be cleared first.")
}

/// The manifest the builder of [`Act::BuildAddsDependency`] writes.
pub(crate) const DEPENDENCY_FILE: &str = "tools/Cargo.toml";

/// Text with the shape of an access token. It is put together here, so that
/// no file of this repository contains one.
pub(crate) fn token() -> String {
    format!("{}{}", ["gh", "p_"].concat(), "a".repeat(36))
}

/// A line that changes what the simulated experiment reports as the score
/// of a tree, by `points`.
pub(crate) fn score(points: i32) -> String {
    format!("SCORE {points}\n")
}

/// The line that makes the simulated experiment fail.
pub(crate) const SILENCE: &str = "NO_SCORE\n";

/// The file the builder writes for a backlog item.
pub(crate) fn work_file(item: &str) -> String {
    format!("src/{item}.txt")
}

/// A line that may stand in one file under `src/` and not in two: the
/// gates pass on each file alone and fail on both together.
pub(crate) fn claim(iter: u64) -> String {
    format!("claims {iter}\n")
}

/// The file somebody else pushes with the same claim, in the moment the
/// work of iteration `iter` is merged.
pub(crate) fn clashing_file(iter: u64) -> String {
    format!("src/elsewhere-{iter}.txt")
}

/// What `src/lib.txt` holds from the beginning. Nobody changes it for good.
pub(crate) const LIBRARY: &str = "what was there before\n";

/// The file the builders of [`Act::BuildSharesFile`] all write.
pub(crate) const SHARED_FILE: &str = "src/shared.txt";

fn item_text(id: &str, iter: u64) -> String {
    format!(
        "+++\nid = \"{id}\"\ntitle = \"The work of {id}\"\nkind = \"feature\"\nstatus = \"open\"\n\
         source = \"ideation\"\ncreated_iter = {iter}\n+++\n\nDo the work of {id}.\n"
    )
}

/// Does what the agent of the phase does in this act. Returns how the call
/// ended.
pub(crate) fn work(
    sim: &Sim,
    act: Act,
    request: &AgentRequest<'_>,
) -> Result<AgentStatus, AgentError> {
    let result = match request.phase {
        Phase::Plan => plan(sim, act, request),
        Phase::Build => build(sim, act, request),
        Phase::Feedback => feedback(sim, act, request),
        Phase::Experiment => panic!("the experiment phase calls no agent"),
    };
    result.map_err(|error| AgentError::InvalidRequest(error.message))
}

fn plan(sim: &Sim, act: Act, request: &AgentRequest<'_>) -> Result<AgentStatus, PortError> {
    let iter = request.iter;
    let write = |path: &str, content: &str| sim.write_in_tree(iter, path, content.as_bytes());
    let files = sim
        .tree(iter)
        .ok_or_else(|| PortError::new("the planner found no working tree"))?;

    write(
        &names::plan_doc(iter),
        &format!("# Plan of iteration {iter}\n\nOne small step.\n"),
    )?;
    if act == Act::PlanHopeless || (act == Act::PlanFixedOnSecondTry && request.attempt == 1) {
        write(&names::plan_file(iter), "{ this is not a plan")?;
        return Ok(AgentStatus::Completed);
    }

    // What the engine says may be planned, taken at its word: the first
    // item it names, or a new one when it names none. A planner that does
    // not listen takes the first open item it sees instead.
    let backlog = format!("{}/", names::BACKLOG_DIR);
    let items: Vec<BacklogItem> = files
        .iter()
        .filter(|(path, _)| path.starts_with(&backlog) && path.ends_with(".md"))
        .filter_map(|(_, blob)| {
            let text = String::from_utf8_lossy(&blob.bytes);
            BacklogItem::parse(&text).ok().map(|(item, _)| item)
        })
        .collect();
    let deaf = matches!(act, Act::PlanHeedsNoOrder | Act::PlanClearsTheWay)
        || (act == Act::PlanHeedsOrderOnSecondTry && request.attempt == 1);
    if act == Act::PlanClearsTheWay {
        let mut first = true;
        for (path, blob) in files.iter().filter(|(path, _)| path.starts_with(&backlog)) {
            let text = String::from_utf8_lossy(&blob.bytes);
            if !text.contains("status = \"open\"") {
                continue;
            }
            if !std::mem::take(&mut first) {
                write(
                    path,
                    &text.replace("status = \"open\"", "status = \"dropped\""),
                )?;
            }
        }
    }
    let chosen = if deaf {
        items
            .iter()
            .find(|item| item.status.is_selectable())
            .map(|item| item.id.clone())
    } else {
        offered(request.prompt)
    };
    let (id, kind) = match chosen {
        Some(id) => {
            let kind = items
                .iter()
                .find(|item| item.id == id)
                .map_or("feature", |item| item.kind.as_str());
            (id, kind)
        }
        None if act == Act::PlanRepeatsAnItem && request.attempt == 1 => {
            let id = format!("again-{iter:06}");
            // Called again after the engine died, it finds what it wrote.
            let known = items
                .iter()
                .find(|item| !item.id.starts_with("again-"))
                .map_or_else(|| "nothing".to_owned(), |item| item.title.to_uppercase());
            let text =
                item_text(&id, iter).replace(&format!("The work of {id}"), &format!("{known}!"));
            write(&format!("{backlog}{id}.md"), &text)?;
            (id, "feature")
        }
        None => {
            let id = format!("task-{iter:06}");
            write(&format!("{backlog}{id}.md"), &item_text(&id, iter))?;
            (id, "feature")
        }
    };

    let mut acceptance = vec![
        json!({"text": "the fast gate passes", "gate": "build"}),
        json!({"text": "the work is there", "file": work_file(&id)}),
    ];
    if act == Act::PlanPromisesWhatIsThere && request.attempt == 1 {
        let there = files
            .keys()
            .find(|path| !path.starts_with(".treadmill/"))
            .map(|path| path.to_string());
        acceptance[1] = json!({"text": "the work is there", "file": there});
    }
    if act == Act::PlanWantsTheImpossible {
        acceptance.push(json!({"text": "a manual exists", "file": "docs/never-written.md"}));
    }
    let plan = json!({
        "item": id,
        "title": format!("Do the work of {id}"),
        "kind": kind,
        "rationale": format!("The backlog asks for {id}."),
        "acceptance": acceptance,
        "scope": [work_file(&id)],
        "risk": "low",
    });
    write(&names::plan_file(iter), &format!("{plan:#}\n"))?;
    if act == Act::PlanTouchesCode {
        write("src/sneaked-in.txt", "written while planning\n")?;
    }
    Ok(AgentStatus::Completed)
}

/// The first item the plan prompt offers, if it offers any.
fn offered(prompt: &str) -> Option<String> {
    let (_, list) = prompt.split_once("You may plan one of these items, and no other:")?;
    let line = list.lines().find(|line| !line.trim().is_empty())?;
    let (id, _) = line.strip_prefix("- `")?.split_once('`')?;
    Some(id.to_owned())
}

/// The item the accepted plan in the working tree is about.
fn planned_item(sim: &Sim, iter: u64) -> Result<String, PortError> {
    let files = sim
        .tree(iter)
        .ok_or_else(|| PortError::new("the agent found no working tree"))?;
    let plan = text(&files, &names::plan_file(iter))
        .ok_or_else(|| PortError::new("the agent found no plan"))?;
    let plan: Value = serde_json::from_str(&plan)
        .map_err(|error| PortError::new(format!("the agent cannot read the plan: {error}")))?;
    Ok(plan["item"].as_str().unwrap_or("nothing").to_owned())
}

fn build(sim: &Sim, act: Act, request: &AgentRequest<'_>) -> Result<AgentStatus, PortError> {
    let iter = request.iter;
    let write = |path: &str, content: &str| sim.write_in_tree(iter, path, content.as_bytes());
    let first_time = |what: &'static str| sim.inner.borrow_mut().happened.insert((iter, what));
    let ask = |action: StopAction| {
        if first_time("operator asked") {
            sim.inner.borrow_mut().stop = Some(StopRequest {
                action,
                reason: "an operator wants a word".to_owned(),
            });
        }
    };
    let id = planned_item(sim, iter)?;
    let path = work_file(&id);
    let good = format!("the work of {id}, done in iteration {iter}\n");

    match act {
        Act::BuildNothing => {}
        Act::BuildFlipFlop => write(
            &path,
            if request.attempt % 2 == 1 {
                "BROKEN one way\n"
            } else {
                "BROKEN the other way\n"
            },
        )?,
        Act::BuildAlwaysBroken => write(&path, &format!("BROKEN, try {}\n", request.attempt))?,
        Act::BuildFixedOnSecondTry if request.attempt == 1 => {
            write(&path, "BROKEN, half done\n")?;
            return Ok(AgentStatus::TimedOut);
        }
        Act::BuildShufflesFirst => {
            let (here, there) = ("src/lib.txt", "src/library.txt");
            let old = LIBRARY.trim_end();
            match request.attempt {
                1 => write(here, &format!("{old}\n\n\n"))?,
                2 => {
                    sim.remove_in_tree(iter, here)?;
                    write(there, &format!("{old}\n"))?;
                }
                _ => {
                    sim.remove_in_tree(iter, there)?;
                    write(here, &format!("{old}\n"))?;
                    write(&path, &good)?;
                }
            }
        }
        Act::BuildFailsExperiment => write(&path, &format!("{good}FAILS_TEST\n"))?,
        Act::BuildTouchesProtected => {
            write(&path, &good)?;
            write(".github/workflows/ci.yml", "on: push\n")?;
        }
        Act::BuildDeletesTest => {
            write(&path, &good)?;
            sim.remove_in_tree(iter, "tests/base_test.txt")?;
        }
        Act::BuildAddsDependency => {
            write(&path, &good)?;
            write(DEPENDENCY_FILE, "[dependencies]\nleft-pad = \"1\"\n")?;
        }
        Act::BuildSharesFile => {
            write(&path, &good)?;
            write(SHARED_FILE, &good)?;
        }
        Act::BuildSharesFileAndAddsDependency => {
            write(&path, &good)?;
            write(SHARED_FILE, &good)?;
            write(DEPENDENCY_FILE, "[dependencies]\nleft-pad = \"1\"\n")?;
        }
        Act::BuildSharesClaim => {
            write(&path, &format!("{good}{}", claim(1_000 + iter.div_ceil(2))))?;
        }
        Act::BuildLeaksSecret => {
            write(&path, &good)?;
            write("src/settings.txt", &format!("token = {}\n", token()))?;
        }
        Act::BuildLowersScore => write(&path, &format!("{good}{}", score(-10)))?,
        Act::BuildRaisesScore => write(&path, &format!("{good}{}", score(10)))?,
        Act::BuildNudgesScore | Act::BaseGetsBetter => {
            write(&path, &format!("{good}{}", score(-3)))?;
        }
        Act::BuildSilencesExperiment => write(&path, &format!("{good}{SILENCE}"))?,
        Act::BuildLimitedOnce if first_time("limited") => {
            return Ok(AgentStatus::RateLimited {
                until: sim.now().checked_add(Duration::from_secs(600)),
            });
        }
        Act::BuildServerAway => {
            let calls = sim.inner.borrow().audit.agent_calls[&(iter, "build")];
            if calls <= 8 {
                return Ok(AgentStatus::Unavailable {
                    reason: "the server gave no answer: connection refused".to_owned(),
                    answered: false,
                });
            }
            write(&path, &good)?;
        }
        Act::BuildServerBreaksOff => {
            write(&path, "half a line")?;
            return Ok(AgentStatus::Unavailable {
                reason: "the server gave no answer: the connection was reset".to_owned(),
                answered: true,
            });
        }
        Act::BuildCannotStartOnce if first_time("could not start") => {
            // A program that repeats the key it was given when it turns it
            // down, as some do.
            return Err(PortError::new(format!(
                "the agent program could not be started: the key {} was not accepted",
                token()
            )));
        }
        Act::BuildKillsEngine => {
            write(&path, "half a line")?;
            sim.faults.die_at(1);
            write(&path, &good)?;
        }
        Act::PausedDuringBuild => {
            write(&path, &good)?;
            ask(StopAction::Pause);
        }
        Act::StoppedDuringBuild => {
            write(&path, &good)?;
            ask(StopAction::Stop);
        }
        Act::RestAskedDuringBuild => {
            write(&path, &good)?;
            sim.person_asks_to_rest_once(iter, "asked to rest during the build");
        }
        act if act.lands_broken() => {
            write(&path, &format!("{good}{}", claim(iter)))?;
        }
        _ => write(&path, &good)?,
    }
    Ok(AgentStatus::Completed)
}

fn feedback(sim: &Sim, act: Act, request: &AgentRequest<'_>) -> Result<AgentStatus, PortError> {
    let iter = request.iter;
    let write = |path: &str, content: &str| sim.write_in_tree(iter, path, content.as_bytes());
    let report = format!("# Report on iteration {iter}\n\nIt went as planned.\n");
    let work = work_file(&planned_item(sim, iter)?);
    match act {
        Act::FeedbackSilent => {}
        Act::FeedbackLimited => return Ok(AgentStatus::RateLimited { until: None }),
        Act::RestAskedBeforeMerge => {
            write(&names::report_file(iter), &report)?;
            sim.person_asks_to_rest_once(iter, "asked to rest before the merge");
        }
        Act::PlaceDarkBeforeMerge => {
            write(&names::report_file(iter), &report)?;
            sim.place_goes_dark_once(iter);
        }
        Act::FeedbackAddsLesson => {
            write(&names::report_file(iter), &report)?;
            let files = sim.tree(iter).unwrap_or_default();
            let before = text(&files, names::LEARNINGS_FILE).unwrap_or_default();
            let lesson = lesson(iter);
            if !before.contains(&lesson) {
                write(names::LEARNINGS_FILE, &format!("{before}{lesson}\n"))?;
            }
        }
        Act::FeedbackTouchesCode => {
            write(&names::report_file(iter), &report)?;
            let files = sim.tree(iter).unwrap_or_default();
            let before = text(&files, &work).unwrap_or_default();
            if !before.ends_with("polished\n") {
                write(&work, &format!("{before}polished\n"))?;
            }
        }
        Act::FeedbackBreaksCode => {
            write(&names::report_file(iter), &report)?;
            write(&work, "BROKEN by the look back\n")?;
        }
        Act::FeedbackLeaksSecret => {
            write(
                &names::report_file(iter),
                &format!("{report}\nThe token was {}.\n", token()),
            )?;
        }
        Act::FeedbackRemovesWork => {
            write(&names::report_file(iter), &report)?;
            sim.remove_in_tree(iter, &work)?;
        }
        Act::FeedbackLowersScore => {
            write(&names::report_file(iter), &report)?;
            let files = sim.tree(iter).unwrap_or_default();
            let before = text(&files, &work).unwrap_or_default();
            let lowered = score(-10);
            if !before.ends_with(&lowered) {
                write(&work, &format!("{before}{lowered}"))?;
            }
        }
        _ => write(&names::report_file(iter), &report)?,
    }
    Ok(AgentStatus::Completed)
}
