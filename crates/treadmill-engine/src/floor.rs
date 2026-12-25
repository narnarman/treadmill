//! Several iterations at work at the same time.
//!
//! A tick with one lane does one thing after the other. With several, each
//! phase that runs gets a thread of its own, and still only one of them
//! acts at any moment: the one that has *the floor*. Whoever has it reads
//! the state, records what it does, works on the repository and talks to
//! the forge, exactly as a tick with one lane would. It gives the floor up
//! for the three things that take long and touch nothing but the working
//! tree of its own iteration: a call of an agent, a run of the gates, a run
//! of the experiments ([`Held::apart`]).
//!
//! Three things follow, and none of them needs a lock of its own:
//!
//! * The ledger has one writer, and every record follows from the state it
//!   was decided on.
//! * What git does in the shared repository (fetching, making and removing
//!   working trees, pushing) is never done by two at a time. It would fail
//!   on git's own lock files otherwise.
//! * Whatever a lane looks at stays as it is until the lane lets go of the
//!   floor. What was true before a call of an agent has to be looked at
//!   again after it, and the steps do.
//!
//! # Turns
//!
//! In a tick that works for real, whoever asks first has the floor next.
//! A simulation has to do the same thing twice in the same way, so there the
//! lanes take turns in an order that is drawn from a number
//! ([`TickOptions::turns`](crate::TickOptions)), and what runs apart runs
//! while everybody else waits.

use std::any::Any;
use std::collections::{BTreeMap, BTreeSet};
use std::ops::{Deref, DerefMut};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use treadmill_core::Phase;

use crate::error::EngineError;
use crate::ports::Ledger;
use crate::tick::TickEnd;

/// How long somebody who waits for something sleeps before looking again.
/// Most of what is waited for is announced; a signal and a request to stop
/// are not.
const LOOK_AGAIN: Duration = Duration::from_millis(500);

/// The one who gives out the work: the tick itself.
pub(crate) const FOREMAN: u64 = 0;

/// How a phase that ran in a lane was left.
pub(crate) enum Left {
    /// It ended, or it waits. The campaign goes on.
    Settled,
    /// The tick has to end.
    Ends(TickEnd),
    /// The engine cannot go on.
    Failed(EngineError),
    /// The lane panicked.
    Panicked(Box<dyn Any + Send>),
}

/// What the lanes of a tick have in common. Whoever has the floor has it.
pub(crate) struct Common<'a> {
    pub(crate) ledger: &'a mut dyn Ledger,
    /// How many records this tick made.
    pub(crate) records: u64,
    /// How many steps this tick took to an end, a good one or not.
    pub(crate) steps: u64,
    pub(crate) trouble: Option<String>,
    /// What did not work and does not hold the campaign up.
    pub(crate) warnings: Vec<String>,
    /// The values the configurations read so far trusted the engine with.
    /// Every record is looked through with them before it is made.
    pub(crate) secrets: Vec<Vec<u8>>,
    /// The phases that run in a lane of their own, by iteration.
    pub(crate) running: BTreeMap<u64, Phase>,
    /// What came of those that ended since the tick last looked.
    pub(crate) left: Vec<Left>,
    /// The tick is ending. Who works on a phase lets go of it before the
    /// next step.
    pub(crate) ending: bool,
    /// How many calls of each executor are under way.
    calls: BTreeMap<String, u32>,
    turns: Option<Turns>,
}

/// Whose turn it is, in a tick whose lanes take turns.
struct Turns {
    /// Everybody who takes turns.
    present: BTreeSet<u64>,
    now: u64,
    /// The state of the generator the order is drawn from.
    state: u64,
}

impl Turns {
    /// Draws who is next. SplitMix64.
    fn draw(&mut self) {
        self.state = self.state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut mixed = self.state;
        mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        mixed ^= mixed >> 31;
        let count = u64::try_from(self.present.len()).unwrap_or(1).max(1);
        let at = usize::try_from(mixed % count).unwrap_or(0);
        self.now = self.present.iter().nth(at).copied().unwrap_or(FOREMAN);
    }
}

/// Where the lanes of one tick meet.
pub(crate) struct Floor<'a> {
    common: Mutex<Common<'a>>,
    bell: Condvar,
}

impl<'a> Floor<'a> {
    pub(crate) fn new(ledger: &'a mut dyn Ledger, turns: Option<u64>) -> Self {
        Self {
            common: Mutex::new(Common {
                ledger,
                records: 0,
                steps: 0,
                trouble: None,
                warnings: Vec::new(),
                secrets: Vec::new(),
                running: BTreeMap::new(),
                left: Vec::new(),
                ending: false,
                calls: BTreeMap::new(),
                turns: turns.map(|seed| Turns {
                    present: BTreeSet::from([FOREMAN]),
                    now: FOREMAN,
                    state: seed,
                }),
            }),
            bell: Condvar::new(),
        }
    }

