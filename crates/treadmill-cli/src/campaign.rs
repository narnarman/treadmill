//! A campaign on disk: the lock, the journal, the replayed state and the
//! snapshot, kept consistent with each other.
//!
//! The order of writes is the contract:
//!
//! 1. An event is tried on a copy of the state. If the state machine refuses
//!    it, nothing is written.
//! 2. The event is appended to the journal and synced. From here on it has
//!    happened.
//! 3. The snapshot `state.json` is replaced. It is a derived file for humans
//!    and tools, never the source of state. The one thing the engine reads
//!    back from it is the journal head it names, as proof that this record
//!    was acknowledged once (see [`Journal::open_anchored`]).
//!
//! A reader that wants a consistent view reads the snapshot first and the
//! journal second: the journal is then at least as new as the snapshot.

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use treadmill_core::{CampaignState, Event, Timestamp};
use treadmill_engine::ports::{Ledger, RecordError};
use treadmill_failpoint::failpoint;
use treadmill_ledger::{
    BoxError, Head, Journal, Options, Record, Repair, RunLock, ScanReport, write_atomic,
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

#[derive(Serialize)]
struct SnapshotOut<'a> {
    format: u32,
    written_at: Timestamp,
    ledger: Option<Head>,
    state: &'a CampaignState,
}

#[derive(Deserialize)]
struct SnapshotAnchor {
    format: u32,
    ledger: Option<Head>,
}

/// Reads the journal head named by the snapshot, if there is a snapshot.
pub(crate) fn read_anchor(path: &Path) -> Result<Option<Head>, CliError> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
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
    let snapshot: SnapshotAnchor =
        serde_json::from_slice(&bytes).map_err(|error| damaged(error.to_string()))?;
    if snapshot.format != SNAPSHOT_FORMAT {
        return Err(damaged(format!(
            "it has format {}, this version reads format {SNAPSHOT_FORMAT}",
            snapshot.format
        )));
    }
    Ok(snapshot.ledger)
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
) -> Result<
    (
        CampaignState,
        ScanReport,
        Option<treadmill_ledger::ChainHash>,
    ),
    CliError,
> {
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

        let anchor = read_anchor(&layout.snapshot_path())?;
        let ledger_dir = layout.ledger_dir();
        let mut state = CampaignState::new();
        let mut hash_at_anchor = None;
        let (journal, report) = match (anchor, policy) {
            (Some(anchor), AnchorPolicy::Enforce) => Journal::open_anchored(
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
            journal,
            _lock: lock,
        };
        let mut notes = OpenNotes::default();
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
        // step behind; a deleted snapshot is simply missing. Catch up.
        if !recorded && campaign.journal.head() != anchor {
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
    use treadmill_ledger::Error as LedgerError;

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
}
