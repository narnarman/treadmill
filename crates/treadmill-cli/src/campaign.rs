//! A campaign on disk: the lock, the journal, the replayed state and the
//! snapshot, kept consistent with each other.
//!
//! The order of writes is the contract:
//!
//! 1. An event is tried on a copy of the state. If the state machine refuses
//!    it, nothing is written.
//! 2. The event is appended to the journal and synced. From here on it has
//!    happened.
//! 3. The snapshot `state.json` is replaced. It is a derived file, never
//!    the source of state: whatever it says, the journal can say again.
//!
//! The engine reads two things back from the snapshot. One is the journal
//! head it names, as proof that this record was acknowledged once (see
//! [`Journal::open_anchored`]). The other is the state itself, to go on
//! from in place of replaying every record: a campaign that has run for
//! months has a journal that takes seconds to read, and the engine opens
//! it at every tick. The kept state is used only when all of this holds:
//!
//! - it was written by a version whose state means the same
//!   ([`STATE_VERSION`]);
//! - its seal fits: the hash of the state and of the head it belongs to.
//!   The seal is not a signature. It finds a file that was edited by hand
//!   or damaged, not one that was forged;
//! - the journal still has the head's record, with the hash it had;
//! - the records after the head are accepted by the kept state;
//! - the whole journal was read less than [`FULL_REPLAY_EVERY`] ago.
//!
//! Otherwise the journal is replayed from its first record, as it always
//! can be, and the snapshot is written anew.
//!
//! A reader that wants a consistent view reads the snapshot first and the
//! journal second: the journal is then at least as new as the snapshot.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use treadmill_core::{CampaignState, Event, STATE_VERSION, Timestamp};
use treadmill_engine::ports::{Ledger, RecordError};
use treadmill_failpoint::failpoint;
use treadmill_ledger::{
    BoxError, ChainHash, Error as LedgerError, Head, Journal, Options, Record, Repair, RunLock,
    ScanReport, write_atomic,
};

use crate::alert::Alert;
use crate::error::CliError;
use crate::heartbeat::Pulse;

/// Version of the snapshot file's layout.
pub(crate) const SNAPSHOT_FORMAT: u32 = 1;

/// The failpoint between the append of a record and everything that
/// follows it. With a count (`ledger.record@7`) it names the seventh record
/// this process writes.
pub(crate) const RECORD_FAILPOINT: &str = "ledger.record";

/// The files of one campaign.
#[derive(Clone, Debug)]
pub(crate) struct Layout {
    root: PathBuf,
}

impl Layout {
    pub(crate) const fn new(root: PathBuf) -> Self {
        Self { root }
    }

    /// The state directory.
    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    /// Journal segments and the snapshot.
    pub(crate) fn ledger_dir(&self) -> PathBuf {
        self.root.join("ledger")
    }

    /// The state snapshot.
    pub(crate) fn snapshot_path(&self) -> PathBuf {
        self.ledger_dir().join("state.json")
    }

    /// Fails unless a ledger directory exists.
    pub(crate) fn require_existing(&self) -> Result<(), CliError> {
        if self.ledger_dir().is_dir() {
            Ok(())
        } else {
            Err(CliError::NotAllowed(format!(
                "there is no campaign in {}; create one with `treadmill init`",
                self.root.display()
            )))
        }
    }
}

/// How long an engine goes on from kept states before it reads the whole
/// journal again. Damage in an old part of the journal is found by then
/// at the latest; `treadmill ledger verify` finds it at once.
pub(crate) const FULL_REPLAY_EVERY: Duration = Duration::from_secs(24 * 60 * 60);

/// What lets an engine go on from the snapshot's state.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Resume {
    /// [`STATE_VERSION`] of the engine that wrote the state.
    state_version: u32,
    /// See [`seal`].
    seal: String,
    /// When the whole journal was last read from its first record.
    verified_at: Timestamp,
}

#[derive(Serialize)]
struct SnapshotOut<'a> {
    format: u32,
    written_at: Timestamp,
    ledger: Option<Head>,
    resume: Resume,
    state: &'a CampaignState,
}

#[derive(Deserialize)]
struct SnapshotIn {
    format: u32,
    ledger: Option<Head>,
    /// Missing in a snapshot of a version that did not go on from one.
    #[serde(default)]
    resume: Option<Resume>,
    #[serde(default)]
    state: serde_json::Value,
}

/// A state that was kept in the snapshot and may be gone on from.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Kept {
    pub(crate) state: CampaignState,
    verified_at: Timestamp,
}

