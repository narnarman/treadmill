//! The engine's sign of life: `heartbeat.json` in the state directory.
//!
//! An engine at work rewrites the file every ten seconds, and at once when
//! it has recorded something. It says which process is at work, on what,
//! and when it last got anywhere. It is written for people, for `status`
//! and for the watchdog. **Whether an engine is running is decided by the
//! run lock and by nothing else**: a file can be left behind by a process
//! that was killed, and a lock cannot.
//!
//! Two times in the file answer two questions. `beat_at` moves as long as
//! the process is alive: it is written by a thread of its own. The time in
//! `last_progress_at` moves only when the engine records something in the
//! ledger. An engine whose beat is fresh and whose progress is old is
//! alive and stuck, or in a step that takes that long.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, mpsc};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use serde::{Deserialize, Serialize};
use treadmill_core::{CampaignState, Event, StepState, Timestamp};
use treadmill_ledger::write_atomic;

use crate::notify::Activity;

/// The name of the file, in the state directory.
pub(crate) const FILE: &str = "heartbeat.json";

/// The version of the file's layout.
const FORMAT: u32 = 1;

/// How often the file is rewritten when nothing happens.
pub(crate) const BEAT_INTERVAL: Duration = Duration::from_secs(10);

/// The shortest time between two writes. An engine that records a hundred
/// things in a second does not write the file a hundred times.
const MIN_GAP: Duration = Duration::from_millis(250);

/// What the file holds.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Beat {
    /// The layout of this file.
    pub(crate) format: u32,
    /// The process that wrote it.
    pub(crate) pid: u32,
    /// When that process took the campaign up.
    pub(crate) started_at: Timestamp,
    /// When the file was written.
    pub(crate) beat_at: Timestamp,
    /// When the process let the campaign go. Absent while it is at work,
    /// and absent for good when it was killed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) ended_at: Option<Timestamp>,
    /// The number of the last record of the journal.
    pub(crate) seq: u64,
    /// The open iteration. With several open, the one with the lowest
    /// number, and the others are in `beside`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) iter: Option<u64>,
    /// The phase that is running.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) phase: Option<String>,
    /// The step the engine is in the middle of.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) step: Option<String>,
    /// When that step began.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) step_started_at: Option<Timestamp>,
    /// The other open iterations, when the campaign has several lanes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) beside: Vec<Lane>,
    /// When this process last recorded something. Absent when it has
    /// recorded nothing yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) last_progress_at: Option<Timestamp>,
}

/// What goes on in one open iteration.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Lane {
    pub(crate) iter: u64,
    /// The phase that is running.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) phase: Option<String>,
    /// The step the engine is in the middle of.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) step: Option<String>,
    /// When that step began.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) step_started_at: Option<Timestamp>,
}