    /// The end of the tick: what is left in common.
    pub(crate) fn into_common(self) -> Common<'a> {
        self.common
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Takes the floor as `me`, when it is free.
    pub(crate) fn take(&self, me: u64) -> Held<'_, 'a> {
        Held {
            floor: self,
            me,
            common: Some(self.wait_for_turn(me, self.lock())),
        }
    }

    /// A lane that panicked while it had the floor left the ledger as its
    /// last whole record made it. The tick ends for it in any case.
    fn lock(&self) -> MutexGuard<'_, Common<'a>> {
        self.common.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn wait_for_turn<'f>(
        &'f self,
        me: u64,
        mut common: MutexGuard<'f, Common<'a>>,
    ) -> MutexGuard<'f, Common<'a>> {
        while common.turns.as_ref().is_some_and(|turns| turns.now != me) {
            common = self
                .bell
                .wait(common)
                .unwrap_or_else(PoisonError::into_inner);
        }
        common
    }

    /// Notes that a lane for `iter` is about to start. Called by the one
    /// who starts it, so that the order of the turns does not depend on
    /// how fast a thread comes up.
    pub(crate) fn enter(common: &mut Common<'a>, iter: u64, phase: Phase) {
        common.running.insert(iter, phase);
        if let Some(turns) = &mut common.turns {
            turns.present.insert(iter);
        }
    }

    /// The lane for `iter` is over.
    pub(crate) fn leave(&self, iter: u64, left: Left) {
        let mut common = self.lock();
        common.running.remove(&iter);
        if !matches!(left, Left::Settled) {
            common.ending = true;
        }
        common.left.push(left);
        if let Some(turns) = &mut common.turns {
            turns.present.remove(&iter);
            // A lane that panicked may have done so out of turn, and its
            // turn is over either way.
            turns.draw();
        }
        drop(common);
        self.bell.notify_all();
    }

    /// The tick itself broke off. Nobody waits for its turn any more, so
    /// that the lanes come to their end.
    pub(crate) fn abandon(&self) {
        let mut common = self.lock();
        common.ending = true;
        common.turns = None;
        drop(common);
        self.bell.notify_all();
    }
}

/// The floor, in the hands of a lane or of the tick itself.
pub(crate) struct Held<'f, 'a> {
    floor: &'f Floor<'a>,
    me: u64,
    /// `None` only inside [`pause`](Self::pause) and
    /// [`apart`](Self::apart), where nobody can look.
    common: Option<MutexGuard<'f, Common<'a>>>,
}

impl<'a> Deref for Held<'_, 'a> {
    type Target = Common<'a>;

    fn deref(&self) -> &Common<'a> {
        match &self.common {
            Some(common) => common,
            None => unreachable!("the floor is given up only while nobody can look"),
        }
    }
}

impl<'a> DerefMut for Held<'_, 'a> {
    fn deref_mut(&mut self) -> &mut Common<'a> {
        match &mut self.common {
            Some(common) => common,
            None => unreachable!("the floor is given up only while nobody can look"),
        }
    }
}

impl<'f, 'a> Held<'f, 'a> {
    pub(crate) fn floor(&self) -> &'f Floor<'a> {
        self.floor
    }

    /// Lets the others go on, and takes the floor again when one of them
    /// has something to tell or a moment has passed.
    pub(crate) fn pause(&mut self) {
        let Some(mut common) = self.common.take() else {
            return;
        };
        let common = if let Some(turns) = &mut common.turns {
            turns.draw();
            if turns.now != self.me {
                self.floor.bell.notify_all();
            }
            self.floor.wait_for_turn(self.me, common)
        } else {
            self.floor
                .bell
                .wait_timeout(common, LOOK_AGAIN)
                .unwrap_or_else(PoisonError::into_inner)
                .0
        };
        self.common = Some(common);
    }

    /// Does something that takes long and needs nothing of what the lanes
    /// have in common, while the others go on.
    pub(crate) fn apart<T>(&mut self, work: impl FnOnce() -> T) -> T {
        if self.turns.is_some() {
            self.pause();
            let done = work();
            self.pause();
            return done;
        }
        self.common = None;
        let done = work();
        self.common = Some(self.floor.wait_for_turn(self.me, self.floor.lock()));
        done
    }

    /// Whether another call of `executor` may start beside those under way.
    pub(crate) fn may_call(&self, executor: &str, most: Option<u32>) -> bool {
        most.is_none_or(|most| self.calls.get(executor).copied().unwrap_or(0) < most)
    }

    /// Does the work of one call of `executor` apart, and counts it as
    /// under way meanwhile.
    pub(crate) fn call<T>(&mut self, executor: &str, work: impl FnOnce() -> T) -> T {
        *self.calls.entry(executor.to_owned()).or_insert(0) += 1;
        let done = self.apart(work);
        if let Some(calls) = self.calls.get_mut(executor) {
            *calls = calls.saturating_sub(1);
        }
        self.floor.bell.notify_all();
        done
    }
}