/// The hash that ties a state to the journal head it was written for.
fn seal(head: Option<Head>, state: &CampaignState) -> Result<String, serde_json::Error> {
    let mut bytes = match head {
        Some(head) => format!("{} {}\n", head.seq, head.hash).into_bytes(),
        None => b"0\n".to_vec(),
    };
    serde_json::to_writer(&mut bytes, state)?;
    Ok(ChainHash::of(&bytes).to_string())
}

/// Reads the journal head named by the snapshot, if there is a snapshot.
pub(crate) fn read_anchor(path: &Path) -> Result<Option<Head>, CliError> {
    Ok(read_snapshot(path)?.0)
}

/// Reads the snapshot: the journal head it names, and its state when that
/// may be gone on from. A state that may not is no error: the journal is
/// replayed in its place.
pub(crate) fn read_snapshot(path: &Path) -> Result<(Option<Head>, Option<Kept>), CliError> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok((None, None)),
        Err(error) => {
            return Err(CliError::io(format!("cannot read {}", path.display()))(
                error,
            ));
        }
    };
    let damaged = |reason: String| CliError::Snapshot {
        path: path.to_owned(),
        reason,
    };
    let snapshot: SnapshotIn =
        serde_json::from_slice(&bytes).map_err(|error| damaged(error.to_string()))?;
    if snapshot.format != SNAPSHOT_FORMAT {
        return Err(damaged(format!(
            "it has format {}, this version reads format {SNAPSHOT_FORMAT}",
            snapshot.format
        )));
    }
    let kept = snapshot.resume.and_then(|resume| {
        if resume.state_version != STATE_VERSION {
            return None;
        }
        let state: CampaignState = serde_json::from_value(snapshot.state).ok()?;
        (seal(snapshot.ledger, &state).ok()? == resume.seal).then_some(Kept {
            state,
            verified_at: resume.verified_at,
        })
    });
    Ok((snapshot.ledger, kept))
}

/// True when the whole journal was read at `verified_at` and that is not
/// long ago. A time in the future is not: the clock was set back, and how
/// long ago it was is not known.
fn read_recently(verified_at: Timestamp, now: Timestamp) -> bool {
    let micros = i64::try_from(FULL_REPLAY_EVERY.as_micros()).unwrap_or(i64::MAX);
    verified_at <= now && now.as_micros().saturating_sub(verified_at.as_micros()) < micros
}

/// Returns a replay visitor that folds records into `state`.
pub(crate) fn replay_into(
    state: &mut CampaignState,
) -> impl FnMut(&Record) -> Result<(), BoxError> + '_ {
    move |record| {
        let at = Timestamp::parse_rfc3339(&record.ts)?;
        let event = Event::from_parts(&record.kind, record.data.clone())?;
        state.apply(at, &event)?;
        Ok(())
    }
}

/// Replays the journal without changing anything and without a lock.
///
/// Also reports the hash found at `watch`, so the caller can compare it with
/// an anchor without failing the scan.
pub(crate) fn replay_read_only(
    layout: &Layout,
    watch: Option<u64>,
) -> Result<(CampaignState, ScanReport, Option<ChainHash>), CliError> {
    let mut state = CampaignState::new();
    let mut watched = None;
    let report = {
        let mut replay = replay_into(&mut state);
        treadmill_ledger::scan(&layout.ledger_dir(), |record| {
            if Some(record.seq) == watch {
                watched = Some(record.hash);
            }
            replay(record)
        })?
    };
    Ok((state, report, watched))
}

/// What opening a campaign did to the ledger.
#[derive(Debug, Default)]
pub(crate) struct OpenNotes {
    /// A torn tail was cut off.
    pub(crate) repaired: Option<Repair>,
    /// A loss of acknowledged records was accepted: the missing record and
    /// the sequence number the journal ended at.
    pub(crate) rewound: Option<(Head, u64)>,
    /// The record whose kept state the engine went on from. `None` when
    /// the journal was replayed from its first record.
    pub(crate) resumed_from: Option<u64>,
}

/// How strictly the snapshot's anchor is applied when opening.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AnchorPolicy {
    /// Refuse a journal that no longer contains the anchor.
    Enforce,
    /// Continue from such a journal and record that this was done.
    AcceptLoss,
}