impl Beat {
    /// Every step the engine is in the middle of, with the time it began.
    pub(crate) fn steps(&self) -> String {
        let first = self
            .step
            .as_ref()
            .zip(self.step_started_at)
            .map(|(step, since)| match (self.iter, self.beside.is_empty()) {
                (Some(iter), false) => format!("{step} of iteration {iter} since {since}"),
                _ => format!("{step} since {since}"),
            });
        let others = self.beside.iter().filter_map(|lane| {
            let (step, since) = lane.step.as_ref().zip(lane.step_started_at)?;
            Some(format!("{step} of iteration {} since {since}", lane.iter))
        });
        first
            .into_iter()
            .chain(others)
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// Where the file of a state directory is.
pub(crate) fn path(state_dir: &Path) -> PathBuf {
    state_dir.join(FILE)
}

/// The beat a state directory holds, if it holds one that can be read.
pub(crate) fn read(state_dir: &Path) -> Option<Beat> {
    let bytes = std::fs::read(path(state_dir)).ok()?;
    let beat: Beat = serde_json::from_slice(&bytes).ok()?;
    (beat.format == FORMAT).then_some(beat)
}

/// What the engine is doing, as far as its records say.
#[derive(Clone, Debug, Default)]
struct Progress {
    seq: u64,
    /// The open iterations, lowest number first.
    lanes: Vec<Lane>,
    last_progress_at: Option<Timestamp>,
}

impl Progress {
    /// Takes the open iterations and their phases from `state`, and keeps
    /// the steps that are known.
    fn follow(&mut self, state: &CampaignState) {
        let mut before = std::mem::take(&mut self.lanes);
        self.lanes = state
            .open
            .values()
            .map(|open| {
                let known = before.iter_mut().find(|lane| lane.iter == open.iter);
                let (step, step_started_at) = known.map_or((None, None), |lane| {
                    (lane.step.take(), lane.step_started_at)
                });
                Lane {
                    iter: open.iter,
                    phase: open.running_phase().map(|phase| phase.as_str().to_owned()),
                    step,
                    step_started_at,
                }
            })
            .collect();
    }

    fn set_step(&mut self, iter: u64, step: Option<(String, Timestamp)>) {
        if let Some(lane) = self.lanes.iter_mut().find(|lane| lane.iter == iter) {
            (lane.step, lane.step_started_at) = step.unzip();
        }
    }
}

#[derive(Debug)]
enum Signal {
    /// Something was recorded.
    Progress,
    /// The engine lets the campaign go.
    Stop,
}

/// The end the ledger holds: it is told about every record.
#[derive(Clone, Debug)]
pub(crate) struct Pulse {
    progress: Arc<Mutex<Progress>>,
    signal: mpsc::Sender<Signal>,
    /// Who else wants to know that something was recorded.
    activity: Option<Activity>,
}

impl Pulse {
    /// Notes a record that was written at `at` as number `seq`, and the
    /// state it led to.
    pub(crate) fn note(&self, at: Timestamp, seq: u64, state: &CampaignState, event: &Event) {
        if let Some(activity) = &self.activity {
            activity.mark();
        }
        {
            let mut progress = lock(&self.progress);
            progress.seq = seq;
            progress.last_progress_at = Some(at);
            progress.follow(state);
            match event {
                Event::StepIntent { iter, key, .. } => {
                    progress.set_step(*iter, Some((key.clone(), at)));
                }
                Event::StepDone { iter, .. }
                | Event::StepFailed { iter, .. }
                | Event::PhaseFinished { iter, .. }
                | Event::PhaseSuspended { iter, .. } => progress.set_step(*iter, None),
                // A step that the engine before this one announced is not
                // announced again: taking over the phase begins it.
                Event::PhaseResumed { iter, .. } => {
                    let announced = state.iteration(*iter).and_then(|current| {
                        current
                            .steps
                            .iter()
                            .find(|(_, step)| matches!(step, StepState::Intent))
                            .map(|(key, _)| key.clone())
                    });
                    progress.set_step(*iter, announced.map(|key| (key, at)));
                }
                _ => {}
            }
        }
        // The thread may be gone; the record is what matters.
        let _ = self.signal.send(Signal::Progress);
    }
}

fn lock(progress: &Mutex<Progress>) -> MutexGuard<'_, Progress> {
    // A panic elsewhere does not make the last known progress wrong.
    progress.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The thread that writes the file. Dropping this writes the file one last
/// time, with the time the engine let go.
pub(crate) struct Heartbeat {
    signal: mpsc::Sender<Signal>,
    thread: Option<thread::JoinHandle<()>>,
}

impl Heartbeat {
    /// Starts to write the file of `state_dir`. `seq` is the number of the
    /// journal's last record now, and `state` the state it led to.
    pub(crate) fn start(
        state_dir: &Path,
        started_at: Timestamp,
        seq: u64,
        state: &CampaignState,
        activity: Option<Activity>,
    ) -> (Self, Pulse) {
        let mut progress = Progress {
            seq,
            ..Progress::default()
        };
        progress.follow(state);
        // Nobody works on a phase before the engine has said so.
        for lane in &mut progress.lanes {
            lane.phase = None;
        }
        let progress = Arc::new(Mutex::new(progress));
        let (signal, signals) = mpsc::channel();
        let pulse = Pulse {
            progress: Arc::clone(&progress),
            signal: signal.clone(),
            activity,
        };
        let path = path(state_dir);
        let pid = std::process::id();
        let thread = thread::spawn(move || {
            let write = |ended: bool| {
                let Ok(now) = Timestamp::try_from(SystemTime::now()) else {
                    return;
                };
                let progress = lock(&progress).clone();
                let mut lanes = progress.lanes.into_iter();
                let first = lanes.next();
                let beat = Beat {
                    format: FORMAT,
                    pid,
                    started_at,
                    beat_at: now,
                    ended_at: ended.then_some(now),
                    seq: progress.seq,
                    iter: first.as_ref().map(|lane| lane.iter),
                    phase: first.as_ref().and_then(|lane| lane.phase.clone()),
                    step_started_at: first.as_ref().and_then(|lane| lane.step_started_at),
                    step: first.and_then(|lane| lane.step),
                    beside: lanes.collect(),
                    last_progress_at: progress.last_progress_at,
                };
                if let Ok(mut bytes) = serde_json::to_vec_pretty(&beat) {
                    bytes.push(b'\n');
                    // A sign of life that cannot be written is no reason
                    // to stop living.
                    let _ = write_atomic(&path, &bytes);
                }
            };
            let mut last = Instant::now();
            let mut due = last;
            loop {
                let now = Instant::now();
                if now >= due {
                    write(false);
                    last = now;
                    due = now + BEAT_INTERVAL;
                }
                match signals.recv_timeout(due.saturating_duration_since(Instant::now())) {
                    Ok(Signal::Progress) => due = due.min(last + MIN_GAP),
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Ok(Signal::Stop) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                        write(true);
                        return;
                    }
                }
            }
        });
        (
            Self {
                signal,
                thread: Some(thread),
            },
            pulse,
        )
    }
}

impl Drop for Heartbeat {
    fn drop(&mut self) {
        let _ = self.signal.send(Signal::Stop);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const T0: Timestamp = Timestamp::UNIX_EPOCH;

    fn later(seconds: u64) -> Timestamp {
        T0.checked_add(Duration::from_secs(seconds)).unwrap()
    }

    /// Waits until the file says what `ready` wants to see.
    fn wait_for(dir: &Path, ready: impl Fn(&Beat) -> bool) -> Beat {
        let started = Instant::now();
        loop {
            if let Some(beat) = read(dir).filter(|beat| ready(beat)) {
                return beat;
            }
            assert!(
                started.elapsed() < Duration::from_secs(20),
                "the heartbeat never said so: {:?}",
                read(dir)
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn the_file_follows_what_the_engine_records_and_ends_with_it() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = CampaignState::new();
        let mut apply = |at: Timestamp, event: &Event| {
            state.apply(at, event).unwrap();
            state.clone()
        };
        let created = apply(
            T0,
            &Event::CampaignCreated {
                name: "demo".to_owned(),
                mission: "m".to_owned(),
            },
        );

        let (heartbeat, pulse) = Heartbeat::start(dir.path(), later(1), 1, &created, None);
        let first = wait_for(dir.path(), |_| true);
        assert_eq!(first.pid, std::process::id());
        assert_eq!(first.started_at, later(1));
        assert_eq!((first.seq, first.iter, first.ended_at), (1, None, None));
        assert_eq!(first.last_progress_at, None);

        let started = Event::IterationStarted { iter: 1 };
        pulse.note(later(2), 2, &apply(later(2), &started), &started);
        let phase = Event::PhaseStarted {
            iter: 1,
            phase: treadmill_core::Phase::Plan,
            attempt: 1,
        };
        pulse.note(later(3), 3, &apply(later(3), &phase), &phase);
        let intent = Event::StepIntent {
            iter: 1,
            key: "plan.tree".to_owned(),
            detail: json!({}),
        };
        pulse.note(later(4), 4, &apply(later(4), &intent), &intent);
        let at_work = wait_for(dir.path(), |beat| beat.seq == 4);
        assert_eq!(at_work.iter, Some(1));
        assert_eq!(at_work.phase.as_deref(), Some("plan"));
        assert_eq!(at_work.step.as_deref(), Some("plan.tree"));
        assert_eq!(at_work.step_started_at, Some(later(4)));
        assert_eq!(at_work.last_progress_at, Some(later(4)));

        let done = Event::StepDone {
            iter: 1,
            key: "plan.tree".to_owned(),
            result: json!({}),
        };
        let after = apply(later(5), &done);
        pulse.note(later(5), 5, &after, &done);
        let between = wait_for(dir.path(), |beat| beat.seq == 5);
        assert_eq!((between.step, between.step_started_at), (None, None));
        assert_eq!(between.phase.as_deref(), Some("plan"));

        // An engine that takes over goes on with the step that the one
        // before it announced.
        let intent = Event::StepIntent {
            iter: 1,
            key: "plan.agent.1".to_owned(),
            detail: json!({}),
        };
        apply(later(6), &intent);
        let resumed = Event::PhaseResumed {
            iter: 1,
            phase: treadmill_core::Phase::Plan,
            attempt: 2,
            cause: "crash".to_owned(),
        };
        pulse.note(later(7), 7, &apply(later(7), &resumed), &resumed);
        let taken_over = wait_for(dir.path(), |beat| beat.seq == 7);
        assert_eq!(taken_over.step.as_deref(), Some("plan.agent.1"));
        assert_eq!(taken_over.step_started_at, Some(later(7)));

        drop(heartbeat);
        let last = read(dir.path()).unwrap();
        assert_eq!(last.ended_at, Some(last.beat_at));
        assert_eq!(last.seq, 7);
        // Whoever still holds the other end can go on noting records.
        pulse.note(later(6), 6, &after, &done);
    }

    #[test]
    fn every_open_iteration_has_its_own_step() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = CampaignState::new();
        let created = Event::CampaignCreated {
            name: "demo".to_owned(),
            mission: "m".to_owned(),
        };
        state.apply(T0, &created).unwrap();
        let (_heartbeat, pulse) = Heartbeat::start(dir.path(), T0, 1, &state, None);
        let mut seq = 1;
        let mut note = |event: Event| {
            seq += 1;
            state.apply(later(seq), &event).unwrap();
            pulse.note(later(seq), seq, &state, &event);
            seq
        };
        for iter in [1, 2] {
            note(Event::IterationStarted { iter });
            note(Event::PhaseStarted {
                iter,
                phase: treadmill_core::Phase::Plan,
                attempt: 1,
            });
            note(Event::StepIntent {
                iter,
                key: "plan.tree".to_owned(),
                detail: json!({}),
            });
        }
        let last = note(Event::StepDone {
            iter: 1,
            key: "plan.tree".to_owned(),
            result: json!({}),
        });
        let beat = wait_for(dir.path(), |beat| beat.seq == last);
        assert_eq!((beat.iter, beat.step.as_deref()), (Some(1), None));
        assert_eq!(beat.beside.len(), 1);
        assert_eq!(beat.beside[0].iter, 2);
        assert_eq!(
            beat.steps(),
            format!("plan.tree of iteration 2 since {}", later(7))
        );
    }

    #[test]
    fn a_file_that_is_missing_or_of_another_layout_is_no_beat() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(read(dir.path()), None);
        std::fs::write(path(dir.path()), b"{ not json").unwrap();
        assert_eq!(read(dir.path()), None);
        std::fs::write(
            path(dir.path()),
            br#"{"format": 2, "pid": 1, "started_at": "2026-12-10T16:04:35Z",
                "beat_at": "2026-12-10T16:04:35Z", "seq": 1}"#,
        )
        .unwrap();
        assert_eq!(read(dir.path()), None);
    }
}
