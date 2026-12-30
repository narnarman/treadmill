//! A world in memory for the engine to run in: a clock that jumps, a
//! repository and a forge that are maps, agents and gates that follow a
//! script, and a switch that kills everything at a chosen moment.
//!
//! # Dying
//!
//! Every operation that changes the world passes two *points*: one before
//! the change and one after it. [`Faults::die_at`] names a point by its
//! number. When the engine arrives there, the world is dead: that operation
//! and every later one fail, the ledger included, so nothing the engine does
//! from then on leaves a trace. That is what a killed process looks like
//! from outside. Dying before a change and dying after it are both
//! rehearsed, because the second is the case that matters: the change is in
//! the world and the engine never got to write it down.
//!
//! # Checks at the source
//!
//! The world checks what it can at the moment it happens and panics when a
//! rule is broken: a merge of something that no full run of the gates
//! passed on, a merge that touches a protected path, a merge that makes a
//! metric with a ratchet worse than the campaign allows, a second change
//! for one branch, an undoing of a merge that is anything but its exact
//! inverse, a copy of the journal that is written to in the middle of an
//! iteration or by a campaign that keeps none.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use treadmill_agent::{AgentError, AgentFiles, AgentOutcome, AgentRequest, AgentUsage, End};
use treadmill_core::{
    CampaignState, Config, Direction, Event, ExecutorConfig, FailedGate, GateOutcome, GateStatus,
    MergeConfig, MetricConfig, PathChange, Timestamp, failure_fingerprint, gate_verdict,
    looks_like_test,
};
use treadmill_core::{ForgeConfig, WAIT_REVERT, waits_for_a_person};
use treadmill_engine::experiments::{ExperimentReport, ExperimentRun, TrialResult};
use treadmill_engine::gates::{GateAttempt, GateError, GateReport, GateResult, GateRun};
use treadmill_engine::names;
use treadmill_engine::ports::{
    Changed, Forges, Host, JournalMirror, Ledger, MirrorState, PortError, RecordError, Runner,
    StopRequest, TakeIn, Workspace,
};
use treadmill_forge::{
    Change, ChangeId, ChangeSpec, ChangeState, CheckState, CheckSummary, ControlPlace,
    ControlSignals, Forge, ForgeError, MergeRequest, MergeResult, Oid,
};
use treadmill_proc::Cancel;

use crate::agents::{self, Act};
use crate::checks::Checker;
use crate::shared::{Cell, RefCell};

/// The base branch of every simulated campaign.
pub(crate) const BASE: &str = "main";

/// Files below this directory are ignored by the simulated repository, as
/// a build cache would be.
pub(crate) const IGNORED_DIR: &str = "cache/";

// ---------------------------------------------------------------------------
// Faults
// ---------------------------------------------------------------------------

/// Where the world dies, and how often it merely stumbles.
#[derive(Default)]
pub(crate) struct Faults {
    points: Cell<u64>,
    die_at: Cell<Option<u64>>,
    dead: Cell<bool>,
    /// State of the generator behind [`hiccup`](Self::hiccup) and the
    /// chance of one, in a thousand. Zero means never.
    noise: Cell<(u64, u32)>,
}

impl Faults {
    /// How many points have been passed.
    pub(crate) fn points(&self) -> u64 {
        self.points.get()
    }

    /// The world dies at the point with this number, counted from the next
    /// one as 1.
    pub(crate) fn die_at(&self, point: u64) {
        self.die_at.set(Some(self.points.get() + point));
    }

    pub(crate) fn is_dead(&self) -> bool {
        self.dead.get()
    }

    /// A new process starts in the world the dead one left.
    pub(crate) fn revive(&self) {
        self.dead.set(false);
        self.die_at.set(None);
    }

    /// Operations fail at random from now on, `per_mille` times in a
    /// thousand, without the world dying.
    pub(crate) fn stumble(&self, seed: u64, per_mille: u32) {
        self.noise.set((seed | 1, per_mille));
    }

    fn dead_error() -> PortError {
        PortError::new("the simulated process is dead")
    }

    /// Fails when the world is dead.
    pub(crate) fn alive(&self) -> Result<(), PortError> {
        if self.dead.get() {
            Err(Self::dead_error())
        } else {
            Ok(())
        }
    }

    /// A place where the process can die.
    pub(crate) fn point(&self) -> Result<(), PortError> {
        self.alive()?;
        let point = self.points.get() + 1;
        self.points.set(point);
        if self.die_at.get() == Some(point) {
            self.dead.set(true);
            return Err(Self::dead_error());
        }
        Ok(())
    }

    /// Whether this operation stumbles.
    pub(crate) fn hiccup(&self) -> bool {
        let (mut state, per_mille) = self.noise.get();
        if per_mille == 0 {
            return false;
        }
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        self.noise.set((state, per_mille));
        state % 1000 < u64::from(per_mille)
    }
}

// ---------------------------------------------------------------------------
// The ledger
// ---------------------------------------------------------------------------

/// What the world can see of the journal: enough to keep a copy of it.
#[derive(Default)]
pub(crate) struct JournalView {
    /// How many records the journal holds.
    pub(crate) records: Cell<u64>,
    /// Whether the last of them leaves an iteration open.
    pub(crate) open: Cell<bool>,
    /// The number the next iteration gets.
    pub(crate) next_iter: Cell<u64>,
    /// The changes that lie with a person, and what the wait for each is
    /// called.
    pub(crate) with_a_person: RefCell<Vec<(u64, String)>>,
}

/// What people ask of the campaign through the forge, as it is at this
/// moment. The ledger's checker reads it: nothing may start while it says
/// that the campaign is to rest.
#[derive(Default)]
pub(crate) struct Signals {
    /// The stop signal is on the place the campaign is steered from.
    pub(crate) stop: Cell<bool>,
}

/// A ledger in memory. It dies with the world.
pub(crate) struct SimLedger {
    faults: Arc<Faults>,
    view: Arc<JournalView>,
    signals: Arc<Signals>,
    state: CampaignState,
    checker: Checker,
    /// Every event recorded, when the test wants them kept.
    pub(crate) events: Option<Vec<Event>>,
    /// When each of them was recorded.
    times: Vec<Timestamp>,
    pub(crate) recorded: u64,
}

impl SimLedger {
    /// A ledger with a campaign that is attached to the simulated
    /// repository.
    pub(crate) fn new(
        faults: Arc<Faults>,
        view: Arc<JournalView>,
        signals: Arc<Signals>,
        breaker_threshold: u32,
        item_max_attempts: u32,
        keep_events: bool,
    ) -> Self {
        let mut ledger = Self {
            faults,
            view,
            signals,
            state: CampaignState::new(),
            checker: Checker::new(breaker_threshold, item_max_attempts),
            events: keep_events.then(Vec::new),
            times: Vec::new(),
            recorded: 0,
        };
        let start = Timestamp::UNIX_EPOCH;
        for event in [
            Event::CampaignCreated {
                name: "sim".to_owned(),
                mission: "keep the wheel turning".to_owned(),
            },
            Event::CampaignAttached {
                repo: "/sim/remote".to_owned(),
                base: BASE.to_owned(),
            },
        ] {
            ledger.state.apply(start, &event).unwrap();
            ledger.written();
        }
        ledger
    }

    /// The journal has one record more.
    fn written(&self) {
        self.view.records.set(self.view.records.get() + 1);
        self.view.open.set(self.state.current().is_some());
        self.view.next_iter.set(self.state.next_iter);
        *self.view.with_a_person.borrow_mut() = self
            .state
            .waits
            .iter()
            .filter(|(_, wait)| waits_for_a_person(&wait.reason))
            .map(|(iter, wait)| (*iter, wait.reason.clone()))
            .collect();
    }

    /// The events that were kept, each with the time it was recorded.
    pub(crate) fn timed_events(&self) -> impl Iterator<Item = (Timestamp, &Event)> {
        self.times.iter().copied().zip(self.events.iter().flatten())
    }

    pub(crate) fn new_tick(&mut self) {
        self.checker.new_tick();
    }

    pub(crate) fn checker(&self) -> &Checker {
        &self.checker
    }

    /// An operator's command, written straight into the ledger.
    pub(crate) fn operator(&mut self, now: Timestamp, event: &Event) {
        self.checker
            .observe(&self.state, event, self.signals.stop.get());
        self.state.apply(now, event).unwrap();
        self.written();
    }
}

impl Ledger for SimLedger {
    fn state(&self) -> &CampaignState {
        &self.state
    }