/// A campaign open for writing. Holds the run lock for its whole life.
#[derive(Debug)]
pub(crate) struct Campaign {
    layout: Layout,
    state: CampaignState,
    /// Told about every record, when an engine shows a sign of life.
    pulse: Option<Pulse>,
    /// What was recorded that a person should hear of, and when, until
    /// it is taken.
    alerts: Vec<(Timestamp, Alert)>,
    /// When the whole journal was last read from its first record.
    verified_at: Timestamp,
    // Field order matters: the journal is closed before the lock is released.
    journal: Journal,
    _lock: RunLock,
}

impl Campaign {
    /// Takes the lock, replays the journal and brings the snapshot up to
    /// date.
    ///
    /// With `create`, a missing state directory is created; without it, a
    /// missing ledger is an error and nothing is created.
    pub(crate) fn open(
        layout: &Layout,
        now: Timestamp,
        create: bool,
        policy: AnchorPolicy,
    ) -> Result<(Self, OpenNotes), CliError> {
        if !create {
            layout.require_existing()?;
        }
        let lock = RunLock::try_acquire(layout.root())
            .map_err(CliError::io(format!(
                "cannot lock {}",
                layout.root().display()
            )))?
            .ok_or_else(|| CliError::Busy {
                dir: layout.root().to_owned(),
                holder: RunLock::holder_hint(layout.root()),
            })?;

        let (anchor, kept) = read_snapshot(&layout.snapshot_path())?;
        let ledger_dir = layout.ledger_dir();
        let mut state = CampaignState::new();
        let mut hash_at_anchor = None;
        let mut verified_at = now;
        let mut notes = OpenNotes::default();

        // Going on from the kept state, when there is one to go on from.
        let mut opened = None;
        if policy == AnchorPolicy::Enforce
            && let Some(anchor) = anchor
            && let Some(kept) = kept
            && read_recently(kept.verified_at, now)
        {
            let mut from_kept = kept.state;
            match Journal::open_after(
                &ledger_dir,
                Options::default(),
                anchor,
                replay_into(&mut from_kept),
            ) {
                Ok(found) => {
                    state = from_kept;
                    verified_at = kept.verified_at;
                    notes.resumed_from = Some(anchor.seq);
                    opened = Some(found);
                }
                // The kept state does not take what the journal says came
                // after it, so it is not what the journal amounts to.
                // Nothing was changed; the replay below says what is.
                Err(LedgerError::Replay { .. }) => {}
                Err(error) => return Err(error.into()),
            }
        }
        let (journal, report) = match (opened, anchor, policy) {
            (Some(opened), _, _) => opened,
            (None, Some(anchor), AnchorPolicy::Enforce) => Journal::open_anchored(
                &ledger_dir,
                Options::default(),
                anchor,
                replay_into(&mut state),
            )?,
            _ => {
                let mut replay = replay_into(&mut state);
                Journal::open(&ledger_dir, Options::default(), |record| {
                    if anchor.is_some_and(|anchor| anchor.seq == record.seq) {
                        hash_at_anchor = Some(record.hash);
                    }
                    replay(record)
                })?
            }
        };

        let mut campaign = Self {
            layout: layout.clone(),
            state,
            pulse: None,
            alerts: Vec::new(),
            verified_at,
            journal,
            _lock: lock,
        };
        let mut recorded = false;

        if let Some(repair) = report.repaired {
            campaign.record(
                now,
                &Event::LedgerRepaired {
                    dropped_bytes: repair.dropped_bytes,
                },
            )?;
            notes.repaired = Some(repair);
            recorded = true;
        }
        if policy == AnchorPolicy::AcceptLoss
            && let Some(anchor) = anchor
            && hash_at_anchor != Some(anchor.hash)
        {
            let head_seq = report.head.map_or(0, |head| head.seq);
            campaign.record(
                now,
                &Event::LedgerRewound {
                    known_seq: anchor.seq,
                    known_hash: anchor.hash.to_string(),
                    head_seq,
                },
            )?;
            notes.rewound = Some((anchor, head_seq));
            recorded = true;
        }
        // A crash between an append and its snapshot leaves the snapshot one
        // step behind; a deleted snapshot is simply missing. Catch up. And
        // after reading the whole journal, write down that it was read, and
        // a state the next engine can go on from.
        if !recorded && (campaign.journal.head() != anchor || notes.resumed_from.is_none()) {
            campaign.write_snapshot(now)?;
        }
        Ok((campaign, notes))
    }

    /// The replayed state.
    pub(crate) const fn state(&self) -> &CampaignState {
        &self.state
    }

    /// The last record of the journal.
    pub(crate) const fn head(&self) -> Option<Head> {
        self.journal.head()
    }

    /// Records one event: validate, append, apply, snapshot.
    ///
    /// The timestamp is `now`, or the previous event's time if the clock
    /// went backwards, so times in the journal never decrease.
    ///
    /// A text in the event that holds something shaped like a credential
    /// is replaced first (see [`Event::scrubbed`]). The engine does that
    /// too, with the values it was trusted with; this is the same door for
    /// what an operator typed into a command.
    pub(crate) fn record(&mut self, now: Timestamp, event: &Event) -> Result<(), CliError> {
        let scrubbed = event.scrubbed(&[]).map_err(|error| {
            CliError::Internal(format!(
                "a {} record holds something shaped like a credential and cannot be written \
                 without it: {error}",
                event.kind()
            ))
        })?;
        let event = scrubbed.as_ref().unwrap_or(event);
        let at = self.state.last_event_at.map_or(now, |last| now.max(last));
        let mut next = self.state.clone();
        next.apply(at, event)
            .map_err(|error| CliError::NotAllowed(error.to_string()))?;
        let (kind, data) = event
            .to_parts()
            .map_err(|error| CliError::Internal(error.to_string()))?;
        self.journal.append(&at.to_rfc3339(), kind, &data)?;
        // Dying here is dying with the record made and nothing after it:
        // the snapshot is one step behind, and whoever asked for the record
        // never learned that it was written.
        failpoint(RECORD_FAILPOINT);
        self.state = next;
        if let Some(pulse) = &self.pulse {
            pulse.note(at, self.seq(), &self.state, event);
        }
        self.alerts
            .extend(Alert::of(event).map(|alert| (at, alert)));
        self.write_snapshot(at)
    }

    /// What was recorded since the last call that a person should hear
    /// of, each with the time of its record.
    pub(crate) fn take_alerts(&mut self) -> Vec<(Timestamp, Alert)> {
        std::mem::take(&mut self.alerts)
    }

    /// The number of the journal's last record. Zero for an empty journal.
    pub(crate) fn seq(&self) -> u64 {
        self.journal.head().map_or(0, |head| head.seq)
    }

    /// Has `pulse` told about every record from now on.
    pub(crate) fn watch(&mut self, pulse: Pulse) {
        self.pulse = Some(pulse);
    }

    fn write_snapshot(&self, at: Timestamp) -> Result<(), CliError> {
        let snapshot = SnapshotOut {
            format: SNAPSHOT_FORMAT,
            written_at: at,
            ledger: self.journal.head(),
            resume: Resume {
                state_version: STATE_VERSION,
                seal: seal(self.journal.head(), &self.state)
                    .map_err(|error| CliError::Internal(error.to_string()))?,
                verified_at: self.verified_at,
            },
            state: &self.state,
        };
        let mut bytes = serde_json::to_vec_pretty(&snapshot)
            .map_err(|error| CliError::Internal(error.to_string()))?;
        bytes.push(b'\n');
        let path = self.layout.snapshot_path();
        write_atomic(&path, &bytes).map_err(CliError::io(format!(
            "the journal is up to date, but the snapshot {} could not be written",
            path.display()
        )))
    }
}

/// The campaign on disk is the ledger the engine records in.
impl Ledger for Campaign {
    fn state(&self) -> &CampaignState {
        &self.state
    }