    fn record(&mut self, now: Timestamp, event: &Event) -> Result<(), RecordError> {
        let storage = |error: PortError| RecordError::Storage(error.message.into());
        self.faults.point().map_err(storage)?;
        self.checker
            .observe(&self.state, event, self.signals.stop.get());
        self.state
            .apply(now, event)
            .map_err(|error| RecordError::Refused {
                kind: event.kind(),
                reason: error.to_string(),
            })?;
        if let Some(events) = &mut self.events {
            events.push(event.clone());
            self.times.push(now);
        }
        self.recorded += 1;
        self.written();
        // Dying here is dying after the record was made durable and before
        // the engine learned that it was.
        self.faults.point().map_err(storage)?;
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Objects
// ---------------------------------------------------------------------------

/// The content of a file, with a hash that makes trees cheap to compare.
#[derive(Clone, Debug)]
pub(crate) struct Blob {
    hash: u64,
    pub(crate) bytes: Arc<[u8]>,
}

impl PartialEq for Blob {
    fn eq(&self, other: &Self) -> bool {
        self.hash == other.hash && self.bytes == other.bytes
    }
}

impl Blob {
    pub(crate) fn new(bytes: &[u8]) -> Self {
        let mut hasher = Fnv::new(0xcbf2_9ce4_8422_2325);
        hasher.write(bytes);
        Self {
            hash: hasher.0,
            bytes: Arc::from(bytes),
        }
    }
}

/// Files by path.
pub(crate) type Files = BTreeMap<Arc<str>, Blob>;

pub(crate) fn put(files: &mut Files, path: &str, content: impl AsRef<[u8]>) {
    files.insert(Arc::from(path), Blob::new(content.as_ref()));
}

pub(crate) fn text(files: &Files, path: &str) -> Option<String> {
    files
        .get(path)
        .map(|blob| String::from_utf8_lossy(&blob.bytes).into_owned())
}

fn is_ignored(path: &str) -> bool {
    path.starts_with(IGNORED_DIR)
}

fn tracked(files: &Files) -> Files {
    files
        .iter()
        .filter(|(path, _)| !is_ignored(path))
        .map(|(path, blob)| (Arc::clone(path), blob.clone()))
        .collect()
}

/// `tree`, with the ignored files of `worktree` left where they are.
fn checked_out(tree: &Files, worktree: &Files) -> Files {
    let mut files = tree.clone();
    for (path, blob) in worktree {
        if is_ignored(path) {
            files.insert(Arc::clone(path), blob.clone());
        }
    }
    files
}

struct Fnv(u64);

impl Fnv {
    const fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn write(&mut self, bytes: &[u8]) {
        for byte in bytes {
            self.0 ^= u64::from(*byte);
            self.0 = self.0.wrapping_mul(0x0000_0100_0000_01b3);
        }
        // A separator, so that ("ab", "c") and ("a", "bc") differ.
        self.0 ^= 0xff;
        self.0 = self.0.wrapping_mul(0x0000_0100_0000_01b3);
    }
}

fn object_id(feed: impl Fn(&mut Fnv)) -> Oid {
    let mut one = Fnv::new(0xcbf2_9ce4_8422_2325);
    let mut two = Fnv::new(0x9e37_79b9_7f4a_7c15);
    feed(&mut one);
    feed(&mut two);
    format!("{:016x}{:016x}{:08x}", one.0, two.0, (one.0 ^ two.0) >> 32)
        .parse()
        .unwrap()
}

fn tree_id(files: &Files) -> Oid {
    object_id(|hasher| {
        hasher.write(b"tree");
        for (path, blob) in files {
            hasher.write(path.as_bytes());
            hasher.write(&blob.hash.to_le_bytes());
        }
    })
}

#[derive(Clone, Debug)]
struct Commit {
    tree: Oid,
    parents: Vec<Oid>,
    /// The first line of the message.
    subject: String,
}

/// One run of gates, as the world saw it.
pub(crate) struct GateNote {
    pub(crate) iter: u64,
    /// The tracked files the gates looked at.
    pub(crate) tree: Arc<Files>,
    pub(crate) gates: Vec<String>,
    pub(crate) passed: bool,
    /// Whether the tree held nothing but tracked files when they began, as
    /// a fresh checkout would.
    pub(crate) fresh: bool,
}

/// One merge the forge carried out for the engine.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MergeNote {
    pub(crate) head_branch: String,
    pub(crate) head: Oid,
    /// The commit the merge put on the base branch.
    pub(crate) commit: Oid,
}

/// What happened in the world that cannot be taken back, for the checks.
#[derive(Default)]
pub(crate) struct Audit {
    pub(crate) agent_calls: BTreeMap<(u64, &'static str), u32>,
    /// What the agent was last told in each phase of each iteration.
    pub(crate) prompts: BTreeMap<(u64, &'static str), String>,
    pub(crate) gate_runs: Vec<GateNote>,
    /// Every run of the experiments: the iteration whose working tree they
    /// ran in, and the tracked files they measured.
    pub(crate) measurements: Vec<(u64, Arc<Files>)>,
    pub(crate) changes_opened: BTreeMap<String, u32>,
    pub(crate) changes_closed: BTreeMap<String, u32>,
    pub(crate) merges: Vec<MergeNote>,
    pub(crate) pushes: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Standing {
    Open,
    Merged(Option<Oid>),
    Closed(Option<String>),
}

#[derive(Clone, Debug)]
struct SimChange {
    base: String,
    title: String,
    draft: bool,
    standing: Standing,
    opened_base: Oid,
    /// The merge commit, kept from before it is pushed, so that a merge
    /// that was cut short can be recognised.
    pin: Option<Oid>,
    comments: BTreeMap<String, String>,
    held: bool,
    /// The engine marked it as left to a person.
    flagged: bool,
}

/// The place at the forge the campaign is steered from: its control issue.
/// Whether the stop signal is on it is in [`Signals`].
#[derive(Default)]
pub(crate) struct Control {
    /// The campaign has such a place: its configuration names one.
    pub(crate) there: bool,
    /// What the engine was told when it last looked.
    pub(crate) seen: Option<bool>,
    /// How often the engine has looked.
    pub(crate) looks: u64,
    /// The engine's notes there, by marker.
    pub(crate) notes: BTreeMap<String, String>,
    /// How often a note was written or replaced.
    pub(crate) note_writes: u64,
    /// The place cannot be read: every look fails.
    pub(crate) unreadable: bool,
    /// Nothing can be written there.
    pub(crate) notes_refused: bool,
    /// The next look finds the forge out of requests.
    pub(crate) limit_next_look: bool,
    /// The forge lets the engine mark no change as left to a person: its
    /// token may not write labels.
    pub(crate) flags_refused: bool,
}

/// The copy of the journal on its branch at the remote.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct JournalCopy {
    /// How many of the journal's records it holds, from the first on.
    pub(crate) ours: u64,
    /// Records after those that this journal does not have: somebody took
    /// the campaign up from the copy and went on with it.
    pub(crate) foreign: u64,
}

/// Everything in the world that can change.
#[derive(Default)]
pub(crate) struct Inner {
    pub(crate) env: BTreeMap<String, Vec<u8>>,
    pub(crate) records: BTreeMap<String, Vec<u8>>,
    pub(crate) stop: Option<StopRequest>,

    trees: BTreeMap<Oid, Arc<Files>>,
    commits: BTreeMap<Oid, Commit>,
    pub(crate) remote: BTreeMap<String, Oid>,
    pub(crate) local: BTreeMap<u64, Oid>,
    pub(crate) worktrees: BTreeMap<u64, Files>,

    changes: BTreeMap<String, SimChange>,

    /// The place the campaign is steered from at the forge.
    pub(crate) control: Control,

    /// The copy of the journal at the remote, once there is one.
    pub(crate) mirror: Option<JournalCopy>,
    /// The branch the configuration keeps that copy on, if it keeps one.
    pub(crate) mirror_branch: Option<String>,
    /// How often the copy was written to.
    pub(crate) mirror_pushes: u64,
    /// The branch of the copy cannot be reached: looks and pushes fail.
    pub(crate) mirror_down: bool,
    /// Somebody takes the campaign up from the copy at the very moment the
    /// engine next pushes to it.
    pub(crate) mirror_taken_at_next_push: bool,

    pub(crate) audit: Audit,
    /// The names of all gates of the configuration: a run of exactly these
    /// is a full run.
    pub(crate) all_gates: Vec<String>,
    /// What each of those gates runs, in the same order.
    rules: Vec<String>,
    /// The experiments of the configuration: the name of each and what it
    /// runs.
    experiments: Vec<(String, String)>,
    /// The metrics of the configuration.
    metrics: Vec<MetricConfig>,
    /// Things that happen once: an agent's usage limit, a push by somebody
    /// else. The world remembers them across the death of an engine.
    pub(crate) happened: BTreeSet<(u64, &'static str)>,
    gate_runs: u64,
    /// When the forge was first asked about the checks of a branch.
    checks_first_asked: BTreeMap<String, i64>,
    /// What the forge last said about the checks of a commit.
    pub(crate) checks_said: BTreeMap<Oid, CheckState>,
    /// Looks at the change of an iteration that came after the iteration
    /// was over, by iteration.
    looks_after_the_end: BTreeMap<u64, u64>,
    /// Which of those looks finds the forge out of requests, where a test
    /// asked for one.
    limited_looks: BTreeMap<u64, u64>,
    /// How often the forge was asked for a change.
    pub(crate) forge_looks: u64,
    /// Commits that exist on the remote only: the ones other people pushed
    /// and the ones the forge made by merging. The engine's repository gets
    /// them with a fetch of the base branch, and can do nothing with them
    /// before that. The forge is a service elsewhere, as GitHub is: it
    /// names commits and fetches nothing for the engine.
    unfetched: BTreeSet<Oid>,
}

impl Inner {
    fn store_tree(&mut self, files: Files) -> Oid {
        let id = tree_id(&files);
        self.trees
            .entry(id.clone())
            .or_insert_with(|| Arc::new(files));
        id
    }

    /// The files of a tree, or of the tree of a commit.
    pub(crate) fn files(&self, id: &Oid) -> Result<Arc<Files>, PortError> {
        let tree = self.commits.get(id).map_or(id, |commit| &commit.tree);
        self.trees
            .get(tree)
            .cloned()
            .ok_or_else(|| PortError::new(format!("the repository has no object {id}")))
    }

    fn commit(&mut self, tree: Oid, parents: Vec<Oid>, message: &str) -> Oid {
        let id = object_id(|hasher| {
            hasher.write(b"commit");
            hasher.write(tree.as_str().as_bytes());
            for parent in &parents {
                hasher.write(parent.as_str().as_bytes());
            }
            hasher.write(message.as_bytes());
        });
        self.commits.entry(id.clone()).or_insert(Commit {
            tree,
            parents,
            subject: message.lines().next().unwrap_or("").trim().to_owned(),
        });
        id
    }

    /// Refuses a commit the engine's repository does not hold yet.
    fn held(&self, commit: &Oid) -> Result<(), PortError> {
        if self.unfetched.contains(commit) {
            return Err(PortError::new(format!(
                "the repository has no object {commit}: it was not fetched"
            )));
        }
        Ok(())
    }

    fn tree_of(&self, commit: &Oid) -> Result<Oid, PortError> {
        self.commits
            .get(commit)
            .map(|commit| commit.tree.clone())
            .ok_or_else(|| PortError::new(format!("the repository has no commit {commit}")))
    }

    fn ancestors(&self, of: &Oid) -> BTreeSet<Oid> {
        let mut seen = BTreeSet::new();
        let mut queue = vec![of.clone()];
        while let Some(next) = queue.pop() {
            if !seen.insert(next.clone()) {
                continue;
            }
            if let Some(commit) = self.commits.get(&next) {
                queue.extend(commit.parents.iter().cloned());
            }
        }
        seen
    }

    /// Whether `old` is `new` or one of the commits `new` was built on.
    pub(crate) fn is_ancestor(&self, old: &Oid, new: &Oid) -> bool {
        old == new || self.ancestors(new).contains(old)
    }

    fn merge_base(&self, one: &Oid, other: &Oid) -> Option<Oid> {
        let reachable = self.ancestors(one);
        // Breadth first from the other side: the first hit is the nearest.
        let mut seen = BTreeSet::new();
        let mut queue = std::collections::VecDeque::from([other.clone()]);
        while let Some(next) = queue.pop_front() {
            if reachable.contains(&next) {
                return Some(next);
            }
            if !seen.insert(next.clone()) {
                continue;
            }
            if let Some(commit) = self.commits.get(&next) {
                queue.extend(commit.parents.iter().cloned());
            }
        }
        None
    }

    /// What the gates of the configuration have against `files`.
    fn wrong_with(&self, files: &Files) -> Option<String> {
        self.all_gates
            .iter()
            .zip(&self.rules)
            .find_map(|(gate, rule)| objection(gate, rule, files))
    }

    /// The value of a metric on `files`. Nobody runs an experiment for
    /// this: the world knows. Every trial of a simulated experiment reports
    /// the same, so the value is the same whichever way the trials are
    /// combined.
    fn value_of(&self, metric: &MetricConfig, files: &Files) -> Option<f64> {
        let (_, rule) = self
            .experiments
            .iter()
            .find(|(name, _)| name == metric.experiment())?;
        reported(metric.experiment(), rule, files)
            .ok()?
            .get(metric.key())
            .copied()
    }

    fn worktree(&self, iter: u64) -> Result<&Files, PortError> {
        self.worktrees
            .get(&iter)
            .ok_or_else(|| PortError::new(format!("iteration {iter} has no working tree")))
    }

    fn local_head(&self, iter: u64) -> Result<Oid, PortError> {
        self.local
            .get(&iter)
            .cloned()
            .ok_or_else(|| PortError::new(format!("iteration {iter} has no branch")))
    }

    /// Brings a change in line with what the remote shows. This is where a
    /// merge that was cut short after its push is completed, and where what
    /// a person did by hand is noticed.
    fn refresh(&mut self, head: &str) {
        let Some(change) = self.changes.get(head) else {
            return;
        };
        if change.standing != Standing::Open {
            return;
        }
        let base = self.remote.get(&change.base).cloned();
        let standing = match (&change.pin, &base, self.remote.get(head)) {
            (Some(pin), Some(base), _) if self.is_ancestor(pin, base) => {
                Some(Standing::Merged(Some(pin.clone())))
            }
            (_, _, None) => Some(Standing::Closed(Some("the branch is gone".to_owned()))),
            (_, Some(base), Some(tip)) if self.is_ancestor(tip, base) => {
                Some(if self.is_ancestor(tip, &change.opened_base) {
                    Standing::Closed(Some("the branch has nothing of its own".to_owned()))
                } else {
                    Standing::Merged(None)
                })
            }
            _ => None,
        };
        if let (Some(standing), Some(change)) = (standing, self.changes.get_mut(head)) {
            if matches!(standing, Standing::Closed(_)) {
                *self
                    .audit
                    .changes_closed
                    .entry(head.to_owned())
                    .or_default() += 1;
            }
            change.standing = standing;
            change.pin = None;
        }
    }

    fn change(&self, head: &str) -> Option<Change> {
        let change = self.changes.get(head)?;
        Some(Change {
            id: ChangeId::new(head),
            head: head.to_owned(),
            base: change.base.clone(),
            title: change.title.clone(),
            draft: change.draft,
            state: match &change.standing {
                Standing::Open => ChangeState::Open,
                Standing::Merged(commit) => ChangeState::Merged {
                    commit: commit.clone(),
                },
                Standing::Closed(reason) => ChangeState::Closed {
                    reason: reason.clone(),
                },
            },
            head_commit: self.remote.get(head).cloned(),
            held: change.held,
            flagged: change.flagged,
            url: None,
        })
    }
}

/// What differs between two sets of files.
fn compare(from: &Files, to: &Files) -> Vec<Changed> {
    let lines = |blob: &Blob| blob.bytes.iter().filter(|byte| **byte == b'\n').count() as u64;
    let mut changed = Vec::new();
    for (path, old) in from {
        match to.get(path) {
            None => changed.push(Changed {
                path: path.to_string(),
                change: PathChange::Deleted,
                lines: Some((0, lines(old))),
                nested_repository: false,
                symlink: false,
                was_symlink: false,
            }),
            Some(new) if new != old => changed.push(Changed {
                path: path.to_string(),
                change: PathChange::Modified,
                lines: Some((lines(new), lines(old))),
                nested_repository: false,
                symlink: false,
                was_symlink: false,
            }),
            Some(_) => {}
        }
    }
    for (path, new) in to {
        if !from.contains_key(path) {
            changed.push(Changed {
                path: path.to_string(),
                change: PathChange::Added,
                lines: Some((lines(new), 0)),
                nested_repository: false,
                symlink: false,
                was_symlink: false,
            });
        }
    }
    changed.sort_by(|left, right| left.path.cmp(&right.path));
    changed
}

/// Joins two sets of files that grew from `origin`. `Err` lists the paths
/// both sides changed in different ways.
fn three_way(origin: &Files, ours: &Files, theirs: &Files) -> Result<Files, Vec<String>> {
    let mut merged = Files::new();
    let mut conflicts = Vec::new();
    let paths: BTreeSet<&Arc<str>> = origin
        .keys()
        .chain(ours.keys())
        .chain(theirs.keys())
        .collect();
    for path in paths {
        let (was, mine, other) = (origin.get(path), ours.get(path), theirs.get(path));
        let result = if mine == other || other == was {
            mine
        } else if mine == was {
            other
        } else {
            conflicts.push(path.to_string());
            continue;
        };
        if let Some(blob) = result {
            merged.insert(Arc::clone(path), blob.clone());
        }
    }
    if conflicts.is_empty() {
        Ok(merged)
    } else {
        Err(conflicts)
    }
}

/// The number of the iteration whose work a branch carries.
pub(crate) fn iteration_of(branch: &str) -> Option<u64> {
    branch.strip_prefix("treadmill/i")?.parse().ok()
}

/// The number of the iteration whose merge a branch undoes.
pub(crate) fn revert_of(branch: &str) -> Option<u64> {
    branch.strip_prefix("treadmill/revert-i")?.parse().ok()
}

/// What a simulated gate that runs `rule` has against `files`. The command
/// of a simulated gate is a list of clauses:
///
/// ```text
/// refuse WORD     fail when a file under src/ contains WORD
/// unique WORD     fail when a line that begins with WORD stands in two
///                 files under src/: each file is fine, the two together
///                 are not
/// leave PATH      write a file into the tree, as a build would
/// ```
fn objection(gate: &str, rule: &str, files: &Files) -> Option<String> {
    let sources = || files.iter().filter(|(path, _)| path.starts_with("src/"));
    let mut problem = None;
    for clause in rule.split(';').map(str::trim) {
        match clause.split_once(' ') {
            Some(("refuse", word)) => {
                let found = sources().any(|(_, blob)| {
                    blob.bytes
                        .windows(word.len())
                        .any(|window| window == word.as_bytes())
                });
                if found {
                    problem = Some(format!("found {word}"));
                }
            }
            Some(("unique", word)) => {
                let mut seen: BTreeMap<String, &str> = BTreeMap::new();
                for (path, blob) in sources() {
                    let text = String::from_utf8_lossy(&blob.bytes);
                    for line in text.lines().filter(|line| line.starts_with(word)) {
                        if let Some(first) = seen.insert(line.to_owned(), path)
                            && first != &**path
                        {
                            problem = Some(format!("{line:?} is in {first} and in {path}"));
                        }
                    }
                }
            }
            Some(("leave", _)) => {}
            _ => panic!("the simulated gate {gate} has the unknown clause {clause:?}"),
        }
    }
    problem
}

/// The score of a tree in which no file under `src/` says anything about
/// it.
pub(crate) const PLAIN_SCORE: f64 = 100.0;

/// What a trial of a simulated experiment that runs `rule` reports about
/// `files`, or why it reports nothing. The command of a simulated
/// experiment is a list of clauses:
///
/// ```text
/// sum WORD        report `score`: a hundred, and every number that follows
///                 WORD at the start of a line in a file under src/, added
///                 to it
/// fail WORD       report nothing when a file under src/ contains WORD
/// leave PATH      write a file into the tree, as a benchmark would
/// ```
///
/// Every trial also reports `files`, the number of files under `src/`.
fn reported(experiment: &str, rule: &str, files: &Files) -> Result<BTreeMap<String, f64>, String> {
    let sources = || files.iter().filter(|(path, _)| path.starts_with("src/"));
    let mut values = BTreeMap::new();
    #[allow(clippy::cast_precision_loss, reason = "a handful of files")]
    values.insert("files".to_owned(), sources().count() as f64);
    for clause in rule.split(';').map(str::trim) {
        match clause.split_once(' ') {
            Some(("sum", word)) => {
                let mut score = PLAIN_SCORE;
                for (_, blob) in sources() {
                    let text = String::from_utf8_lossy(&blob.bytes);
                    score += text
                        .lines()
                        .filter_map(|line| line.strip_prefix(word)?.trim().parse::<f64>().ok())
                        .sum::<f64>();
                }
                values.insert("score".to_owned(), score);
            }
            Some(("fail", word)) => {
                let found = sources().any(|(_, blob)| {
                    blob.bytes
                        .windows(word.len())
                        .any(|window| window == word.as_bytes())
                });
                if found {
                    return Err(format!("the command exited with code 1 (found {word})"));
                }
            }
            Some(("leave", _)) => {}
            _ => panic!("the simulated experiment {experiment} has the unknown clause {clause:?}"),
        }
    }
    Ok(values)
}

// ---------------------------------------------------------------------------
// The world
// ---------------------------------------------------------------------------

/// The simulated world. One value is the host, the repository, the forge
/// and the runner of programs at once.
pub(crate) struct Sim {
    pub(crate) faults: Arc<Faults>,
    /// What the ledger of the campaign shows of itself.
    pub(crate) journal: Arc<JournalView>,
    /// What people ask of the campaign through the forge.
    pub(crate) signals: Arc<Signals>,
    clock: Cell<i64>,
    pub(crate) inner: RefCell<Inner>,
    /// A person looks at the changes that lie with them whenever an agent
    /// is called, and not only when the campaign has come to rest.
    pub(crate) attentive: Cell<bool>,
    /// How many agents are at work, and the most there ever were.
    pub(crate) busy: Cell<(u32, u32)>,
    /// How long an agent takes on the clock of the machine.
    pub(crate) takes: Cell<Duration>,
    /// What the agents do in each iteration.
    script: Box<dyn Fn(u64) -> Act + Send + Sync>,
}

impl Sim {
    /// A world whose remote repository holds `seed` on its base branch.
    /// `config` is the configuration in that seed: the world knows what the
    /// gates and the experiments of the campaign make of a tree, and what
    /// its metrics may do.
    pub(crate) fn new(
        seed: &Files,
        config: &Config,
        script: impl Fn(u64) -> Act + Send + Sync + 'static,
    ) -> Self {
        let mut inner = Inner {
            all_gates: config.gates.iter().map(|gate| gate.name.clone()).collect(),
            rules: config.gates.iter().map(|gate| gate.run.clone()).collect(),
            experiments: config
                .experiments
                .iter()
                .map(|experiment| (experiment.name.clone(), experiment.run.clone()))
                .collect(),
            metrics: config.metrics.clone(),
            mirror_branch: config.ledger.mirror_branch.clone(),
            control: Control {
                there: matches!(
                    &config.forge,
                    ForgeConfig::Github(github) if github.control_issue.is_some()
                ),
                ..Control::default()
            },
            ..Inner::default()
        };
        let tree = inner.store_tree(seed.clone());
        let commit = inner.commit(tree, Vec::new(), "Seed\n");
        inner.remote.insert(BASE.to_owned(), commit);
        Self {
            faults: Arc::new(Faults::default()),
            journal: Arc::new(JournalView::default()),
            signals: Arc::new(Signals::default()),
            // A round date, so that times in failures are readable.
            clock: Cell::new(1_800_000_000_000_000),
            inner: RefCell::new(inner),
            attentive: Cell::new(false),
            busy: Cell::new((0, 0)),
            takes: Cell::new(Duration::ZERO),
            script: Box::new(script),
        }
    }

    pub(crate) fn act(&self, iter: u64) -> Act {
        (self.script)(iter)
    }

    pub(crate) fn advance(&self, by: Duration) {
        let micros = i64::try_from(by.as_micros()).unwrap();
        self.clock.change(|now| now + micros);
    }

    /// Moves the clock forward to `time`, if it is not there yet.
    pub(crate) fn wait_until(&self, time: Timestamp) {
        self.clock.change(|now| now.max(time.as_micros()));
    }

    /// An operation that only looks.
    fn look<T>(
        &self,
        read: impl FnOnce(&mut Inner) -> Result<T, PortError>,
    ) -> Result<T, PortError> {
        self.faults.alive()?;
        if self.faults.hiccup() {
            return Err(PortError::new("the simulated world stumbled"));
        }
        read(&mut self.inner.borrow_mut())
    }

    /// An operation that changes the world: the process can die before the
    /// change and after it, and it can stumble on either side.
    fn effect<T>(
        &self,
        change: impl FnOnce(&mut Inner) -> Result<T, PortError>,
    ) -> Result<T, PortError> {
        self.faults.point()?;
        if self.faults.hiccup() {
            return Err(PortError::new(
                "the simulated world stumbled before a change",
            ));
        }
        let value = change(&mut self.inner.borrow_mut())?;
        self.advance(Duration::from_millis(1));
        self.faults.point()?;
        if self.faults.hiccup() {
            return Err(PortError::new(
                "the simulated world stumbled after a change",
            ));
        }
        Ok(value)
    }

    /// A file an agent or a gate writes into a working tree.
    pub(crate) fn write_in_tree(
        &self,
        iter: u64,
        path: &str,
        content: &[u8],
    ) -> Result<(), PortError> {
        self.faults.point()?;
        let mut inner = self.inner.borrow_mut();
        let Some(files) = inner.worktrees.get_mut(&iter) else {
            return Err(PortError::new(format!(
                "iteration {iter} has no working tree"
            )));
        };
        put(files, path, content);
        Ok(())
    }

    pub(crate) fn remove_in_tree(&self, iter: u64, path: &str) -> Result<(), PortError> {
        self.faults.point()?;
        if let Some(files) = self.inner.borrow_mut().worktrees.get_mut(&iter) {
            files.remove(path);
        }
        Ok(())
    }

    /// The working tree of an iteration as it is now.
    pub(crate) fn tree(&self, iter: u64) -> Option<Files> {
        self.inner.borrow().worktrees.get(&iter).cloned()
    }

    /// The files on the base branch at the remote.
    pub(crate) fn base_files(&self) -> Arc<Files> {
        let inner = self.inner.borrow();
        inner.files(&inner.remote[BASE]).unwrap()
    }

    /// What the gates have against the base branch as it is, if anything.
    /// Nobody runs a gate for this: the world knows.
    pub(crate) fn wrong_with_base(&self) -> Option<String> {
        let inner = self.inner.borrow();
        let files = inner.files(&inner.remote[BASE]).unwrap();
        inner.wrong_with(&files)
    }

    /// The value of the metric `name` on the base branch as it is. Nobody
    /// runs an experiment for this: the world knows.
    pub(crate) fn base_value(&self, name: &str) -> Option<f64> {
        let inner = self.inner.borrow();
        let files = inner.files(&inner.remote[BASE]).unwrap();
        let metric = inner.metrics.iter().find(|metric| metric.name == name)?;
        inner.value_of(metric, &files)
    }

    // -- People ------------------------------------------------------------

    /// Somebody puts the stop signal on the place the campaign is steered
    /// from. A campaign without such a place is not listening, and nothing
    /// is put anywhere.
    pub(crate) fn person_asks_to_rest(&self) {
        if self.inner.borrow().control.there {
            self.signals.stop.set(true);
        }
    }

    /// Somebody takes the stop signal off again.
    pub(crate) fn person_lets_it_go_on(&self) {
        self.signals.stop.set(false);
    }

    /// Whether the stop signal is on the place the campaign is steered
    /// from.
    pub(crate) fn asked_to_rest(&self) -> bool {
        self.signals.stop.get()
    }

    /// The same request, made once for the iteration `iter` at the moment
    /// `what` names.
    pub(crate) fn person_asks_to_rest_once(&self, iter: u64, what: &'static str) {
        if self.inner.borrow_mut().happened.insert((iter, what)) {
            self.person_asks_to_rest();
        }
    }

    /// The person who asks the campaign to rest between two iterations,
    /// when the script of the iteration that would start next says so. It
    /// happens once, at the moment the engine looks.
    fn asked_before_the_next_iteration(&self) {
        let next = self.journal.next_iter.get();
        if !self.journal.open.get() && self.act(next) == Act::RestAskedBeforeItStarts {
            self.person_asks_to_rest_once(next, "asked to rest before it started");
        }
    }

    /// The engine's note at the place the campaign is steered from.
    pub(crate) fn control_note(&self) -> Option<String> {
        let inner = self.inner.borrow();
        assert!(inner.control.notes.len() <= 1, "one campaign, one note");
        inner.control.notes.values().next().cloned()
    }

    /// The place the campaign is steered from stops answering, once for
    /// the iteration `iter`. Whoever repairs it clears
    /// [`Control::unreadable`].
    pub(crate) fn place_goes_dark_once(&self, iter: u64) {
        let mut inner = self.inner.borrow_mut();
        if inner.happened.insert((iter, "the place went dark")) {
            inner.control.unreadable = true;
        }
    }

    /// Whether the engine marked the change of the branch `head` as left
    /// to a person.
    pub(crate) fn flagged(&self, head: &str) -> bool {
        self.inner
            .borrow()
            .changes
            .get(head)
            .is_some_and(|change| change.flagged)
    }

    /// Somebody restores the journal from its copy on another machine and
    /// goes on with the campaign there: the copy now holds a record this
    /// journal does not have.
    pub(crate) fn somebody_takes_the_campaign_up(&self) {
        self.inner
            .borrow_mut()
            .mirror
            .get_or_insert_with(JournalCopy::default)
            .foreign += 1;
    }

    /// Somebody pushes a commit to the base branch.
    pub(crate) fn person_pushes(&self, path: &str, content: &str) {
        let mut inner = self.inner.borrow_mut();
        let base = inner.remote[BASE].clone();
        let mut files = (*inner.files(&base).unwrap()).clone();
        put(&mut files, path, content);
        let tree = inner.store_tree(files);
        let commit = inner.commit(tree, vec![base], &format!("A person changes {path}\n"));
        inner.unfetched.insert(commit.clone());
        inner.remote.insert(BASE.to_owned(), commit);
    }

    /// Somebody removes paths from the base branch: `keep` says which stay.
    pub(crate) fn person_prunes(&self, keep: impl Fn(&str) -> bool) {
        let mut inner = self.inner.borrow_mut();
        let base = inner.remote[BASE].clone();
        let mut files = (*inner.files(&base).unwrap()).clone();
        let before = files.len();
        files.retain(|path, _| keep(path));
        if files.len() == before {
            return;
        }
        let tree = inner.store_tree(files);
        let commit = inner.commit(tree, vec![base], "A person tidies up\n");
        inner.unfetched.insert(commit.clone());
        inner.remote.insert(BASE.to_owned(), commit);
    }

    /// Somebody merges the change of an iteration by hand.
    pub(crate) fn person_merges(&self, iter: u64) {
        self.person_merges_branch(&names::branch(iter));
    }

    /// Somebody merges, by hand, the change that undoes the merge of an
    /// iteration.
    pub(crate) fn person_merges_revert(&self, iter: u64) {
        self.person_merges_branch(&names::revert_branch(iter));
    }

    fn person_merges_branch(&self, branch: &str) {
        let mut inner = self.inner.borrow_mut();
        let (base, head) = (inner.remote[BASE].clone(), inner.remote[branch].clone());
        let commit = if inner.is_ancestor(&base, &head) {
            head
        } else {
            let origin = inner
                .merge_base(&base, &head)
                .map(|origin| inner.files(&origin).unwrap())
                .unwrap_or_default();
            let (ours, theirs) = (inner.files(&base).unwrap(), inner.files(&head).unwrap());
            let files = three_way(&origin, &ours, &theirs).unwrap();
            let tree = inner.store_tree(files);
            let commit = inner.commit(tree, vec![base, head], "A person merges\n");
            inner.unfetched.insert(commit.clone());
            commit
        };
        inner.remote.insert(BASE.to_owned(), commit);
    }

    /// The person the change of an iteration lies with decides about it.
    /// What they do depends on which change waits, and on what was wrong
    /// with it.
    pub(crate) fn person_decides(&self, iter: u64, reason: &str) {
        if reason == WAIT_REVERT {
            // What waits is the change that undoes a merge.
            if self
                .inner
                .borrow()
                .remote
                .contains_key(&names::revert_branch(iter))
            {
                self.person_merges_revert(iter);
            }
            return;
        }
        // The change with the work of the iteration waits: the engine left
        // it to a person, or gave the iteration up in a world that stumbles
        // before it came to a decision.
        match self.act(iter) {
            Act::BuildDeletesTest => self.person_merges(iter),
            _ => self.person_closes(iter),
        }
    }

    /// Somebody turns the change of an iteration down by deleting its
    /// branch.
    pub(crate) fn person_closes(&self, iter: u64) {
        self.inner.borrow_mut().remote.remove(&names::branch(iter));
    }

    /// Forgets what the engine can no longer ask about, so that a long run
    /// does not keep every object it ever made. Everything that belongs to
    /// iterations before `oldest` goes, and every object no branch leads to
    /// within a few steps. The changes of the iterations in `waiting` stay.
    pub(crate) fn forget_before(&self, oldest: u64, waiting: &[u64]) {
        let mut guard = self.inner.borrow_mut();
        let inner = &mut *guard;
        inner.audit.gate_runs.retain(|run| run.iter >= oldest);
        inner.audit.measurements.retain(|(iter, _)| *iter >= oldest);
        inner
            .audit
            .agent_calls
            .retain(|(iter, _), _| *iter >= oldest);
        inner.audit.prompts.retain(|(iter, _), _| *iter >= oldest);
        inner.happened.retain(|(iter, _)| *iter >= oldest);
        let old_branch = |branch: &str| {
            iteration_of(branch)
                .or_else(|| revert_of(branch))
                .is_some_and(|iter| iter < oldest)
        };
        inner.changes.retain(|head, _| {
            !old_branch(head)
                || iteration_of(head)
                    .or_else(|| revert_of(head))
                    .is_some_and(|iter| waiting.contains(&iter))
        });
        inner
            .audit
            .changes_opened
            .retain(|head, _| !old_branch(head));
        inner
            .audit
            .changes_closed
            .retain(|head, _| !old_branch(head));
        inner
            .audit
            .merges
            .retain(|merge| !old_branch(&merge.head_branch));
        inner.local.retain(|iter, _| *iter >= oldest);
        inner.worktrees.retain(|iter, _| *iter >= oldest);
        inner.remote.retain(|branch, _| !old_branch(branch));
        let prefix_of = |path: &str| -> Option<u64> {
            path.strip_prefix("runs/i")?.split('/').next()?.parse().ok()
        };
        inner
            .records
            .retain(|path, _| prefix_of(path).is_none_or(|iter| iter >= oldest));

        let mut keep = BTreeSet::new();
        let mut frontier: Vec<Oid> = inner
            .remote
            .values()
            .chain(inner.local.values())
            .cloned()
            .chain(
                inner
                    .changes
                    .values()
                    .map(|change| change.opened_base.clone()),
            )
            .chain(
                inner
                    .changes
                    .values()
                    .filter_map(|change| change.pin.clone()),
            )
            .collect();
        for _ in 0..40 {
            let mut next = Vec::new();
            for id in frontier {
                if !keep.insert(id.clone()) {
                    continue;
                }
                if let Some(commit) = inner.commits.get(&id) {
                    next.extend(commit.parents.iter().cloned());
                }
            }
            frontier = next;
        }
        inner.commits.retain(|id, _| keep.contains(id));
        let trees: BTreeSet<Oid> = inner
            .commits
            .values()
            .map(|commit| commit.tree.clone())
            .collect();
        inner.trees.retain(|id, _| trees.contains(id));
    }

    /// How many objects the repository holds, for the test of
    /// [`forget_before`](Self::forget_before).
    pub(crate) fn objects(&self) -> usize {
        let inner = self.inner.borrow();
        inner.commits.len() + inner.trees.len()
    }

    /// How many things are written down beside them. A run of a million
    /// iterations has no room for what is kept of each.
    pub(crate) fn notes(&self) -> usize {
        let inner = self.inner.borrow();
        let audit = &inner.audit;
        inner.records.len()
            + inner.changes.len()
            + inner.control.notes.len()
            + inner.happened.len()
            + audit.agent_calls.len()
            + audit.prompts.len()
            + audit.gate_runs.len()
            + audit.measurements.len()
            + audit.merges.len()
    }

    // -- What the world looks like, for comparing two runs -------------------

    /// Everything about the world that must be the same whether or not an
    /// engine died on the way, as text.
    pub(crate) fn picture(&self) -> String {
        use std::fmt::Write as _;
        let inner = self.inner.borrow();
        let mut text = String::new();
        for (branch, commit) in &inner.remote {
            let _ = writeln!(text, "remote {branch} {commit}");
        }
        for (path, blob) in inner.files(&inner.remote[BASE]).unwrap().iter() {
            let _ = writeln!(text, "base file {path} {:016x}", blob.hash);
        }
        for (iter, commit) in &inner.local {
            let _ = writeln!(text, "local i{iter} {commit}");
        }
        for iter in inner.worktrees.keys() {
            let _ = writeln!(text, "worktree i{iter}");
        }
        for (head, change) in &inner.changes {
            let _ = writeln!(
                text,
                "change {head} {:?} draft={} held={} flagged={}",
                change.standing, change.draft, change.held, change.flagged
            );
            for (marker, body) in &change.comments {
                let _ = writeln!(
                    text,
                    "  comment {marker} {:016x}",
                    Blob::new(body.as_bytes()).hash
                );
            }
        }
        let _ = writeln!(text, "asked to rest: {}", self.signals.stop.get());
        for (marker, body) in &inner.control.notes {
            let _ = writeln!(
                text,
                "note {marker} {:016x}",
                Blob::new(body.as_bytes()).hash
            );
        }
        for (head, count) in &inner.audit.changes_opened {
            let _ = writeln!(text, "opened {head} x{count}");
        }
        for (head, count) in &inner.audit.changes_closed {
            let _ = writeln!(text, "closed {head} x{count}");
        }
        for merge in &inner.audit.merges {
            let _ = writeln!(
                text,
                "merged {} {} as {}",
                merge.head_branch, merge.head, merge.commit
            );
        }
        for (path, content) in &inner.records {
            if path.ends_with("summary.json") {
                let _ = writeln!(text, "record {path} {:016x}", Blob::new(content).hash);
            }
        }
        text
    }
}

// ---------------------------------------------------------------------------
// Host
// ---------------------------------------------------------------------------

impl Host for Sim {
    fn now(&self) -> Timestamp {
        Timestamp::from_micros(self.clock.get()).unwrap()
    }

    fn env_var(&self, name: &str) -> Option<Vec<u8>> {
        self.inner.borrow().env.get(name).cloned()
    }

    fn run_dir(&self, relative: &str) -> PathBuf {
        Path::new("/sim/state").join(relative)
    }

    fn forget_runs(&self, _before: u64) -> Result<u64, PortError> {
        // The simulated records are kept whole: tests read them afterwards.
        Ok(0)
    }

    fn write_record(&self, relative: &str, content: &[u8]) -> Result<(), PortError> {
        self.effect(|inner| {
            inner.records.insert(relative.to_owned(), content.to_vec());
            Ok(())
        })
    }

    fn read_record(&self, relative: &str) -> Result<Option<Vec<u8>>, PortError> {
        self.look(|inner| Ok(inner.records.get(relative).cloned()))
    }

    fn stop_request(&self) -> Option<StopRequest> {
        self.inner.borrow().stop.clone()
    }

    fn clear_stop_request(&self) -> Result<(), PortError> {
        self.effect(|inner| {
            inner.stop = None;
            Ok(())
        })
    }
}

// ---------------------------------------------------------------------------
// Workspace
// ---------------------------------------------------------------------------

impl Workspace for Sim {
    fn fetch_base(&self) -> Result<Option<Oid>, PortError> {
        self.look(|inner| {
            // Everything other people and the forge make is on the base
            // branch, so its fetch brings all of it in.
            inner.unfetched.clear();
            Ok(inner.remote.get(BASE).cloned())
        })
    }

    fn file_at(&self, commit: &Oid, path: &str) -> Result<Option<Vec<u8>>, PortError> {
        self.look(|inner| {
            inner.held(commit)?;
            Ok(inner
                .files(commit)?
                .get(path)
                .map(|blob| blob.bytes.to_vec()))
        })
    }

    fn size_at(&self, commit: &Oid, path: &str) -> Result<Option<u64>, PortError> {
        let content = self.file_at(commit, path)?;
        Ok(content.map(|content| content.len() as u64))
    }

    fn diff(&self, from: &Oid, to: &Oid) -> Result<Vec<Changed>, PortError> {
        self.look(|inner| {
            inner.held(from)?;
            inner.held(to)?;
            Ok(compare(&*inner.files(from)?, &*inner.files(to)?))
        })
    }

    fn tree_dir(&self, iter: u64) -> PathBuf {
        Path::new("/sim/trees").join(names::label(iter))
    }

    fn wipe(&self, iter: u64) -> Result<(), PortError> {
        self.effect(|inner| {
            inner.worktrees.remove(&iter);
            Ok(())
        })?;
        self.effect(|inner| {
            inner.local.remove(&iter);
            Ok(())
        })?;
        self.effect(|inner| {
            inner.remote.remove(&names::branch(iter));
            Ok(())
        })?;
        self.drop_revert_branch(iter)
    }

    fn ensure_tree(&self, iter: u64, start: &Oid) -> Result<Oid, PortError> {
        self.effect(|inner| {
            if !inner.local.contains_key(&iter) {
                inner.held(start)?;
                inner.tree_of(start)?;
                inner.local.insert(iter, start.clone());
            }
            Ok(())
        })?;
        self.effect(|inner| {
            let head = inner.local_head(iter)?;
            if !inner.worktrees.contains_key(&iter) {
                let files = (*inner.files(&head)?).clone();
                inner.worktrees.insert(iter, files);
            }
            Ok(head)
        })
    }

    fn discard_tree(&self, iter: u64) -> Result<(), PortError> {
        self.effect(|inner| {
            inner.worktrees.remove(&iter);
            Ok(())
        })
    }

    fn read(&self, iter: u64, path: &str, max_bytes: usize) -> Result<Option<Vec<u8>>, PortError> {
        self.look(|inner| {
            Ok(inner.worktrees.get(&iter).and_then(|files| {
                files.get(path).map(|blob| {
                    let end = blob.bytes.len().min(max_bytes.saturating_add(1));
                    blob.bytes[..end].to_vec()
                })
            }))
        })
    }

    fn read_end(
        &self,
        iter: u64,
        path: &str,
        max_bytes: usize,
    ) -> Result<Option<(Vec<u8>, u64)>, PortError> {
        self.look(|inner| {
            Ok(inner.worktrees.get(&iter).and_then(|files| {
                files.get(path).map(|blob| {
                    let start = blob.bytes.len().saturating_sub(max_bytes);
                    (blob.bytes[start..].to_vec(), blob.bytes.len() as u64)
                })
            }))
        })
    }

    fn write(&self, iter: u64, path: &str, content: &[u8]) -> Result<(), PortError> {
        self.effect(|inner| {
            let Some(files) = inner.worktrees.get_mut(&iter) else {
                return Err(PortError::new(format!(
                    "iteration {iter} has no working tree"
                )));
            };
            put(files, path, content);
            Ok(())
        })
    }

    fn list(&self, iter: u64, dir: &str) -> Result<Vec<String>, PortError> {
        self.look(|inner| {
            let prefix = format!("{dir}/");
            Ok(inner
                .worktrees
                .get(&iter)
                .into_iter()
                .flat_map(|files| files.keys())
                .filter_map(|path| path.strip_prefix(prefix.as_str()))
                .filter(|name| !name.contains('/'))
                .map(str::to_owned)
                .collect())
        })
    }

    fn snapshot(&self, iter: u64) -> Result<Oid, PortError> {
        self.look(|inner| {
            let files = tracked(inner.worktree(iter)?);
            Ok(inner.store_tree(files))
        })
    }

    fn commit(&self, iter: u64, parent: &Oid, message: &str) -> Result<Oid, PortError> {
        let tree = self.snapshot(iter)?;
        self.commit_tree(iter, &tree, parent, message)
    }

    fn commit_tree(
        &self,
        iter: u64,
        tree: &Oid,
        parent: &Oid,
        message: &str,
    ) -> Result<Oid, PortError> {
        self.effect(|inner| {
            inner.worktree(iter)?;
            inner.files(tree)?;
            let head = inner.local_head(iter)?;
            if head != *parent && inner.tree_of(&head)? == *tree {
                return Ok(head);
            }
            if inner.tree_of(parent)? == *tree {
                inner.local.insert(iter, parent.clone());
                return Ok(parent.clone());
            }
            let commit = inner.commit(tree.clone(), vec![parent.clone()], message);
            inner.local.insert(iter, commit.clone());
            Ok(commit)
        })
    }

    fn restore(&self, iter: u64) -> Result<Oid, PortError> {
        self.effect(|inner| {
            let head = inner.local_head(iter)?;
            inner.worktree(iter)?;
            let files = inner.files(&head)?.as_ref().clone();
            inner.worktrees.insert(iter, files);
            Ok(head)
        })
    }

    fn lay_out(&self, iter: u64, tree: &Oid) -> Result<(), PortError> {
        self.effect(|inner| {
            inner.held(tree)?;
            inner.worktree(iter)?;
            let files = inner.files(tree)?.as_ref().clone();
            inner.worktrees.insert(iter, files);
            Ok(())
        })
    }

    fn reset_to(&self, iter: u64, tree: &Oid) -> Result<(), PortError> {
        self.effect(|inner| {
            inner.held(tree)?;
            let files = checked_out(&*inner.files(tree)?, inner.worktree(iter)?);
            inner.worktrees.insert(iter, files);
            Ok(())
        })
    }

    fn head(&self, iter: u64) -> Result<Option<Oid>, PortError> {
        self.look(|inner| Ok(inner.local.get(&iter).cloned()))
    }

    fn take_in(&self, iter: u64, base: &Oid, message: &str) -> Result<TakeIn, PortError> {
        self.effect(|inner| {
            let head = inner.local_head(iter)?;
            let ours = inner.files(&head)?;
            if tracked(inner.worktree(iter)?) != *ours {
                return Err(PortError::new("the working tree has uncommitted changes"));
            }
            inner.held(base)?;
            if inner.is_ancestor(base, &head) {
                return Ok(TakeIn::UpToDate);
            }
            let origin = match inner.merge_base(&head, base) {
                Some(origin) => inner.files(&origin)?,
                None => Arc::new(Files::new()),
            };
            let theirs = inner.files(base)?;
            match three_way(&origin, &ours, &theirs) {
                Err(paths) => Ok(TakeIn::Conflict { paths }),
                Ok(merged) => {
                    let files = checked_out(&merged, inner.worktree(iter)?);
                    let tree = inner.store_tree(merged);
                    let commit = inner.commit(tree, vec![head, base.clone()], message);
                    inner.local.insert(iter, commit.clone());
                    inner.worktrees.insert(iter, files);
                    Ok(TakeIn::Merged { commit })
                }
            }
        })
    }

    fn push(&self, iter: u64, commit: &Oid) -> Result<(), PortError> {
        self.effect(|inner| {
            inner.tree_of(commit)?;
            let branch = names::branch(iter);
            match inner.remote.get(&branch) {
                Some(current) if current == commit => return Ok(()),
                Some(current) if !inner.is_ancestor(current, commit) => {
                    return Err(PortError::new(format!(
                        "the remote branch {branch} has commits that {commit} lacks"
                    )));
                }
                _ => {}
            }
            inner.remote.insert(branch, commit.clone());
            inner.audit.pushes += 1;
            Ok(())
        })
    }

    fn remote_head(&self, iter: u64) -> Result<Option<Oid>, PortError> {
        self.look(|inner| Ok(inner.remote.get(&names::branch(iter)).cloned()))
    }

    fn drop_remote_branch(&self, iter: u64) -> Result<(), PortError> {
        self.effect(|inner| {
            inner.remote.remove(&names::branch(iter));
            Ok(())
        })
    }

    fn tidy(&self) -> Result<bool, PortError> {
        Ok(false)
    }

    fn drop_local_branch(&self, iter: u64) -> Result<(), PortError> {
        self.effect(|inner| {
            if inner.worktrees.contains_key(&iter) {
                return Err(PortError::new(format!(
                    "the branch of iteration {iter} is checked out in a working tree"
                )));
            }
            inner.local.remove(&iter);
            Ok(())
        })
    }

    fn push_revert(
        &self,
        iter: u64,
        merged: &Oid,
        subject: &str,
        message: &str,
    ) -> Result<Option<Oid>, PortError> {
        if self.act(iter) == Act::LandsBrokenUndoRefused {
            self.faults.alive()?;
            return Err(PortError::new(
                "the remote refused the branch that undoes the merge",
            ));
        }
        self.effect(|inner| {
            inner.held(merged)?;
            let Some(commit) = inner.commits.get(merged).cloned() else {
                return Err(PortError::new(format!(
                    "the repository has no commit {merged}"
                )));
            };
            let [before] = commit.parents.as_slice() else {
                return Ok(None);
            };
            if commit.subject != subject.trim() {
                return Ok(None);
            }
            let tree = inner.tree_of(before)?;
            let undoing = inner.commit(tree, vec![merged.clone()], message);
            let branch = names::revert_branch(iter);
            match inner.remote.get(&branch) {
                Some(there) if *there == undoing => return Ok(Some(undoing)),
                Some(there) => {
                    return Err(PortError::new(format!(
                        "the remote has a branch {branch} at {there}, which is not the undoing \
                         of {merged}"
                    )));
                }
                None => {}
            }
            inner.remote.insert(branch, undoing.clone());
            inner.audit.pushes += 1;
            Ok(Some(undoing))
        })
    }

    fn drop_revert_branch(&self, iter: u64) -> Result<(), PortError> {
        self.effect(|inner| {
            inner.remote.remove(&names::revert_branch(iter));
            Ok(())
        })
    }
}

// ---------------------------------------------------------------------------
// Forge
// ---------------------------------------------------------------------------

fn forge_error(error: PortError) -> ForgeError {
    ForgeError::InvalidRequest(error.message)
}

impl Sim {
    fn open_standing(inner: &mut Inner, id: &ChangeId) -> Result<Standing, PortError> {
        inner.refresh(id.as_str());
        inner
            .changes
            .get(id.as_str())
            .map(|change| change.standing.clone())
            .ok_or_else(|| PortError::new(format!("there is no change {id}")))
    }

    /// What other people do to the base branch while a change is being
    /// merged, when the script of the iteration says so. It happens once.
    fn others_before_merge(&self, head: &str) {
        let Some(iter) = iteration_of(head) else {
            return;
        };
        let act = self.act(iter);
        if !matches!(
            act,
            Act::BaseMoves | Act::BaseConflicts | Act::BaseGetsBetter
        ) {
            return;
        }
        if !self
            .inner
            .borrow_mut()
            .happened
            .insert((iter, "base moved"))
        {
            return;
        }
        if act == Act::BaseMoves {
            self.person_pushes(
                "docs/elsewhere.md",
                &format!("written during iteration {iter}\n"),
            );
        } else if act == Act::BaseGetsBetter {
            self.person_pushes(&agents::clashing_file(iter), &agents::score(20));
        } else {
            // The file the change is about, changed in another way.
            let path = {
                let inner = self.inner.borrow();
                let ours = inner.files(&inner.remote[head]).unwrap();
                let theirs = inner.files(&inner.remote[BASE]).unwrap();
                compare(&theirs, &ours)
                    .into_iter()
                    .map(|changed| changed.path)
                    .find(|path| path.starts_with("src/"))
                    .unwrap_or_else(|| "src/unknown.txt".to_owned())
            };
            self.person_pushes(&path, "somebody else got here first\n");
        }
    }
}

impl Sim {
    /// Whether the forge has merged the change with the work of `iter`.
    fn merged(&self, iter: u64) -> bool {
        let work = names::branch(iter);
        self.inner
            .borrow()
            .audit
            .merges
            .iter()
            .any(|merge| merge.head_branch == work)
    }

    /// Somebody pushes to the base branch once more while the engine's
    /// gates run on what its merge left there, when the script of the
    /// iteration says so. It happens once.
    fn others_after_merge(&self, iter: u64) {
        if self.act(iter) != Act::LandsBrokenThenMoves {
            return;
        }
        if !self.merged(iter)
            || !self
                .inner
                .borrow_mut()
                .happened
                .insert((iter, "base moved after the merge"))
        {
            return;
        }
        self.person_pushes(
            &format!("docs/after-{iter}.md"),
            &format!("written right after the merge of iteration {iter}\n"),
        );
    }

    /// The forge that takes no more requests, once, when the script of the
    /// iteration says so.
    fn limited_once(&self, head: &str) -> Result<(), ForgeError> {
        let Some(iter) = iteration_of(head) else {
            return Ok(());
        };
        if self.act(iter) != Act::ForgeLimitedOnce
            || !self
                .inner
                .borrow_mut()
                .happened
                .insert((iter, "the forge took no more requests"))
        {
            return Ok(());
        }
        Err(ForgeError::RateLimited {
            retry_after: Some(LIMITED_FOR),
            reset_at: None,
        })
    }

    /// A test's wish: the `nth` look at the change of `iter` that comes
    /// after that iteration is over finds the forge out of requests.
    pub(crate) fn limit_look_after_the_end(&self, iter: u64, nth: u64) {
        self.inner.borrow_mut().limited_looks.insert(iter, nth);
    }

    /// The forge that takes no more requests at one of the looks the engine
    /// takes at a change between two phases: on its way into the next
    /// iteration, and while the change waits for a person.
    fn limited_after_the_end(&self, head: &str) -> Result<(), ForgeError> {
        let Some(iter) = iteration_of(head) else {
            return Ok(());
        };
        let scripted = (self.act(iter) == Act::ForgeLimitedBetween).then_some(1);
        let mut inner = self.inner.borrow_mut();
        inner.forge_looks += 1;
        // The iteration is over once its working tree is gone and its
        // change exists.
        if inner.worktrees.contains_key(&iter) || !inner.changes.contains_key(head) {
            return Ok(());
        }
        let nth = scripted.or_else(|| inner.limited_looks.get(&iter).copied());
        let looks = inner.looks_after_the_end.entry(iter).or_insert(0);
        *looks += 1;
        if Some(*looks) == nth {
            return Err(ForgeError::RateLimited {
                retry_after: Some(LIMITED_FOR),
                reset_at: None,
            });
        }
        Ok(())
    }

    /// The forge that cannot be reached once, when the script of the
    /// iteration says so, and the person who puts the change on hold, or
    /// asks the campaign to rest, while the engine waits to try again.
    fn unreachable_once_and_then_held(&self, head: &str) -> Result<(), PortError> {
        let Some(iter) = iteration_of(head) else {
            return Ok(());
        };
        let act = self.act(iter);
        if !matches!(
            act,
            Act::HeldWhileMergeWaits | Act::RestAskedWhileMergeWaits
        ) {
            return Ok(());
        }
        {
            let mut inner = self.inner.borrow_mut();
            if !inner
                .happened
                .insert((iter, "merge could not reach the forge"))
            {
                return Ok(());
            }
            if act == Act::HeldWhileMergeWaits
                && let Some(change) = inner.changes.get_mut(head)
            {
                change.held = true;
            }
        }
        if act == Act::RestAskedWhileMergeWaits {
            self.person_asks_to_rest();
        }
        Err(PortError::new("the forge could not be reached"))
    }
}

impl Forges for Sim {
    fn select(&self, _config: &ForgeConfig) -> Result<&dyn Forge, PortError> {
        Ok(self)
    }
}

// ---------------------------------------------------------------------------
// The copy of the journal
// ---------------------------------------------------------------------------

impl Inner {
    /// Refuses what no engine may ask for, and what cannot be had now.
    fn mirror_asked(&self, branch: &str) -> Result<(), PortError> {
        assert_eq!(
            self.mirror_branch.as_deref(),
            Some(branch),
            "the engine asked for a copy of the journal on a branch the configuration does not \
             name"
        );
        if self.mirror_down {
            return Err(PortError::new(
                "the branch of the journal's copy cannot be reached",
            ));
        }
        Ok(())
    }

    /// How the copy stands against a journal of `records` records.
    fn mirror_state(&self, records: u64) -> MirrorState {
        match self.mirror {
            None => MirrorState::Follows { head_seq: 0 },
            Some(copy) if copy.foreign > 0 || copy.ours > records => MirrorState::Diverged {
                detail: "the simulated copy holds records this journal does not have".to_owned(),
            },
            Some(copy) => MirrorState::Follows {
                head_seq: copy.ours,
            },
        }
    }
}

impl JournalMirror for Sim {
    fn look(&self, branch: &str) -> Result<MirrorState, PortError> {
        let records = self.journal.records.get();
        self.look(|inner| {
            inner.mirror_asked(branch)?;
            Ok(inner.mirror_state(records))
        })
    }

    fn publish(&self, branch: &str, _known_secrets: &[&[u8]]) -> Result<MirrorState, PortError> {
        let records = self.journal.records.get();
        // I16: a journal that is read back from its copy must not end in
        // the middle of an iteration, so the copy is never written there.
        assert!(
            !self.journal.open.get(),
            "I16: the copy of the journal is written to while an iteration is open"
        );
        self.effect(|inner| {
            inner.mirror_asked(branch)?;
            if std::mem::take(&mut inner.mirror_taken_at_next_push) {
                inner
                    .mirror
                    .get_or_insert_with(JournalCopy::default)
                    .foreign += 1;
            }
            let state = inner.mirror_state(records);
            if let MirrorState::Follows { head_seq } = state
                && head_seq < records
            {
                inner.mirror = Some(JournalCopy {
                    ours: records,
                    foreign: 0,
                });
                inner.mirror_pushes += 1;
                return Ok(MirrorState::Follows { head_seq: records });
            }
            Ok(state)
        })
    }
}

/// How long the checks of [`Act::ChecksSlow`] run.
pub(crate) const SLOW_CHECKS: Duration = Duration::from_secs(4 * 60);

/// How long a forge that takes no more requests asks to be left alone.
pub(crate) const LIMITED_FOR: Duration = Duration::from_secs(90);

impl Forge for Sim {
    fn kind(&self) -> &'static str {
        "sim"
    }

    fn find_change(&self, head: &str) -> Result<Option<Change>, ForgeError> {
        self.limited_after_the_end(head)?;
        self.look(|inner| {
            inner.refresh(head);
            Ok(inner.change(head))
        })
        .map_err(forge_error)
    }

    fn open_change(&self, spec: &ChangeSpec) -> Result<Change, ForgeError> {
        let held = iteration_of(&spec.head).is_some_and(|iter| self.act(iter) == Act::Held);
        self.effect(|inner| {
            inner.refresh(&spec.head);
            if let Some(change) = inner.change(&spec.head)
                && change.state == ChangeState::Open
            {
                return Ok(change);
            }
            let (Some(base), Some(head)) = (
                inner.remote.get(&spec.base).cloned(),
                inner.remote.get(&spec.head).cloned(),
            ) else {
                return Err(PortError::new("the remote lacks a branch of the change"));
            };
            if inner.is_ancestor(&head, &base) {
                return Err(PortError::new("the branch has nothing the base lacks"));
            }
            let opened = inner
                .audit
                .changes_opened
                .entry(spec.head.clone())
                .or_default();
            *opened += 1;
            assert_eq!(
                *opened, 1,
                "I6: a second change was opened for the branch {}",
                spec.head
            );
            inner.changes.insert(
                spec.head.clone(),
                SimChange {
                    base: spec.base.clone(),
                    title: spec.title.clone(),
                    draft: spec.draft,
                    standing: Standing::Open,
                    opened_base: base,
                    pin: None,
                    comments: BTreeMap::new(),
                    held,
                    flagged: false,
                },
            );
            inner
                .change(&spec.head)
                .ok_or_else(|| PortError::new("the change was not stored"))
        })
        .map_err(forge_error)
    }

    fn set_draft(&self, id: &ChangeId, draft: bool) -> Result<(), ForgeError> {
        self.effect(|inner| {
            let standing = Self::open_standing(inner, id)?;
            if standing != Standing::Open {
                return Err(PortError::new(format!("the change {id} is not open")));
            }
            if let Some(change) = inner.changes.get_mut(id.as_str()) {
                change.draft = draft;
            }
            Ok(())
        })
        .map_err(forge_error)
    }

    fn checks(&self, id: &ChangeId) -> Result<CheckSummary, ForgeError> {
        let head_branch = id.as_str();
        let act = iteration_of(head_branch).map(|iter| self.act(iter));
        let now = self.clock.get();
        self.look(|inner| {
            let Some(head) = inner.remote.get(head_branch).cloned() else {
                return Err(PortError::new("the branch of the change is gone"));
            };
            let first = *inner
                .checks_first_asked
                .entry(match act {
                    Some(Act::ChecksStartOver) => format!("{head_branch} at {head}"),
                    _ => head_branch.to_owned(),
                })
                .or_insert(now);
            let waited = Duration::from_micros(u64::try_from(now - first).unwrap());
            let names = |names: &[&str]| names.iter().map(|name| (*name).to_owned()).collect();
            let mut summary = CheckSummary::default();
            match act {
                Some(Act::ChecksNeverReport) => {}
                Some(Act::ChecksHang) => {
                    summary.passed = names(&["ci / build"]);
                    summary.pending = names(&["ci / test"]);
                }
                Some(Act::ChecksSlow) if waited.is_zero() => {}
                Some(Act::ChecksSlow | Act::ChecksStartOver) if waited < SLOW_CHECKS => {
                    summary.pending = names(&["ci / build", "ci / test"]);
                }
                Some(Act::ChecksFail) if waited.is_zero() => {
                    summary.pending = names(&["ci / build", "ci / test"]);
                }
                Some(Act::ChecksFail) => {
                    summary.passed = names(&["ci / build"]);
                    summary.failed = names(&["ci / test"]);
                }
                _ => summary.passed = names(&["ci / build", "ci / test"]),
            }
            inner.checks_said.insert(head, summary.state());
            Ok(summary)
        })
        .map_err(forge_error)
    }

    fn merge(&self, id: &ChangeId, request: &MergeRequest) -> Result<MergeResult, ForgeError> {
        let head_branch = id.as_str();
        self.faults.alive().map_err(forge_error)?;
        self.others_before_merge(head_branch);
        self.unreachable_once_and_then_held(head_branch)
            .map_err(forge_error)?;
        self.limited_once(head_branch)?;
        if revert_of(head_branch).is_some_and(|iter| self.act(iter) == Act::LandsBrokenUndoStuck) {
            return Err(forge_error(PortError::new(
                "the forge failed to merge the change",
            )));
        }
        let racing = iteration_of(head_branch).filter(|iter| self.act(*iter).lands_broken());

        // The checks, and the commit that is to become the new base.
        let prepared = self
            .look(|inner| {
                let standing = Self::open_standing(inner, id)?;
                let change = inner.changes[head_branch].clone();
                match standing {
                    Standing::Open => {}
                    Standing::Merged(commit) => return Ok(Err(MergeResult::Merged { commit })),
                    Standing::Closed(_) => {
                        return Ok(Err(MergeResult::NotMergeable {
                            reason: "the change is closed".to_owned(),
                        }));
                    }
                }
                if change.draft {
                    return Ok(Err(MergeResult::NotMergeable {
                        reason: "the change is a draft".to_owned(),
                    }));
                }
                let actual = inner.remote.get(head_branch).cloned();
                if actual.as_ref() != Some(&request.expected_head) {
                    return Ok(Err(MergeResult::HeadMoved { actual }));
                }
                let base = inner.remote[&change.base].clone();
                if !inner.is_ancestor(&base, &request.expected_head) {
                    return Ok(Err(MergeResult::Behind { base }));
                }
                let mut made = Vec::new();
                let (onto, tree) = match racing {
                    None => (base.clone(), inner.tree_of(&request.expected_head)?),
                    // Somebody pushes to the base branch after the forge
                    // has looked and before it merges, and the forge joins
                    // the change with what it finds, as GitHub does. Their
                    // push and the merge reach the remote in one go below,
                    // so that an engine that dies in between finds the same
                    // world as one that does not.
                    Some(iter) => {
                        let before = inner.files(&base)?;
                        let mut theirs = (*before).clone();
                        put(
                            &mut theirs,
                            &agents::clashing_file(iter),
                            agents::claim(iter),
                        );
                        let joined =
                            three_way(&before, &theirs, &*inner.files(&request.expected_head)?)
                                .map_err(|paths| {
                                    PortError::new(format!("the race conflicts in {paths:?}"))
                                })?;
                        let their_tree = inner.store_tree(theirs);
                        let pushed = inner.commit(
                            their_tree,
                            vec![base.clone()],
                            "A person pushes at the wrong moment\n",
                        );
                        made.push(pushed.clone());
                        (pushed, inner.store_tree(joined))
                    }
                };
                let commit = inner.commit(tree, vec![onto], &request.message);
                made.push(commit.clone());
                Ok(Ok((change.base, base, commit, made)))
            })
            .map_err(forge_error)?;
        let (base_branch, base, commit, made) = match prepared {
            Ok(prepared) => prepared,
            Err(answer) => return Ok(answer),
        };

        self.check_merge(head_branch, &base, &request.expected_head);

        self.effect(|inner| {
            if let Some(change) = inner.changes.get_mut(head_branch) {
                change.pin = Some(commit.clone());
            }
            Ok(())
        })
        .map_err(forge_error)?;
        self.effect(|inner| {
            inner.unfetched.extend(made.iter().cloned());
            inner.remote.insert(base_branch.clone(), commit.clone());
            inner.audit.merges.push(MergeNote {
                head_branch: head_branch.to_owned(),
                head: request.expected_head.clone(),
                commit: commit.clone(),
            });
            Ok(())
        })
        .map_err(forge_error)?;
        self.effect(|inner| {
            if let Some(change) = inner.changes.get_mut(head_branch) {
                change.standing = Standing::Merged(Some(commit.clone()));
                change.pin = None;
            }
            Ok(())
        })
        .map_err(forge_error)?;
        // Somebody sees the merge and asks the campaign to rest.
        if let Some(iter) =
            iteration_of(head_branch).filter(|iter| self.act(*iter) == Act::RestAskedAfterMerge)
        {
            self.person_asks_to_rest_once(iter, "asked to rest after the merge");
        }
        // The merge is in place, and the engine does not get to hear it.
        let lost = iteration_of(head_branch).is_some_and(|iter| {
            self.act(iter) == Act::LandsBrokenAnswerLost
                && self
                    .inner
                    .borrow_mut()
                    .happened
                    .insert((iter, "the answer to the merge was lost"))
        });
        if lost {
            return Err(forge_error(PortError::new(
                "the answer of the forge to the merge was lost",
            )));
        }
        Ok(MergeResult::Merged {
            commit: Some(commit),
        })
    }

    fn close(&self, id: &ChangeId, reason: &str) -> Result<(), ForgeError> {
        self.effect(|inner| {
            match Self::open_standing(inner, id)? {
                Standing::Merged(_) => {
                    return Err(PortError::new(format!(
                        "the change {id} is merged, not open"
                    )));
                }
                Standing::Closed(_) => return Ok(()),
                Standing::Open => {}
            }
            if let Some(change) = inner.changes.get_mut(id.as_str()) {
                change.standing = Standing::Closed(Some(reason.to_owned()));
            }
            *inner
                .audit
                .changes_closed
                .entry(id.as_str().to_owned())
                .or_default() += 1;
            Ok(())
        })
        .map_err(forge_error)
    }

    fn upsert_comment(&self, id: &ChangeId, marker: &str, body: &str) -> Result<(), ForgeError> {
        self.effect(|inner| {
            let Some(change) = inner.changes.get_mut(id.as_str()) else {
                return Err(PortError::new(format!("there is no change {id}")));
            };
            change.comments.insert(marker.to_owned(), body.to_owned());
            Ok(())
        })
        .map_err(forge_error)
    }

    fn flag(&self, id: &ChangeId) -> Result<(), ForgeError> {
        self.faults.alive().map_err(forge_error)?;
        if self.inner.borrow().control.flags_refused {
            return Err(ForgeError::Refused {
                status: 403,
                reason: "the token may not write labels".to_owned(),
            });
        }
        self.effect(|inner| {
            let Some(change) = inner.changes.get_mut(id.as_str()) else {
                return Err(PortError::new(format!("there is no change {id}")));
            };
            change.flagged = true;
            Ok(())
        })
        .map_err(forge_error)
    }

    fn control_signals(&self) -> Result<ControlSignals, ForgeError> {
        self.faults.alive().map_err(forge_error)?;
        if !self.inner.borrow().control.there {
            return Ok(ControlSignals::default());
        }
        self.asked_before_the_next_iteration();
        let stop = self.signals.stop.get();
        self.look(|inner| {
            if inner.control.unreadable {
                return Err(PortError::new("the control issue cannot be read"));
            }
            Ok(())
        })
        .map_err(forge_error)?;
        let mut inner = self.inner.borrow_mut();
        if std::mem::take(&mut inner.control.limit_next_look) {
            return Err(ForgeError::RateLimited {
                retry_after: Some(LIMITED_FOR),
                reset_at: None,
            });
        }
        inner.control.looks += 1;
        inner.control.seen = Some(stop);
        Ok(ControlSignals {
            stop,
            place: Some(ControlPlace {
                name: "issue #7 of sim/remote".to_owned(),
                stop_signal: "the label `treadmill:stop`".to_owned(),
            }),
        })
    }

    fn note_control(&self, marker: &str, body: &str) -> Result<(), ForgeError> {
        if !self.inner.borrow().control.there {
            return Ok(());
        }
        self.effect(|inner| {
            if inner.control.notes_refused {
                return Err(PortError::new("the control issue takes no comment"));
            }
            if inner.control.notes.get(marker).map(String::as_str) != Some(body) {
                inner
                    .control
                    .notes
                    .insert(marker.to_owned(), body.to_owned());
                inner.control.note_writes += 1;
            }
            Ok(())
        })
        .map_err(forge_error)
    }
}

impl Sim {
    /// The rules the undoing of a merge has to keep, checked where it is
    /// merged: it is the exact inverse of the engine's own merge of that
    /// iteration, that merge is still the last commit of the base branch,
    /// and the gates were seen to fail on what the merge left there.
    fn check_revert(&self, iter: u64, base: &Oid, head: &Oid) {
        let inner = self.inner.borrow();
        let work = names::branch(iter);
        let landed = inner
            .audit
            .merges
            .iter()
            .find(|merge| merge.head_branch == work)
            .map(|merge| merge.commit.clone())
            .unwrap_or_else(|| {
                panic!(
                    "the merge of iteration {iter} is being undone, and the engine never merged it"
                )
            });
        assert_eq!(
            *base, landed,
            "the merge of iteration {iter} is being undone after the base branch moved on"
        );
        let undoing = &inner.commits[head];
        assert_eq!(
            undoing.parents,
            std::slice::from_ref(&landed),
            "the undoing of the merge of iteration {iter} is not one commit on top of it"
        );
        let before = &inner.commits[&landed].parents;
        assert_eq!(before.len(), 1);
        assert!(
            inner.files(head).unwrap() == inner.files(&before[0]).unwrap(),
            "the undoing of the merge of iteration {iter} does not put back what was there \
             before it"
        );
        let left = inner.files(&landed).unwrap();
        let seen_failing = inner.audit.gate_runs.iter().any(|run| {
            run.iter == iter
                && !run.passed
                && run.fresh
                && run.gates == inner.all_gates
                && run.tree == left
        });
        assert!(
            seen_failing && inner.wrong_with(&left).is_some(),
            "the merge of iteration {iter} is being undone, and no full run of the gates failed \
             on what it left on the base branch"
        );
        assert_eq!(
            inner.checks_said.get(head),
            Some(&CheckState::Passed),
            "the undoing of the merge of iteration {iter} is being merged, and the forge's \
             checks have not passed on it"
        );
        assert!(
            !inner.changes[&names::revert_branch(iter)].held,
            "the undoing of the merge of iteration {iter} is being merged although a person \
             holds it"
        );
    }

    /// The rules a merge has to keep, checked where it happens.
    fn check_merge(&self, head_branch: &str, base: &Oid, head: &Oid) {
        if let Some(iter) = revert_of(head_branch) {
            return self.check_revert(iter, base, head);
        }
        let inner = self.inner.borrow();
        let iter = iteration_of(head_branch).unwrap_or_else(|| {
            panic!("a merge from the branch {head_branch}, which is no iteration's")
        });
        let merged = inner.files(head).unwrap();

        // I7: the gates, all of them, passed on what is merged. Only the
        // iteration's own documents and the backlog may differ, and no
        // ignored file was there: what is merged has none.
        let judged = inner.audit.gate_runs.iter().any(|run| {
            run.iter == iter
                && run.passed
                && run.fresh
                && run.gates == inner.all_gates
                && compare(&run.tree, &merged)
                    .iter()
                    .all(|changed| names::is_bookkeeping(&changed.path, iter))
        });
        assert!(
            judged,
            "I7: iteration {iter} is being merged at {head}, and no full run of the gates passed on that content"
        );

        // The forge's own checks passed on the very commit that is merged.
        assert_eq!(
            inner.checks_said.get(head),
            Some(&CheckState::Passed),
            "iteration {iter} is being merged at {head}, and the forge's checks have not passed \
             on that commit"
        );

        // I8: nothing protected, and no test removed, without a person.
        let policy = MergeConfig::default();
        for changed in compare(&inner.files(base).unwrap(), &merged) {
            assert!(
                policy.protecting(&changed.path).is_none(),
                "I8: iteration {iter} is being merged with a change to the protected path {}",
                changed.path
            );
            assert!(
                !(changed.change == PathChange::Deleted && looks_like_test(&changed.path)),
                "I8: iteration {iter} is being merged with the test {} deleted",
                changed.path
            );
        }
        // I18: the engine looks before it asks for a merge, and asks for
        // none while it is asked to rest.
        assert!(
            !self.signals.stop.get(),
            "I18: iteration {iter} is being merged while the campaign is asked to rest"
        );
        assert!(
            !inner.changes[head_branch].held,
            "iteration {iter} is being merged although a person holds the change"
        );

        // I15: the metrics that decide were measured on what is merged, each
        // has a value there within its bounds, and none with a ratchet is
        // worse than on the commit the change is merged onto by more than
        // the campaign allows. Written out here, not asked of the function
        // the engine uses.
        if inner.metrics.iter().any(MetricConfig::decides) {
            let measured = inner.audit.measurements.iter().any(|(of, tree)| {
                *of == iter
                    && compare(tree, &merged)
                        .iter()
                        .all(|changed| names::is_bookkeeping(&changed.path, iter))
            });
            assert!(
                measured,
                "I15: iteration {iter} is being merged at {head}, and no experiment ran on that \
                 content"
            );
        }
        let onto = inner.files(base).unwrap();
        for metric in inner.metrics.iter().filter(|metric| metric.decides()) {
            let name = &metric.name;
            let Some(value) = inner.value_of(metric, &merged) else {
                panic!("I15: iteration {iter} is being merged, and {name} has no value on it");
            };
            assert!(
                metric.at_least.is_none_or(|least| value >= least)
                    && metric.at_most.is_none_or(|most| value <= most),
                "I15: iteration {iter} is being merged with {name} at {value}, outside its bounds"
            );
            let Some(before) = inner.value_of(metric, &onto).filter(|_| metric.ratchet) else {
                continue;
            };
            let worse_by = match metric.direction {
                Direction::Up => before - value,
                Direction::Down => value - before,
            };
            assert!(
                worse_by <= metric.tolerance,
                "I15: iteration {iter} is being merged with {name} at {value}; it was {before} \
                 on the commit it is merged onto, and may get worse by {}",
                metric.tolerance
            );
        }

        // What the plan asked for is in what is merged. The plan in the
        // tree is the accepted one: the engine writes it back with the
        // report.
        let plan = text(&merged, &names::plan_file(iter))
            .unwrap_or_else(|| panic!("iteration {iter} is being merged without its plan"));
        let plan: serde_json::Value = serde_json::from_str(&plan).unwrap();
        for criterion in plan["acceptance"].as_array().into_iter().flatten() {
            if let Some(path) = criterion["file"].as_str() {
                assert!(
                    merged.contains_key(path),
                    "iteration {iter} is being merged without {path}, which its plan asks for"
                );
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Runner
// ---------------------------------------------------------------------------

fn agent_error(error: PortError) -> AgentError {
    AgentError::InvalidRequest(error.message)
}

fn gate_error(error: PortError) -> GateError {
    GateError::OutDir {
        path: PathBuf::from("/sim"),
        source: io::Error::other(error.message),
    }
}

/// The iteration whose working tree `workdir` is.
fn iteration_of_dir(workdir: &Path) -> Result<u64, GateError> {
    workdir
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_prefix('i'))
        .and_then(|number| number.parse::<u64>().ok())
        .ok_or_else(|| gate_error(PortError::new("the working directory is no iteration's")))
}

impl Runner for Sim {
    fn gates(&self, run: &GateRun<'_>, _cancel: &Cancel) -> Result<GateReport, GateError> {
        self.faults.point().map_err(gate_error)?;
        if self.faults.hiccup() {
            return Err(gate_error(PortError::new("the gates could not be started")));
        }
        let iter = iteration_of_dir(run.workdir)?;
        let Some(seen) = self.tree(iter) else {
            return Err(GateError::Workdir {
                path: run.workdir.to_owned(),
            });
        };
        if self.act(iter) == Act::LandsBrokenLookKills && self.merged(iter) {
            // The gates take the engine down with them.
            self.faults.die_at(1);
            self.faults.point().map_err(gate_error)?;
        }
        let fresh = !seen.keys().any(|path| is_ignored(path));
        // Between the attempts of a build a cache may stay. Every other run
        // of the gates is a judgement.
        let in_build = run.out_dir.iter().any(|part| part == "build");
        assert!(
            fresh || in_build,
            "I7: iteration {iter} is judged in a tree with ignored files in it"
        );
        let seen = tracked(&seen);
        let run_number = {
            let mut inner = self.inner.borrow_mut();
            inner.gate_runs += 1;
            inner.gate_runs
        };

        let mut results = Vec::new();
        let mut failed_output: Vec<(String, String)> = Vec::new();
        let mut blocked = false;
        for gate in run.gates {
            if blocked {
                results.push(GateResult {
                    name: gate.name.clone(),
                    required: gate.required,
                    status: GateStatus::NotRun,
                    attempts: Vec::new(),
                    note: Some("an earlier required gate failed".to_owned()),
                });
                continue;
            }
            // What the gate thinks of the tree, and what it leaves there.
            let problem = objection(&gate.name, &gate.run, &seen);
            for clause in gate.run.split(';').map(str::trim) {
                if let Some(("leave", path)) = clause.split_once(' ') {
                    // Different every time, so that a leftover that
                    // reaches a commit makes two runs differ.
                    self.write_in_tree(iter, path, format!("run {run_number}\n").as_bytes())
                        .map_err(gate_error)?;
                }
            }
            let passed = problem.is_none();
            if let Some(problem) = problem
                && gate.required
            {
                failed_output.push((gate.name.clone(), problem));
                blocked = !run.keep_going;
            }
            results.push(GateResult {
                name: gate.name.clone(),
                required: gate.required,
                status: if passed {
                    GateStatus::Passed
                } else {
                    GateStatus::Failed
                },
                attempts: vec![GateAttempt {
                    end: "exited",
                    exit_code: Some(i32::from(!passed)),
                    signal: None,
                    duration_ms: 2_000,
                    timeout_ms: u64::try_from(gate.timeout.as_millis()).unwrap(),
                    stdout: run.out_dir.join(format!("{}.1.stdout", gate.name)),
                    stderr: run.out_dir.join(format!("{}.1.stderr", gate.name)),
                    output_bytes: 0,
                    truncated: false,
                    needed_kill: false,
                    leftover: false,
                }],
                note: None,
            });
        }

        let outcomes: Vec<GateOutcome> = results
            .iter()
            .map(|result| GateOutcome {
                name: result.name.clone(),
                required: result.required,
                status: result.status,
            })
            .collect();
        let verdict = gate_verdict(&outcomes);
        let failure = (!failed_output.is_empty()).then(|| {
            let failed: Vec<FailedGate<'_>> = failed_output
                .iter()
                .map(|(name, output)| FailedGate {
                    name,
                    end: "exited",
                    output,
                })
                .collect();
            failure_fingerprint(&failed, &[])
        });
        let duration_ms: u64 = results.iter().map(GateResult::duration_ms).sum();
        self.advance(Duration::from_millis(duration_ms));
        self.others_after_merge(iter);
        self.inner.borrow_mut().audit.gate_runs.push(GateNote {
            iter,
            tree: Arc::new(seen),
            gates: run.gates.iter().map(|gate| gate.name.clone()).collect(),
            passed: verdict.passed(),
            fresh,
        });

        self.faults.point().map_err(gate_error)?;
        if self.faults.hiccup() {
            return Err(gate_error(PortError::new(
                "the result of the gates was lost",
            )));
        }
        Ok(GateReport {
            results,
            verdict,
            failure,
            cancelled: false,
            duration_ms,
        })
    }

    fn experiments(
        &self,
        run: &ExperimentRun<'_>,
        _cancel: &Cancel,
    ) -> Result<ExperimentReport, GateError> {
        self.faults.point().map_err(gate_error)?;
        if self.faults.hiccup() {
            return Err(gate_error(PortError::new(
                "the experiments could not be started",
            )));
        }
        let iter = iteration_of_dir(run.workdir)?;
        let Some(seen) = self.tree(iter) else {
            return Err(GateError::Workdir {
                path: run.workdir.to_owned(),
            });
        };
        assert!(
            !seen.keys().any(|path| is_ignored(path)),
            "I15: iteration {iter} is measured in a tree with ignored files in it"
        );
        let run_number = {
            let mut inner = self.inner.borrow_mut();
            inner.gate_runs += 1;
            inner.gate_runs
        };

        let mut trials = Vec::new();
        for experiment in run.experiments {
            let answer = reported(&experiment.name, &experiment.run, &seen);
            for clause in experiment.run.split(';').map(str::trim) {
                if let Some(("leave", path)) = clause.split_once(' ') {
                    // Different every time, as what a gate leaves is.
                    self.write_in_tree(iter, path, format!("run {run_number}\n").as_bytes())
                        .map_err(gate_error)?;
                }
            }
            for number in 1..=experiment.trials {
                // The first trial that gives nothing ends its experiment.
                let ran = number == 1 || answer.is_ok();
                trials.push(TrialResult {
                    experiment: experiment.name.clone(),
                    trial: number,
                    end: if ran { "exited" } else { "not_run" },
                    exit_code: ran.then_some(i32::from(answer.is_err())),
                    duration_ms: if ran { 3_000 } else { 0 },
                    values: answer.clone().ok(),
                    note: match (&answer, ran) {
                        (Ok(_), _) => None,
                        (Err(why), true) => Some(why.clone()),
                        (Err(_), false) => Some(
                            "trial 1 gave nothing, and the metrics need every trial".to_owned(),
                        ),
                    },
                });
            }
        }
        let duration_ms: u64 = trials.iter().map(|trial| trial.duration_ms).sum();
        self.advance(Duration::from_millis(duration_ms));
        self.inner
            .borrow_mut()
            .audit
            .measurements
            .push((iter, Arc::new(seen)));

        self.faults.point().map_err(gate_error)?;
        if self.faults.hiccup() {
            return Err(gate_error(PortError::new(
                "the result of the experiments was lost",
            )));
        }
        Ok(ExperimentReport {
            trials,
            cancelled: false,
            out_of_time: false,
            duration_ms,
        })
    }

    fn agent(
        &self,
        _executor: &ExecutorConfig,
        request: &AgentRequest<'_>,
        _cancel: &Cancel,
    ) -> Result<AgentOutcome, AgentError> {
        self.faults.point().map_err(agent_error)?;
        if self.faults.hiccup() {
            return Err(agent_error(PortError::new(
                "the agent could not be started",
            )));
        }
        {
            let mut inner = self.inner.borrow_mut();
            let call = (request.iter, request.phase.as_str());
            *inner.audit.agent_calls.entry(call).or_default() += 1;
            inner.audit.prompts.insert(call, request.prompt.to_owned());
        }

        if self.attentive.get() {
            let lying = self.journal.with_a_person.borrow().clone();
            for (iter, reason) in lying {
                if self
                    .inner
                    .borrow_mut()
                    .happened
                    .insert((iter, "a person decided"))
                {
                    self.person_decides(iter, &reason);
                }
            }
        }

        self.busy.change(|(now, most)| (now + 1, most.max(now + 1)));
        std::thread::sleep(self.takes.get());
        let status = agents::work(self, self.act(request.iter), request);
        self.busy.change(|(now, most)| (now - 1, most));
        let status = status?;
        let duration = Duration::from_secs(40);
        self.advance(duration);

        self.faults.point().map_err(agent_error)?;
        if self.faults.hiccup() {
            return Err(agent_error(PortError::new(
                "the answer of the agent was lost",
            )));
        }
        Ok(AgentOutcome {
            status,
            usage: AgentUsage {
                tokens_in: Some(1_200),
                tokens_out: Some(300),
                cost_micros: Some(2_500),
                ..AgentUsage::default()
            },
            duration,
            end: End::Exited { code: 0 },
            final_message: None,
            files: AgentFiles {
                prompt: request.out_dir.join("prompt.md"),
                stdout: request.out_dir.join("stdout"),
                stderr: request.out_dir.join("stderr"),
                last_message: None,
            },
            output_bytes: 0,
            leftover: false,
        })
    }
}