    fn record(&mut self, now: Timestamp, event: &Event) -> Result<(), RecordError> {
        Self::record(self, now, event).map_err(|error| match error {
            CliError::NotAllowed(reason) => RecordError::Refused {
                kind: event.kind(),
                reason,
            },
            other => RecordError::Storage(Box::new(other)),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use treadmill_core::CampaignStatus;

    use super::*;

    const T0: Timestamp = Timestamp::UNIX_EPOCH;

    fn later(seconds: u64) -> Timestamp {
        T0.checked_add(Duration::from_secs(seconds)).unwrap()
    }

    fn layout(dir: &tempfile::TempDir) -> Layout {
        Layout::new(dir.path().join("state"))
    }

    fn created(layout: &Layout) -> Campaign {
        let (mut campaign, notes) =
            Campaign::open(layout, T0, true, AnchorPolicy::Enforce).unwrap();
        assert!(notes.repaired.is_none() && notes.rewound.is_none());
        campaign
            .record(
                T0,
                &Event::CampaignCreated {
                    name: "demo".into(),
                    mission: "test".into(),
                },
            )
            .unwrap();
        campaign
    }

    fn reopen(layout: &Layout) -> (Campaign, OpenNotes) {
        Campaign::open(layout, later(100), false, AnchorPolicy::Enforce).unwrap()
    }

    fn last_segment(layout: &Layout) -> PathBuf {
        let mut segments: Vec<PathBuf> = fs::read_dir(layout.ledger_dir())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| {
                path.extension()
                    .is_some_and(|extension| extension == "jsonl")
            })
            .collect();
        segments.sort();
        segments.pop().unwrap()
    }

    #[test]
    fn nothing_is_created_without_create() {
        let dir = tempfile::tempdir().unwrap();
        let layout = layout(&dir);
        let error = Campaign::open(&layout, T0, false, AnchorPolicy::Enforce).unwrap_err();
        assert!(matches!(error, CliError::NotAllowed(_)));
        assert!(!layout.root().exists());
    }

    #[test]
    fn state_survives_reopening_and_the_snapshot_names_the_head() {
        let dir = tempfile::tempdir().unwrap();
        let layout = layout(&dir);
        let mut campaign = created(&layout);
        campaign
            .record(
                later(5),
                &Event::CampaignPaused {
                    reason: "lunch".into(),
                },
            )
            .unwrap();
        let state = campaign.state().clone();
        let head = campaign.head();
        drop(campaign);

        assert_eq!(read_anchor(&layout.snapshot_path()).unwrap(), head);
        let snapshot: serde_json::Value =
            serde_json::from_slice(&fs::read(layout.snapshot_path()).unwrap()).unwrap();
        assert_eq!(snapshot["format"], 1);
        assert_eq!(snapshot["state"]["status"]["state"], "paused");
        assert_eq!(snapshot["state"]["campaign"]["name"], "demo");

        let (campaign, notes) = reopen(&layout);
        assert_eq!(campaign.state(), &state);
        assert_eq!(campaign.head(), head);
        assert!(notes.repaired.is_none());
    }

    #[test]
    fn what_an_operator_typed_is_recorded_without_the_credential_in_it() {
        let dir = tempfile::tempdir().unwrap();
        let layout = layout(&dir);
        let mut campaign = created(&layout);
        // Put together here: no file of this repository holds a text with
        // the shape of a credential.
        let token = format!("{}{}", ["gh", "p_"].concat(), "k".repeat(36));
        campaign
            .record(
                later(5),
                &Event::CampaignPaused {
                    reason: format!("the token {token} was rejected"),
                },
            )
            .unwrap();
        // The record was made, the campaign is paused, and what was typed
        // is neither in the journal nor in the snapshot.
        assert!(matches!(
            &campaign.state().status,
            CampaignStatus::Paused { reason, .. } if reason == treadmill_core::REMOVED_SECRET
        ));
        drop(campaign);
        for file in [last_segment(&layout), layout.snapshot_path()] {
            let text = fs::read_to_string(&file).unwrap();
            assert!(!text.contains(&token), "{}", file.display());
        }
        assert!(
            fs::read_to_string(last_segment(&layout))
                .unwrap()
                .contains(treadmill_core::REMOVED_SECRET)
        );
        // What was written is what is read back.
        let (campaign, notes) = reopen(&layout);
        assert!(notes.repaired.is_none() && notes.rewound.is_none());
        assert!(matches!(
            &campaign.state().status,
            CampaignStatus::Paused { .. }
        ));
    }

    #[test]
    fn a_refused_event_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let layout = layout(&dir);
        let mut campaign = created(&layout);
        let head = campaign.head();
        let error = campaign
            .record(later(1), &Event::CampaignResumed {})
            .unwrap_err();
        assert!(matches!(error, CliError::NotAllowed(_)));
        assert_eq!(campaign.head(), head);
        assert_eq!(campaign.state().status, CampaignStatus::Active);
    }

    #[test]
    fn only_one_process_may_hold_a_campaign() {
        let dir = tempfile::tempdir().unwrap();
        let layout = layout(&dir);
        let campaign = created(&layout);
        let error = Campaign::open(&layout, T0, false, AnchorPolicy::Enforce).unwrap_err();
        assert!(
            matches!(&error, CliError::Busy { holder, .. } if *holder == Some(std::process::id())),
            "{error:?}"
        );
        drop(campaign);
        reopen(&layout);
    }

    #[test]
    fn journal_times_never_go_backwards() {
        let dir = tempfile::tempdir().unwrap();
        let layout = layout(&dir);
        let (mut campaign, _) =
            Campaign::open(&layout, later(50), true, AnchorPolicy::Enforce).unwrap();
        let create = Event::CampaignCreated {
            name: "demo".into(),
            mission: "test".into(),
        };
        campaign.record(later(50), &create).unwrap();
        // The clock jumps back by 40 seconds.
        campaign
            .record(later(10), &Event::CampaignPaused { reason: "x".into() })
            .unwrap();
        assert_eq!(campaign.state().last_event_at, Some(later(50)));
        drop(campaign);

        let mut times = Vec::new();
        treadmill_ledger::scan(&layout.ledger_dir(), |record| {
            times.push(record.ts.clone());
            Ok(())
        })
        .unwrap();
        assert!(times.is_sorted(), "{times:?}");
    }

    #[test]
    fn a_torn_tail_is_repaired_and_the_repair_is_recorded() {
        let dir = tempfile::tempdir().unwrap();
        let layout = layout(&dir);
        drop(created(&layout));
        let segment = last_segment(&layout);
        let mut bytes = fs::read(&segment).unwrap();
        bytes.extend_from_slice(b"{\"hash\":\"0123");
        fs::write(&segment, bytes).unwrap();

        let (campaign, notes) = reopen(&layout);
        let repair = notes.repaired.expect("the tail is cut off");
        assert_eq!(repair.dropped_bytes, 13);
        assert_eq!(fs::read(&repair.backup).unwrap(), b"{\"hash\":\"0123");
        assert_eq!(campaign.head().map(|head| head.seq), Some(2));
        drop(campaign);

        let mut kinds = Vec::new();
        treadmill_ledger::scan(&layout.ledger_dir(), |record| {
            kinds.push(record.kind.clone());
            Ok(())
        })
        .unwrap();
        assert_eq!(kinds, ["campaign.created", "ledger.repaired"]);
    }

    #[test]
    fn a_stale_or_missing_snapshot_is_rebuilt() {
        let dir = tempfile::tempdir().unwrap();
        let layout = layout(&dir);
        let mut campaign = created(&layout);
        let stale = fs::read(layout.snapshot_path()).unwrap();
        campaign
            .record(later(1), &Event::CampaignPaused { reason: "x".into() })
            .unwrap();
        let head = campaign.head();
        drop(campaign);

        // As if the process had died between the append and the snapshot.
        fs::write(layout.snapshot_path(), &stale).unwrap();
        drop(reopen(&layout));
        assert_eq!(read_anchor(&layout.snapshot_path()).unwrap(), head);

        fs::remove_file(layout.snapshot_path()).unwrap();
        drop(reopen(&layout));
        assert_eq!(read_anchor(&layout.snapshot_path()).unwrap(), head);
    }

    #[test]
    fn lost_records_are_refused_until_the_loss_is_accepted() {
        let dir = tempfile::tempdir().unwrap();
        let layout = layout(&dir);
        let mut campaign = created(&layout);
        campaign
            .record(later(1), &Event::CampaignPaused { reason: "x".into() })
            .unwrap();
        let lost = campaign.head().unwrap();
        drop(campaign);

        // The journal loses its last record's newline: by the torn-tail rule
        // alone this would pass as an interrupted append.
        let segment = last_segment(&layout);
        let bytes = fs::read(&segment).unwrap();
        fs::write(&segment, &bytes[..bytes.len() - 1]).unwrap();

        let error = Campaign::open(&layout, later(2), false, AnchorPolicy::Enforce).unwrap_err();
        assert!(
            matches!(
                error,
                CliError::Ledger(LedgerError::Regressed { known: 2, found: 1 })
            ),
            "{error:?}"
        );
        // The refusal changed nothing: the fragment is still there.
        assert_eq!(fs::read(&segment).unwrap().len(), bytes.len() - 1);

        let (campaign, notes) =
            Campaign::open(&layout, later(3), false, AnchorPolicy::AcceptLoss).unwrap();
        assert!(notes.repaired.is_some());
        assert_eq!(notes.rewound, Some((lost, 1)));
        // created, repaired, rewound; the pause is gone.
        assert_eq!(campaign.head().map(|head| head.seq), Some(3));
        assert_eq!(campaign.state().status, CampaignStatus::Active);
        drop(campaign);

        // Accepted once, normal afterwards.
        let (_, notes) = reopen(&layout);
        assert!(notes.rewound.is_none());
        let (_, notes) =
            Campaign::open(&layout, later(4), false, AnchorPolicy::AcceptLoss).unwrap();
        assert!(notes.rewound.is_none(), "there is nothing left to accept");
    }

    #[test]
    fn a_damaged_snapshot_is_an_error_not_a_guess() {
        let dir = tempfile::tempdir().unwrap();
        let layout = layout(&dir);
        drop(created(&layout));

        fs::write(layout.snapshot_path(), b"{ not json").unwrap();
        let error = Campaign::open(&layout, T0, false, AnchorPolicy::Enforce).unwrap_err();
        assert!(matches!(error, CliError::Snapshot { .. }), "{error:?}");

        fs::write(layout.snapshot_path(), br#"{"format": 2, "ledger": null}"#).unwrap();
        let error = Campaign::open(&layout, T0, false, AnchorPolicy::Enforce).unwrap_err();
        assert!(matches!(error, CliError::Snapshot { .. }), "{error:?}");
    }

    #[test]
    fn a_journal_from_a_newer_engine_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let layout = layout(&dir);
        drop(created(&layout));
        fs::remove_file(layout.snapshot_path()).unwrap();
        let (mut journal, _) =
            Journal::open(&layout.ledger_dir(), Options::default(), |_| Ok(())).unwrap();
        journal
            .append(
                "2026-12-10T00:00:00.000000Z",
                "future.event",
                &serde_json::json!({}),
            )
            .unwrap();
        drop(journal);

        let error = Campaign::open(&layout, T0, false, AnchorPolicy::Enforce).unwrap_err();
        assert!(
            matches!(error, CliError::Ledger(LedgerError::Replay { seq: 2, .. })),
            "{error:?}"
        );
    }

    fn paused(reason: &str) -> Event {
        Event::CampaignPaused {
            reason: reason.into(),
        }
    }

    /// What the journal amounts to when all of it is replayed.
    fn replayed(layout: &Layout) -> CampaignState {
        replay_read_only(layout, None).unwrap().0
    }

    /// Rewrites the snapshot's `resume` part or its state.
    fn edit_snapshot(layout: &Layout, edit: impl FnOnce(&mut serde_json::Value)) {
        let mut snapshot: serde_json::Value =
            serde_json::from_slice(&fs::read(layout.snapshot_path()).unwrap()).unwrap();
        edit(&mut snapshot);
        fs::write(
            layout.snapshot_path(),
            serde_json::to_vec_pretty(&snapshot).unwrap(),
        )
        .unwrap();
    }

    #[test]
    fn an_engine_goes_on_from_the_kept_state_and_reads_only_what_came_after() {
        let dir = tempfile::tempdir().unwrap();
        let layout = layout(&dir);
        let mut campaign = created(&layout);
        campaign.record(later(1), &paused("lunch")).unwrap();
        let head = campaign.head().unwrap();
        drop(campaign);

        let (mut campaign, notes) = reopen(&layout);
        assert_eq!(notes.resumed_from, Some(head.seq));
        assert_eq!(campaign.state(), &replayed(&layout));
        campaign
            .record(later(101), &Event::CampaignResumed {})
            .unwrap();
        let before_the_last = fs::read(layout.snapshot_path()).unwrap();
        campaign.record(later(102), &paused("dinner")).unwrap();
        drop(campaign);

        // As if the engine had died between the append and the snapshot:
        // the kept state is one record behind, and that record is replayed
        // on top of it.
        fs::write(layout.snapshot_path(), &before_the_last).unwrap();
        let (campaign, notes) =
            Campaign::open(&layout, later(200), false, AnchorPolicy::Enforce).unwrap();
        assert_eq!(notes.resumed_from, Some(head.seq + 1));
        assert_eq!(campaign.state(), &replayed(&layout));
        assert!(matches!(
            &campaign.state().status,
            CampaignStatus::Paused { reason, .. } if reason == "dinner"
        ));
        let head = campaign.head();
        drop(campaign);
        // The snapshot caught up, and is gone on from again.
        assert_eq!(read_anchor(&layout.snapshot_path()).unwrap(), head);
        assert_eq!(reopen(&layout).1.resumed_from, head.map(|head| head.seq));
    }

    #[test]
    fn a_kept_state_that_cannot_be_trusted_is_replaced_by_a_replay() {
        let dir = tempfile::tempdir().unwrap();
        let layout = layout(&dir);
        let mut campaign = created(&layout);
        campaign.record(later(1), &paused("lunch")).unwrap();
        let state = campaign.state().clone();
        let head = campaign.head();
        drop(campaign);
        let good = fs::read(layout.snapshot_path()).unwrap();

        type Edit = Box<dyn Fn(&mut serde_json::Value)>;
        let edits: [(&str, Edit); 6] = [
            (
                "a state edited by hand",
                Box::new(|snapshot| snapshot["state"]["totals"]["merged"] = 7.into()),
            ),
            (
                "a state of another version",
                Box::new(|snapshot| snapshot["resume"]["state_version"] = 0.into()),
            ),
            (
                "a state with a field this version does not know",
                Box::new(|snapshot| snapshot["state"]["mood"] = "fine".into()),
            ),
            (
                "a snapshot of a version that kept no state to go on from",
                Box::new(|snapshot| {
                    snapshot.as_object_mut().unwrap().remove("resume");
                }),
            ),
            (
                "a snapshot without its state",
                Box::new(|snapshot| {
                    snapshot.as_object_mut().unwrap().remove("state");
                }),
            ),
            (
                "a journal read in the future",
                Box::new(|snapshot| {
                    snapshot["resume"]["verified_at"] = later(1_000).to_rfc3339().into();
                }),
            ),
        ];
        for (what, edit) in edits {
            fs::write(layout.snapshot_path(), &good).unwrap();
            edit_snapshot(&layout, edit);
            let (campaign, notes) = reopen(&layout);
            assert_eq!(notes.resumed_from, None, "{what}");
            assert_eq!(campaign.state(), &state, "{what}");
            assert_eq!(campaign.head(), head, "{what}");
            drop(campaign);
            // The replay wrote a snapshot that can be gone on from.
            let (campaign, notes) = reopen(&layout);
            assert_eq!(notes.resumed_from, head.map(|head| head.seq), "{what}");
            assert_eq!(campaign.state(), &state, "{what}");
        }
    }

    #[test]
    fn a_kept_state_that_does_not_take_the_next_record_is_replaced_by_a_replay() {
        let dir = tempfile::tempdir().unwrap();
        let layout = layout(&dir);
        let mut campaign = created(&layout);
        let before = fs::read(layout.snapshot_path()).unwrap();
        let active = campaign.state().clone();
        campaign.record(later(1), &paused("lunch")).unwrap();
        let head = campaign.head().unwrap();
        let state = campaign.state().clone();
        drop(campaign);

        // A snapshot that is one record behind and says, with a seal that
        // fits, that the campaign was paused already: the record after it
        // pauses a paused campaign, which no state accepts.
        fs::write(layout.snapshot_path(), &before).unwrap();
        let anchor = read_anchor(&layout.snapshot_path()).unwrap();
        let mut wrong = active;
        wrong.status = state.status.clone();
        edit_snapshot(&layout, |snapshot| {
            snapshot["state"] = serde_json::to_value(&wrong).unwrap();
            snapshot["resume"]["seal"] = seal(anchor, &wrong).unwrap().into();
        });
        assert!(read_snapshot(&layout.snapshot_path()).unwrap().1.is_some());

        let (campaign, notes) = reopen(&layout);
        assert_eq!(notes.resumed_from, None);
        assert_eq!(campaign.state(), &state);
        assert_eq!(campaign.head(), Some(head));
    }

    #[test]
    fn the_whole_journal_is_read_again_once_a_day() {
        let dir = tempfile::tempdir().unwrap();
        let layout = layout(&dir);
        let mut campaign = created(&layout);
        campaign.record(later(1), &paused("lunch")).unwrap();
        let head = campaign.head().unwrap().seq;
        drop(campaign);
        let open = |at: Timestamp| {
            Campaign::open(&layout, at, false, AnchorPolicy::Enforce)
                .unwrap()
                .1
                .resumed_from
        };
        let day = FULL_REPLAY_EVERY.as_secs();

        // The journal was read whole when the campaign was created, at T0.
        assert_eq!(open(later(day - 1)), Some(head));
        assert_eq!(open(later(day)), None);
        // That reading counts from then on.
        assert_eq!(open(later(2 * day - 1)), Some(head));
        assert_eq!(open(later(2 * day)), None);

        assert!(read_recently(later(5), later(5)));
        assert!(!read_recently(later(6), later(5)));
    }

    #[test]
    fn accepting_a_loss_reads_the_whole_journal() {
        let dir = tempfile::tempdir().unwrap();
        let layout = layout(&dir);
        let mut campaign = created(&layout);
        campaign.record(later(1), &paused("lunch")).unwrap();
        drop(campaign);
        let (_, notes) =
            Campaign::open(&layout, later(100), false, AnchorPolicy::AcceptLoss).unwrap();
        assert_eq!(notes.resumed_from, None);
        assert_eq!(notes.rewound, None);
    }
}
