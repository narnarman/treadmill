//! The append-only journal: segments, replay, repair and append.
//!
//! # Durability contract
//!
//! When [`Journal::append`] returns `Ok`, the record has been written and
//! `fdatasync` has succeeded. A crash can therefore lose at most the one
//! record whose append had not returned yet. That record may be left on disk
//! as an unterminated fragment at the very end of the last segment: a *torn
//! tail*. [`Journal::open`] cuts a torn tail off, keeps a copy of the removed
//! bytes, and reports the repair.
//!
//! # Torn tail or corruption
//!
//! Everything else that fails verification is corruption, and nothing is
//! repaired automatically. The rule is deliberately strict. Bytes after the
//! last valid line count as a torn tail only if
//!
//! * they are in the last segment,
//! * they contain no newline (an append writes one line, so a crash leaves at
//!   most one unterminated fragment), and
//! * they do not hold a complete record followed by more bytes (which a
//!   damaged newline would produce, and an interrupted append cannot).
//!
//! With this rule every single-byte change to an acknowledged record,
//! including its newline, is reported instead of silently dropped.

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::atomic::{create_private_dir, sync_dir};
use crate::error::{BoxError, Error};
use crate::hash::ChainHash;
use crate::record::{self, DecodeError, Fragment, Record};

const SEGMENT_PREFIX: &str = "journal-";
const SEGMENT_SUFFIX: &str = ".jsonl";
const SEQ_DIGITS: usize = 20;

/// Default size at which a new segment is started.
pub const DEFAULT_SEGMENT_MAX_BYTES: u64 = 16 * 1024 * 1024;

/// Position and hash of one record; usually the last record of a journal.
///
/// A head that was seen once can be kept outside the journal, in a snapshot
/// or a mirror, and handed back later as an *anchor*: proof that this record
/// was acknowledged. See [`Journal::open_anchored`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Head {
    /// Its sequence number.
    pub seq: u64,
    /// Its hash.
    pub hash: ChainHash,
}

/// Whether appends wait for the data to reach stable storage.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Durability {
    /// `fdatasync` after every append and directory sync after every segment
    /// creation. The only safe choice for a real campaign.
    #[default]
    Sync,
    /// Leave flushing to the operating system. For tests and throwaway runs
    /// only: a power loss can drop acknowledged records.
    NoSync,
}

/// How a journal is written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Options {
    /// A new segment starts when the current one would grow beyond this.
    /// A record is never split, so a segment can exceed the limit by less
    /// than one record.
    pub segment_max_bytes: u64,
    /// See [`Durability`].
    pub durability: Durability,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            segment_max_bytes: DEFAULT_SEGMENT_MAX_BYTES,
            durability: Durability::Sync,
        }
    }
}

/// An unterminated fragment found at the end of the last segment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TornTail {
    /// The segment that ends with the fragment.
    pub segment: PathBuf,
    /// Where the fragment starts.
    pub offset: u64,
    /// How long it is.
    pub bytes: u64,
}

/// Result of reading a journal without changing it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScanReport {
    /// Number of valid records.
    pub records: u64,
    /// The last valid record, if any.
    pub head: Option<Head>,
    /// Number of segment files.
    pub segments: usize,
    /// A torn tail that [`Journal::open`] would cut off.
    pub torn_tail: Option<TornTail>,
}

/// A torn tail that was cut off while opening.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Repair {
    /// The segment that was truncated.
    pub segment: PathBuf,
    /// The new length of the segment.
    pub offset: u64,
    /// How many bytes were removed.
    pub dropped_bytes: u64,
    /// Where the removed bytes were saved.
    pub backup: PathBuf,
}

/// Result of opening a journal for writing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenReport {
    /// Number of valid records.
    pub records: u64,
    /// The last valid record, if any.
    pub head: Option<Head>,
    /// Number of segment files.
    pub segments: usize,
    /// The repair that was made, if one was needed.
    pub repaired: Option<Repair>,
}

/// An append-only journal open for writing.
///
/// There must be only one writer per directory. The journal does not enforce
/// this itself; hold a [`RunLock`](crate::RunLock) for the directory's owner.
#[derive(Debug)]
pub struct Journal {
    dir: PathBuf,
    options: Options,
    head: Option<Head>,
    segment: Option<Segment>,
    poisoned: bool,
}

#[derive(Debug)]
struct Segment {
    file: File,
    len: u64,
}

fn segment_name(first_seq: u64) -> String {
    format!("{SEGMENT_PREFIX}{first_seq:0SEQ_DIGITS$}{SEGMENT_SUFFIX}")
}

/// Lists the segment files of `dir`, ordered by their first sequence number.
fn list_segments(dir: &Path) -> Result<Vec<(u64, PathBuf)>, Error> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(Error::io(format!("cannot list {}", dir.display()))(error)),
    };
    let mut segments = Vec::new();
    for entry in entries {
        let entry = entry.map_err(Error::io(format!("cannot list {}", dir.display())))?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let Some(digits) = name
            .strip_prefix(SEGMENT_PREFIX)
            .and_then(|rest| rest.strip_suffix(SEGMENT_SUFFIX))
        else {
            continue;
        };
        let first_seq = (digits.len() == SEQ_DIGITS && digits.bytes().all(|b| b.is_ascii_digit()))
            .then(|| digits.parse::<u64>().ok())
            .flatten()
            .ok_or_else(|| Error::Corrupt {
                path: entry.path(),
                offset: 0,
                reason: "the segment file name is malformed".to_owned(),
            })?;
        segments.push((first_seq, entry.path()));
    }
    segments.sort_unstable();
    Ok(segments)
}

/// Reads and verifies every record, calling `visit` for each in order.
fn scan_segments(
    segments: &[(u64, PathBuf)],
    anchor: Option<Head>,
    mut visit: impl FnMut(&Record) -> Result<(), BoxError>,
) -> Result<ScanReport, Error> {
    scan_from(segments, 0, anchor, |record| visit(record))
}

/// Reads the journal from the segment that holds `anchor` and calls
/// `visit` for the records after it. The segments before that one are not
/// read: the caller vouches for the journal up to the anchor.
///
/// When no segment can hold the anchor, the whole journal is read, which
/// ends in the error that says what is missing.
fn scan_after(
    segments: &[(u64, PathBuf)],
    anchor: Head,
    mut visit: impl FnMut(&Record) -> Result<(), BoxError>,
) -> Result<ScanReport, Error> {
    let start = segments
        .iter()
        .rposition(|(first_seq, _)| *first_seq <= anchor.seq)
        .unwrap_or(0);
    scan_from(segments, start, Some(anchor), |record| {
        if record.seq > anchor.seq {
            visit(record)
        } else {
            Ok(())
        }
    })
}

/// Reads the segments from `segments[start]` on. With `start` zero this
/// is the whole journal and the first record must be the first of the
/// chain. Otherwise the first record read must be the one its segment is
/// named for, and what it links to is not checked: the record before it
/// is in a segment that is not read.
fn scan_from(
    segments: &[(u64, PathBuf)],
    start: usize,
    anchor: Option<Head>,
    mut visit: impl FnMut(&Record) -> Result<(), BoxError>,
) -> Result<ScanReport, Error> {
    let mut head: Option<Head> = None;
    let mut torn_tail = None;
    // What the first record read must be, and whether it has a record
    // before it that this scan does not see.
    let (first_expected, mut unseen_before) = match segments.get(start) {
        Some((first_seq, _)) if start > 0 => (*first_seq, true),
        _ => (1, false),
    };

    for (index, (first_seq, path)) in segments.iter().enumerate().skip(start) {
        let is_last = index + 1 == segments.len();
        let corrupt = |offset: usize, reason: String| Error::Corrupt {
            path: path.clone(),
            offset: offset as u64,
            reason,
        };

        let expected_seq = head.map_or(first_expected, |head| head.seq + 1);
        if *first_seq != expected_seq {
            return Err(corrupt(
                0,
                format!(
                    "the segment is named for record {first_seq}, but record {expected_seq} comes next"
                ),
            ));
        }
        let bytes = fs::read(path).map_err(Error::io(format!("cannot read {}", path.display())))?;
        if bytes.is_empty() && !is_last {
            return Err(corrupt(
                0,
                "an empty segment is followed by another segment".to_owned(),
            ));
        }

        let mut pos = 0;
        while pos < bytes.len() {
            let rest = &bytes[pos..];
            let Some(line_len) = rest.iter().position(|byte| *byte == b'\n') else {
                // No newline until the end of the file: an unterminated fragment.
                if !is_last {
                    return Err(corrupt(
                        pos,
                        "the segment ends in the middle of a record".to_owned(),
                    ));
                }
                if record::classify_fragment(rest) == Fragment::CompleteWithTrailingBytes {
                    return Err(corrupt(
                        pos,
                        "a complete record is followed by bytes that are not a newline".to_owned(),
                    ));
                }
                torn_tail = Some(TornTail {
                    segment: path.clone(),
                    offset: pos as u64,
                    bytes: rest.len() as u64,
                });
                break;
            };

            let record = match record::decode(&rest[..line_len]) {
                Ok(record) => record,
                Err(DecodeError::UnsupportedVersion(version)) => {
                    return Err(Error::UnsupportedVersion {
                        path: path.clone(),
                        offset: pos as u64,
                        version,
                    });
                }
                Err(error) => return Err(corrupt(pos, error.to_string())),
            };
            let expected_seq = head.map_or(first_expected, |head| head.seq + 1);
            let expected_prev = match head {
                Some(head) => Some(head.hash),
                None if unseen_before => None,
                None => Some(ChainHash::GENESIS),
            };
            unseen_before = false;
            if record.seq != expected_seq {
                return Err(corrupt(
                    pos,
                    format!(
                        "record {} appears where record {expected_seq} belongs",
                        record.seq
                    ),
                ));
            }
            if expected_prev.is_some_and(|expected| record.prev != expected) {
                return Err(corrupt(
                    pos,
                    format!(
                        "record {} does not link to the record before it",
                        record.seq
                    ),
                ));
            }
            if let Some(anchor) = anchor
                && record.seq == anchor.seq
                && record.hash != anchor.hash
            {
                return Err(Error::Diverged { seq: record.seq });
            }
            visit(&record).map_err(|source| Error::Replay {
                seq: record.seq,
                source,
            })?;
            head = Some(Head {
                seq: record.seq,
                hash: record.hash,
            });
            pos += line_len + 1;
        }
    }

    if let Some(anchor) = anchor {
        // With nothing read, the journal ends before the first record
        // this scan looked for.
        let found = head.map_or(first_expected - 1, |head| head.seq);
        if found < anchor.seq {
            return Err(Error::Regressed {
                known: anchor.seq,
                found,
            });
        }
    }

    Ok(ScanReport {
        // Sequence numbers start at one and have no gaps.
        records: head.map_or(0, |head| head.seq),
        head,
        segments: segments.len(),
        torn_tail,
    })
}

/// Reads and verifies the journal in `dir` without changing anything.
///
/// `visit` is called once per valid record, in order. A missing or empty
/// directory is an empty journal. A torn tail is reported, not repaired.
///
/// # Errors
///
/// Returns [`Error::Corrupt`] or [`Error::UnsupportedVersion`] when the
/// journal cannot be trusted, [`Error::Replay`] when `visit` fails, and
/// [`Error::Io`] when a file cannot be read.
pub fn scan(
    dir: &Path,
    visit: impl FnMut(&Record) -> Result<(), BoxError>,
) -> Result<ScanReport, Error> {
    scan_segments(&list_segments(dir)?, None, visit)
}

/// Like [`scan`], and also checks that the journal still contains `anchor`,
/// a record known to have been acknowledged.
///
/// # Errors
///
/// The same as [`scan`], plus [`Error::Regressed`] when the journal ends
/// before the anchor and [`Error::Diverged`] when it holds a different
/// record at the anchor's position.
pub fn scan_anchored(
    dir: &Path,
    anchor: Head,
    visit: impl FnMut(&Record) -> Result<(), BoxError>,
) -> Result<ScanReport, Error> {
    scan_segments(&list_segments(dir)?, Some(anchor), visit)
}

/// Verifies the journal in `dir` without replaying it into anything.
///
/// # Errors
///
/// The same as [`scan`], without [`Error::Replay`].
pub fn verify(dir: &Path) -> Result<ScanReport, Error> {
    scan(dir, |_| Ok(()))
}

/// One segment file of a journal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SegmentFile {
    /// The sequence number of the first record the file holds, or will
    /// hold. The file is named for it.
    pub first_seq: u64,
    /// Where the file is.
    pub path: PathBuf,
    /// Its length in bytes.
    pub len: u64,
}

/// A record that was looked up by its sequence number.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Found {
    /// The record's position and hash.
    pub head: Head,
    /// The first sequence number of the segment file that holds it.
    pub first_seq: u64,
    /// That file.
    pub segment: PathBuf,
    /// Where the record ends in the file: the offset of the byte after its
    /// newline, which is where the next record begins.
    pub end: u64,
}

/// The name of the segment file whose first record has the sequence number
/// `first_seq`.
#[must_use]
pub fn segment_file_name(first_seq: u64) -> String {
    segment_name(first_seq)
}

/// The sequence number a segment file is named for, or `None` when `name`
/// is not the name of a segment file.
#[must_use]
pub fn segment_first_seq(name: &str) -> Option<u64> {
    let digits = name
        .strip_prefix(SEGMENT_PREFIX)?
        .strip_suffix(SEGMENT_SUFFIX)?;
    (digits.len() == SEQ_DIGITS && digits.bytes().all(|byte| byte.is_ascii_digit()))
        .then(|| digits.parse().ok())
        .flatten()
}

/// The segment files of the journal in `dir`, ordered by their first
/// sequence number. A missing directory has none.
///
/// This is for copying a journal somewhere else. Nothing is verified;
/// [`verify`] does that.
///
/// # Errors
///
/// Returns [`Error::Io`] when the directory or a file cannot be looked at,
/// and [`Error::Corrupt`] for a file whose name is almost that of a segment.
pub fn segment_files(dir: &Path) -> Result<Vec<SegmentFile>, Error> {
    list_segments(dir)?
        .into_iter()
        .map(|(first_seq, path)| {
            let len = fs::metadata(&path)
                .map_err(Error::io(format!("cannot look at {}", path.display())))?
                .len();
            Ok(SegmentFile {
                first_seq,
                path,
                len,
            })
        })
        .collect()
}

/// Looks up the record with the sequence number `seq` in the journal in
/// `dir`. `None` when the journal has no such record.
///
/// Only the segment that holds the record is read, and only that record is
/// decoded. The chain as a whole is not verified here: this answers "is my
/// record number `seq` the one somebody else has", after [`Journal::open`]
/// or [`verify`] has answered "is my journal sound".
///
/// # Errors
///
/// Returns [`Error::Io`] when a file cannot be read and [`Error::Corrupt`]
/// when the record found at that place is not record `seq`.
pub fn find_record(dir: &Path, seq: u64) -> Result<Option<Found>, Error> {
    let segments = list_segments(dir)?;
    let Some((first_seq, path)) = segments.iter().rev().find(|(first, _)| *first <= seq) else {
        return Ok(None);
    };
    let bytes = fs::read(path).map_err(Error::io(format!("cannot read {}", path.display())))?;
    // Record `first_seq + n` is line `n`: sequence numbers have no gaps.
    let mut pos = 0;
    for number in *first_seq..=seq {
        let Some(line_len) = bytes[pos..].iter().position(|byte| *byte == b'\n') else {
            return Ok(None);
        };
        if number == seq {
            let corrupt = |reason: String| Error::Corrupt {
                path: path.clone(),
                offset: pos as u64,
                reason,
            };
            let record = record::decode(&bytes[pos..pos + line_len])
                .map_err(|error| corrupt(error.to_string()))?;
            if record.seq != seq {
                return Err(corrupt(format!(
                    "record {} appears where record {seq} belongs",
                    record.seq
                )));
            }
            return Ok(Some(Found {
                head: Head {
                    seq,
                    hash: record.hash,
                },
                first_seq: *first_seq,
                segment: path.clone(),
                end: (pos + line_len + 1) as u64,
            }));
        }
        pos += line_len + 1;
    }
    Ok(None)
}

/// The last complete record in `bytes`, the content of a segment file or of
/// the beginning of one. `None` when the bytes do not end in a record that
/// can be decoded; bytes after the last newline are not looked at.
#[must_use]
pub fn last_record_in(bytes: &[u8]) -> Option<Head> {
    let end = bytes.iter().rposition(|byte| *byte == b'\n')?;
    let start = bytes[..end]
        .iter()
        .rposition(|byte| *byte == b'\n')
        .map_or(0, |newline| newline + 1);
    let record = record::decode(&bytes[start..end]).ok()?;
    Some(Head {
        seq: record.seq,
        hash: record.hash,
    })
}

impl Journal {
    /// Opens the journal in `dir` for appending, creating the directory if
    /// needed.
    ///
    /// The whole journal is verified first and `visit` is called once per
    /// record, in order, so the caller can rebuild its state in the same
    /// pass. A torn tail is cut off; the removed bytes are saved next to the
    /// segment as `torn-<sequence>.bin`.
    ///
    /// # Errors
    ///
    /// The same as [`scan`], plus [`Error::Io`] when the repair or the open
    /// for append fails. A corrupt journal is left untouched.
    pub fn open(
        dir: &Path,
        options: Options,
        visit: impl FnMut(&Record) -> Result<(), BoxError>,
    ) -> Result<(Self, OpenReport), Error> {
        Self::open_inner(dir, options, None, false, visit)
    }

    /// Like [`open`](Self::open), and also checks that the journal still
    /// contains `anchor`, a record known to have been acknowledged.
    ///
    /// The torn-tail rule alone cannot tell an interrupted append from a
    /// journal that lost exactly its end, for example its final newline: both
    /// look like one unterminated fragment. The anchor closes that gap. A
    /// caller that stores the head after every append and passes it back
    /// here is told when an acknowledged record has gone missing, and the
    /// check runs before any repair, so nothing is cut off a journal that
    /// fails it.
    ///
    /// # Errors
    ///
    /// The same as [`open`](Self::open), plus [`Error::Regressed`] and
    /// [`Error::Diverged`].
    pub fn open_anchored(
        dir: &Path,
        options: Options,
        anchor: Head,
        visit: impl FnMut(&Record) -> Result<(), BoxError>,
    ) -> Result<(Self, OpenReport), Error> {
        Self::open_inner(dir, options, Some(anchor), false, visit)
    }

    /// Like [`open_anchored`](Self::open_anchored), for a caller that
    /// already knows the journal up to `anchor`: it has kept what the
    /// records up to there amount to, and wants only those after it.
    ///
    /// Only the segment that holds the anchor and the segments after it
    /// are read and verified, and `visit` is called for the records after
    /// the anchor. That the anchor is where it was, with the hash it had,
    /// is checked as in `open_anchored`. Damage in an earlier segment is
    /// not seen by this call; [`verify`] and [`open`](Self::open) see it.
    ///
    /// # Errors
    ///
    /// The same as [`open_anchored`](Self::open_anchored), for what is
    /// read.
    pub fn open_after(
        dir: &Path,
        options: Options,
        anchor: Head,
        visit: impl FnMut(&Record) -> Result<(), BoxError>,
    ) -> Result<(Self, OpenReport), Error> {
        Self::open_inner(dir, options, Some(anchor), true, visit)
    }

    fn open_inner(
        dir: &Path,
        options: Options,
        anchor: Option<Head>,
        after_anchor: bool,
        visit: impl FnMut(&Record) -> Result<(), BoxError>,
    ) -> Result<(Self, OpenReport), Error> {
        create_private_dir(dir).map_err(Error::io(format!("cannot create {}", dir.display())))?;
        let segments = list_segments(dir)?;
        let scanned = match anchor {
            Some(anchor) if after_anchor => scan_after(&segments, anchor, visit)?,
            _ => scan_segments(&segments, anchor, visit)?,
        };

        let repaired = match &scanned.torn_tail {
            Some(tail) => Some(repair(dir, tail, scanned.head, options.durability)?),
            None => None,
        };

        let segment = match segments.last() {
            Some((_, path)) => {
                let file = OpenOptions::new()
                    .append(true)
                    .open(path)
                    .map_err(Error::io(format!("cannot open {}", path.display())))?;
                let len = file
                    .metadata()
                    .map_err(Error::io(format!("cannot stat {}", path.display())))?
                    .len();
                Some(Segment { file, len })
            }
            None => None,
        };

        let journal = Self {
            dir: dir.to_owned(),
            options,
            head: scanned.head,
            segment,
            poisoned: false,
        };
        let report = OpenReport {
            records: scanned.records,
            head: scanned.head,
            segments: scanned.segments,
            repaired,
        };
        Ok((journal, report))
    }

    /// The last record, or `None` for an empty journal.
    #[must_use]
    pub const fn head(&self) -> Option<Head> {
        self.head
    }

    /// The directory holding the segments.
    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Appends one record and makes it durable.
    ///
    /// `ts` is stored as given; the journal has no clock. `kind` must match
    /// `[a-z0-9.-]{1,64}`, `ts` must be non-empty text without control
    /// characters, and `data` must be a JSON object.
    ///
    /// # Errors
    ///
    /// Returns a validation error without touching the file when the
    /// arguments are unacceptable. Returns [`Error::Io`] when writing or
    /// syncing fails; the journal is then poisoned and every later append
    /// returns [`Error::Poisoned`], because the file may end in a partial
    /// record that only [`Journal::open`] can repair.
    pub fn append(&mut self, ts: &str, kind: &str, data: &Value) -> Result<Record, Error> {
        if self.poisoned {
            return Err(Error::Poisoned);
        }
        record::validate(ts, kind, data)?;
        let seq = self.head.map_or(1, |head| head.seq + 1);
        let prev = self.head.map_or(ChainHash::GENESIS, |head| head.hash);
        let (line, hash) = record::encode(seq, ts, &prev, kind, data)?;

        let result = self.write_line(seq, &line);
        if result.is_err() {
            self.poisoned = true;
        }
        result?;

        self.head = Some(Head { seq, hash });
        Ok(Record {
            seq,
            ts: ts.to_owned(),
            prev,
            kind: kind.to_owned(),
            data: data.clone(),
            hash,
        })
    }

    fn write_line(&mut self, seq: u64, line: &[u8]) -> Result<(), Error> {
        let line_len = line.len() as u64;
        let limit = self.options.segment_max_bytes;
        let segment = match &mut self.segment {
            // An empty segment is always used: it is named for this record.
            Some(segment) if segment.len == 0 || segment.len.saturating_add(line_len) <= limit => {
                segment
            }
            slot => {
                let path = self.dir.join(segment_name(seq));
                let file = OpenOptions::new()
                    .append(true)
                    .create_new(true)
                    .open(&path)
                    .map_err(Error::io(format!("cannot create {}", path.display())))?;
                if self.options.durability == Durability::Sync {
                    sync_dir(&self.dir)
                        .map_err(Error::io(format!("cannot sync {}", self.dir.display())))?;
                }
                slot.insert(Segment { file, len: 0 })
            }
        };

        // One write call per record: a crash leaves at most one partial line.
        segment
            .file
            .write_all(line)
            .map_err(Error::io("cannot append to the journal"))?;
        if self.options.durability == Durability::Sync {
            segment
                .file
                .sync_data()
                .map_err(Error::io("cannot sync the journal"))?;
        }
        segment.len += line_len;
        Ok(())
    }
}

/// Saves the torn tail to a backup file and truncates the segment.
fn repair(
    dir: &Path,
    tail: &TornTail,
    head: Option<Head>,
    durability: Durability,
) -> Result<Repair, Error> {
    let bytes = fs::read(&tail.segment)
        .map_err(Error::io(format!("cannot read {}", tail.segment.display())))?;
    let start = usize::try_from(tail.offset)
        .unwrap_or(usize::MAX)
        .min(bytes.len());
    let fragment = &bytes[start..];

    // Name the backup after the record the fragment would have been.
    let lost_seq = head.map_or(1, |head| head.seq + 1);
    let mut attempt = 0_u32;
    let (backup, mut backup_file) = loop {
        let name = if attempt == 0 {
            format!("torn-{lost_seq:0SEQ_DIGITS$}.bin")
        } else {
            format!("torn-{lost_seq:0SEQ_DIGITS$}.{attempt}.bin")
        };
        let path = dir.join(name);
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(file) => break (path, file),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => attempt += 1,
            Err(error) => {
                return Err(Error::io(format!("cannot create {}", path.display()))(
                    error,
                ));
            }
        }
    };
    backup_file
        .write_all(fragment)
        .and_then(|()| backup_file.sync_all())
        .map_err(Error::io(format!("cannot write {}", backup.display())))?;

    let segment = OpenOptions::new()
        .write(true)
        .open(&tail.segment)
        .map_err(Error::io(format!("cannot open {}", tail.segment.display())))?;
    segment
        .set_len(tail.offset)
        .and_then(|()| segment.sync_all())
        .map_err(Error::io(format!(
            "cannot truncate {}",
            tail.segment.display()
        )))?;
    if durability == Durability::Sync {
        sync_dir(dir).map_err(Error::io(format!("cannot sync {}", dir.display())))?;
    }

    Ok(Repair {
        segment: tail.segment.clone(),
        offset: tail.offset,
        dropped_bytes: fragment.len() as u64,
        backup,
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const FAST: Options = Options {
        segment_max_bytes: DEFAULT_SEGMENT_MAX_BYTES,
        durability: Durability::NoSync,
    };

    #[test]
    fn a_record_is_found_by_its_number_without_reading_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        // Small segments: a few records each.
        let options = Options {
            segment_max_bytes: 400,
            durability: Durability::NoSync,
        };
        let (mut journal, _) = Journal::open(dir.path(), options, |_| Ok(())).unwrap();
        let mut heads = Vec::new();
        for n in 0..12 {
            let record = journal
                .append(
                    "2026-12-11T00:00:00.000000Z",
                    "test.event",
                    &json!({"n": n}),
                )
                .unwrap();
            heads.push(Head {
                seq: record.seq,
                hash: record.hash,
            });
        }
        drop(journal);

        let files = segment_files(dir.path()).unwrap();
        assert!(files.len() > 2, "{files:?}");
        assert_eq!(files[0].first_seq, 1);
        for file in &files {
            let name = file.path.file_name().unwrap().to_str().unwrap();
            assert_eq!(name, segment_file_name(file.first_seq));
            assert_eq!(segment_first_seq(name), Some(file.first_seq));
            assert_eq!(file.len, fs::metadata(&file.path).unwrap().len());
        }

        assert_eq!(find_record(dir.path(), 0).unwrap(), None);
        assert_eq!(find_record(dir.path(), 13).unwrap(), None);
        for head in &heads {
            let found = find_record(dir.path(), head.seq).unwrap().unwrap();
            assert_eq!(found.head, *head);
            // It is in the last file that starts at or before it, and it
            // ends where the bytes up to there end in that very record.
            let file = files
                .iter()
                .rev()
                .find(|file| file.first_seq <= head.seq)
                .unwrap();
            assert_eq!(
                (found.first_seq, &found.segment),
                (file.first_seq, &file.path)
            );
            let bytes = fs::read(&file.path).unwrap();
            let end = usize::try_from(found.end).unwrap();
            assert_eq!(last_record_in(&bytes[..end]), Some(*head));
        }

        // The last record of a file, with and without a torn fragment
        // behind it.
        let last = files.last().unwrap();
        let mut bytes = fs::read(&last.path).unwrap();
        assert_eq!(last_record_in(&bytes), Some(heads[11]));
        bytes.extend_from_slice(b"{\"half a rec");
        assert_eq!(last_record_in(&bytes), Some(heads[11]));
        assert_eq!(last_record_in(b""), None);
        assert_eq!(last_record_in(b"no newline"), None);
        assert_eq!(last_record_in(b"not a record\n"), None);

        // A record that is not the one its place says is damage.
        let second = &files[1];
        let first_bytes = fs::read(&files[0].path).unwrap();
        fs::write(&second.path, &first_bytes).unwrap();
        assert!(matches!(
            find_record(dir.path(), second.first_seq),
            Err(Error::Corrupt { .. })
        ));
    }

    #[test]
    fn names_that_are_not_a_segments_are_not_read_as_one() {
        assert_eq!(
            segment_first_seq("journal-00000000000000000042.jsonl"),
            Some(42)
        );
        for bad in [
            "journal-42.jsonl",
            "journal-0000000000000000004x.jsonl",
            "journal-00000000000000000042.json",
            "torn-00000000000000000042.bin",
            "state.json",
            "",
        ] {
            assert_eq!(segment_first_seq(bad), None, "{bad:?}");
        }
        let missing = tempfile::tempdir().unwrap();
        assert_eq!(segment_files(&missing.path().join("nowhere")).unwrap(), []);
    }

    fn collect(dir: &Path, options: Options) -> (Journal, OpenReport, Vec<Record>) {
        let mut records = Vec::new();
        let (journal, report) = Journal::open(dir, options, |record| {
            records.push(record.clone());
            Ok(())
        })
        .unwrap();
        (journal, report, records)
    }

    fn fill(journal: &mut Journal, count: u64) -> Vec<Record> {
        (0..count)
            .map(|n| {
                journal
                    .append(
                        "2026-12-10T00:00:00.000000Z",
                        "test.event",
                        &json!({"n": n}),
                    )
                    .unwrap()
            })
            .collect()
    }

    fn last_segment(dir: &Path) -> PathBuf {
        list_segments(dir).unwrap().pop().unwrap().1
    }

    #[test]
    fn an_empty_directory_is_an_empty_journal() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("not-there");
        assert_eq!(
            verify(&missing).unwrap(),
            ScanReport {
                records: 0,
                head: None,
                segments: 0,
                torn_tail: None,
            }
        );
        let (journal, report, records) = collect(&missing, FAST);
        assert!(missing.is_dir(), "open creates the directory");
        assert_eq!(journal.head(), None);
        assert_eq!(report.records, 0);
        assert!(records.is_empty());
    }

    #[test]
    fn records_come_back_in_order_with_a_linked_chain() {
        let dir = tempfile::tempdir().unwrap();
        let (mut journal, _, _) = collect(dir.path(), Options::default());
        let written = fill(&mut journal, 5);
        assert_eq!(written[0].seq, 1);
        assert_eq!(written[0].prev, ChainHash::GENESIS);
        for pair in written.windows(2) {
            assert_eq!(pair[1].seq, pair[0].seq + 1);
            assert_eq!(pair[1].prev, pair[0].hash);
        }
        drop(journal);

        let (journal, report, read) = collect(dir.path(), Options::default());
        assert_eq!(read, written);
        assert_eq!(report.records, 5);
        assert_eq!(report.repaired, None);
        assert_eq!(
            journal.head(),
            Some(Head {
                seq: 5,
                hash: written[4].hash
            })
        );
    }

    #[test]
    fn appending_continues_after_reopening() {
        let dir = tempfile::tempdir().unwrap();
        let (mut journal, _, _) = collect(dir.path(), FAST);
        let mut written = fill(&mut journal, 3);
        drop(journal);
        let (mut journal, _, _) = collect(dir.path(), FAST);
        written.extend(fill(&mut journal, 3));
        drop(journal);
        let (_, report, read) = collect(dir.path(), FAST);
        assert_eq!(read, written);
        assert_eq!(report.head.unwrap().seq, 6);
    }

    #[test]
    fn segments_rotate_and_are_named_for_their_first_record() {
        let dir = tempfile::tempdir().unwrap();
        let options = Options {
            segment_max_bytes: 400,
            durability: Durability::NoSync,
        };
        let (mut journal, _, _) = collect(dir.path(), options);
        let written = fill(&mut journal, 20);
        drop(journal);

        let segments = list_segments(dir.path()).unwrap();
        assert!(segments.len() > 3, "expected several segments");
        assert_eq!(segments[0].0, 1);
        let mut expected_first = 1;
        for (first_seq, path) in &segments {
            assert_eq!(*first_seq, expected_first);
            assert_eq!(
                path.file_name().unwrap().to_str().unwrap(),
                format!("journal-{first_seq:020}.jsonl")
            );
            let text = fs::read_to_string(path).unwrap();
            assert!(text.len() as u64 <= 400 || text.lines().count() == 1);
            expected_first += text.lines().count() as u64;
        }
        let (_, report, read) = collect(dir.path(), options);
        assert_eq!(read, written);
        assert_eq!(report.segments, segments.len());
    }

    #[test]
    fn a_partial_last_line_is_cut_off_and_kept_as_a_backup() {
        let dir = tempfile::tempdir().unwrap();
        let (mut journal, _, _) = collect(dir.path(), FAST);
        let written = fill(&mut journal, 3);
        drop(journal);

        let segment = last_segment(dir.path());
        let intact = fs::read(&segment).unwrap();
        let mut damaged = intact.clone();
        damaged.extend_from_slice(b"{\"hash\":\"0123");
        fs::write(&segment, &damaged).unwrap();

        // Read-only access reports the tail and leaves it alone.
        let scanned = verify(dir.path()).unwrap();
        assert_eq!(scanned.records, 3);
        assert_eq!(
            scanned.torn_tail,
            Some(TornTail {
                segment: segment.clone(),
                offset: intact.len() as u64,
                bytes: 13,
            })
        );
        assert_eq!(fs::read(&segment).unwrap(), damaged);

        let (mut journal, report, read) = collect(dir.path(), FAST);
        assert_eq!(read, written);
        let repair = report.repaired.unwrap();
        assert_eq!(repair.dropped_bytes, 13);
        assert_eq!(repair.offset, intact.len() as u64);
        assert_eq!(
            repair.backup.file_name().unwrap().to_str().unwrap(),
            "torn-00000000000000000004.bin"
        );
        assert_eq!(fs::read(&repair.backup).unwrap(), b"{\"hash\":\"0123");
        assert_eq!(fs::read(&segment).unwrap(), intact);

        // The journal is usable again and the new record takes the lost number.
        let next = fill(&mut journal, 1);
        assert_eq!(next[0].seq, 4);
        drop(journal);
        assert_eq!(verify(dir.path()).unwrap().torn_tail, None);
    }

    #[test]
    fn a_complete_record_without_its_newline_was_never_acknowledged() {
        let dir = tempfile::tempdir().unwrap();
        let (mut journal, _, _) = collect(dir.path(), FAST);
        let written = fill(&mut journal, 3);
        drop(journal);

        let segment = last_segment(dir.path());
        let mut bytes = fs::read(&segment).unwrap();
        bytes.pop();
        fs::write(&segment, &bytes).unwrap();

        let (_, report, read) = collect(dir.path(), FAST);
        assert_eq!(read, written[..2]);
        assert!(report.repaired.is_some());
    }

    #[test]
    fn zero_filled_tails_are_torn_tails() {
        let dir = tempfile::tempdir().unwrap();
        let (mut journal, _, _) = collect(dir.path(), FAST);
        let written = fill(&mut journal, 2);
        drop(journal);
        let segment = last_segment(dir.path());
        let mut bytes = fs::read(&segment).unwrap();
        bytes.extend_from_slice(&[0; 4096]);
        fs::write(&segment, bytes).unwrap();
        let (_, report, read) = collect(dir.path(), FAST);
        assert_eq!(read, written);
        assert_eq!(report.repaired.unwrap().dropped_bytes, 4096);
    }

    #[test]
    fn a_journal_whose_only_record_was_torn_starts_over() {
        let dir = tempfile::tempdir().unwrap();
        let (mut journal, _, _) = collect(dir.path(), FAST);
        fill(&mut journal, 1);
        drop(journal);
        let segment = last_segment(dir.path());
        let bytes = fs::read(&segment).unwrap();
        fs::write(&segment, &bytes[..40]).unwrap();

        let (mut journal, report, read) = collect(dir.path(), FAST);
        assert!(read.is_empty());
        assert_eq!(report.repaired.unwrap().offset, 0);
        // The emptied segment is reused; no second file for record 1 appears.
        let again = fill(&mut journal, 2);
        assert_eq!(again[0].seq, 1);
        assert_eq!(list_segments(dir.path()).unwrap().len(), 1);
    }

    #[test]
    fn repeated_repairs_keep_every_backup() {
        let dir = tempfile::tempdir().unwrap();
        let (mut journal, _, _) = collect(dir.path(), FAST);
        fill(&mut journal, 1);
        drop(journal);
        let segment = last_segment(dir.path());
        for round in 0..3 {
            let mut bytes = fs::read(&segment).unwrap();
            bytes.extend_from_slice(format!("debris {round}").as_bytes());
            fs::write(&segment, bytes).unwrap();
            let (_, report, _) = collect(dir.path(), FAST);
            let backup = report.repaired.unwrap().backup;
            assert_eq!(
                fs::read(backup).unwrap(),
                format!("debris {round}").as_bytes()
            );
        }
        let backups = fs::read_dir(dir.path())
            .unwrap()
            .filter(|entry| {
                let name = entry.as_ref().unwrap().file_name();
                name.to_str().unwrap().starts_with("torn-")
            })
            .count();
        assert_eq!(backups, 3);
    }

    /// Asserts that both read-only and read-write access refuse the journal
    /// and that refusing leaves every file as it was.
    fn assert_corrupt(dir: &Path) {
        let snapshot = |dir: &Path| -> Vec<(PathBuf, Vec<u8>)> {
            let mut files: Vec<_> = fs::read_dir(dir)
                .unwrap()
                .map(|entry| {
                    let path = entry.unwrap().path();
                    let bytes = fs::read(&path).unwrap();
                    (path, bytes)
                })
                .collect();
            files.sort();
            files
        };
        let before = snapshot(dir);
        assert!(
            matches!(verify(dir), Err(Error::Corrupt { .. })),
            "verify accepted it"
        );
        assert!(
            matches!(
                Journal::open(dir, FAST, |_| Ok(())),
                Err(Error::Corrupt { .. })
            ),
            "open accepted it"
        );
        assert_eq!(snapshot(dir), before, "a refused journal was modified");
    }

    #[test]
    fn damage_in_the_middle_is_corruption() {
        let dir = tempfile::tempdir().unwrap();
        let (mut journal, _, _) = collect(dir.path(), FAST);
        fill(&mut journal, 4);
        drop(journal);
        let segment = last_segment(dir.path());
        let mut bytes = fs::read(&segment).unwrap();
        let middle = bytes.len() / 2;
        bytes[middle] ^= 0x20;
        fs::write(&segment, bytes).unwrap();
        assert_corrupt(dir.path());
    }

    #[test]
    fn damage_to_the_last_acknowledged_record_is_corruption_not_a_torn_tail() {
        let dir = tempfile::tempdir().unwrap();
        let (mut journal, _, _) = collect(dir.path(), FAST);
        fill(&mut journal, 3);
        drop(journal);
        let segment = last_segment(dir.path());
        let intact = fs::read(&segment).unwrap();

        // A flipped bit inside the last line.
        let mut bytes = intact.clone();
        let index = bytes.len() - 10;
        bytes[index] ^= 0x01;
        fs::write(&segment, bytes).unwrap();
        assert_corrupt(dir.path());

        // A damaged final newline.
        let mut bytes = intact.clone();
        *bytes.last_mut().unwrap() = b'X';
        fs::write(&segment, bytes).unwrap();
        assert_corrupt(dir.path());

        // A damaged newline between the last two records.
        let mut bytes = intact;
        let newline = bytes[..bytes.len() - 1]
            .iter()
            .rposition(|byte| *byte == b'\n')
            .unwrap();
        bytes[newline] = b' ';
        fs::write(&segment, bytes).unwrap();
        assert_corrupt(dir.path());
    }

    #[test]
    fn chain_breaks_are_corruption() {
        let dir = tempfile::tempdir().unwrap();
        let (mut journal, _, _) = collect(dir.path(), FAST);
        fill(&mut journal, 3);
        drop(journal);
        let segment = last_segment(dir.path());
        let text = fs::read_to_string(&segment).unwrap();
        let lines: Vec<&str> = text.lines().collect();

        // A record removed from the middle.
        fs::write(&segment, format!("{}\n{}\n", lines[0], lines[2])).unwrap();
        assert_corrupt(dir.path());
        // A record repeated.
        fs::write(
            &segment,
            format!("{}\n{}\n{}\n", lines[0], lines[1], lines[1]),
        )
        .unwrap();
        assert_corrupt(dir.path());
        // Records swapped.
        fs::write(
            &segment,
            format!("{}\n{}\n{}\n", lines[0], lines[2], lines[1]),
        )
        .unwrap();
        assert_corrupt(dir.path());
        // A journal that does not start at the beginning.
        fs::write(&segment, format!("{}\n", lines[1])).unwrap();
        assert_corrupt(dir.path());
    }

    #[test]
    fn missing_and_misnamed_segments_are_corruption() {
        let options = Options {
            segment_max_bytes: 300,
            durability: Durability::NoSync,
        };
        let build = || {
            let dir = tempfile::tempdir().unwrap();
            let (mut journal, _, _) = collect(dir.path(), options);
            fill(&mut journal, 9);
            drop(journal);
            let segments = list_segments(dir.path()).unwrap();
            assert!(segments.len() >= 3);
            (dir, segments)
        };

        let (dir, segments) = build();
        fs::remove_file(&segments[1].1).unwrap();
        assert_corrupt(dir.path());

        let (dir, segments) = build();
        fs::remove_file(&segments[0].1).unwrap();
        assert_corrupt(dir.path());

        let (dir, segments) = build();
        fs::write(&segments[1].1, b"").unwrap();
        assert_corrupt(dir.path());

        // A torn tail is only tolerated in the last segment.
        let (dir, segments) = build();
        let mut bytes = fs::read(&segments[0].1).unwrap();
        bytes.extend_from_slice(b"debris");
        fs::write(&segments[0].1, bytes).unwrap();
        assert_corrupt(dir.path());

        let (dir, _) = build();
        fs::write(dir.path().join("journal-12.jsonl"), b"").unwrap();
        assert_corrupt(dir.path());
    }

    #[test]
    fn unrelated_files_in_the_directory_are_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let (mut journal, _, _) = collect(dir.path(), FAST);
        let written = fill(&mut journal, 2);
        drop(journal);
        fs::write(dir.path().join("state.json"), b"{}").unwrap();
        fs::write(dir.path().join("notes.txt"), b"hello").unwrap();
        let (_, _, read) = collect(dir.path(), FAST);
        assert_eq!(read, written);
    }

    #[test]
    fn records_of_an_unknown_version_stop_the_scan_with_a_clear_error() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path()).unwrap();
        let body = br#"{"v":2,"seq":1,"ts":"t","prev":"x","kind":"k","data":{}}"#;
        let hash = ChainHash::of(body);
        let line = format!(
            "{{\"hash\":\"{hash}\",{}\n",
            std::str::from_utf8(&body[1..]).unwrap()
        );
        fs::write(dir.path().join(segment_name(1)), line).unwrap();
        assert!(matches!(
            verify(dir.path()),
            Err(Error::UnsupportedVersion { version: 2, .. })
        ));
    }

    #[test]
    fn a_failing_visitor_stops_the_replay() {
        let dir = tempfile::tempdir().unwrap();
        let (mut journal, _, _) = collect(dir.path(), FAST);
        fill(&mut journal, 3);
        drop(journal);
        let result = scan(dir.path(), |record| {
            if record.seq == 2 {
                Err("the state machine said no".into())
            } else {
                Ok(())
            }
        });
        assert!(matches!(result, Err(Error::Replay { seq: 2, .. })));
    }

    #[test]
    fn invalid_appends_change_nothing_and_do_not_poison() {
        let dir = tempfile::tempdir().unwrap();
        let (mut journal, _, _) = collect(dir.path(), FAST);
        fill(&mut journal, 1);
        assert!(matches!(
            journal.append("t", "Bad Kind", &json!({})),
            Err(Error::InvalidKind { .. })
        ));
        assert!(matches!(
            journal.append("t", "k", &json!([])),
            Err(Error::InvalidData)
        ));
        assert_eq!(fill(&mut journal, 1)[0].seq, 2);
    }

    fn dir_snapshot(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
        let mut files: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| {
                let path = entry.unwrap().path();
                let bytes = fs::read(&path).unwrap();
                (path, bytes)
            })
            .collect();
        files.sort();
        files
    }

    #[test]
    fn an_anchor_inside_the_journal_is_accepted() {
        let dir = tempfile::tempdir().unwrap();
        let (mut journal, _, _) = collect(dir.path(), FAST);
        let written = fill(&mut journal, 4);
        drop(journal);

        for record in &written {
            let anchor = Head {
                seq: record.seq,
                hash: record.hash,
            };
            assert_eq!(
                scan_anchored(dir.path(), anchor, |_| Ok(()))
                    .unwrap()
                    .records,
                4
            );
            let (journal, report) =
                Journal::open_anchored(dir.path(), FAST, anchor, |_| Ok(())).unwrap();
            assert_eq!(report.records, 4);
            assert_eq!(journal.head().map(|head| head.seq), Some(4));
        }
    }

    #[test]
    fn a_journal_that_lost_its_end_is_reported_before_any_repair() {
        let dir = tempfile::tempdir().unwrap();
        let (mut journal, _, _) = collect(dir.path(), FAST);
        let written = fill(&mut journal, 3);
        drop(journal);
        let anchor = Head {
            seq: 3,
            hash: written[2].hash,
        };
        let segment = last_segment(dir.path());
        let bytes = fs::read(&segment).unwrap();
        let second_end = bytes.len() - written_len(&bytes, 3);

        // Cut exactly at a record boundary: a valid, shorter journal.
        fs::write(&segment, &bytes[..second_end]).unwrap();
        assert_eq!(verify(dir.path()).unwrap().records, 2);
        assert!(matches!(
            scan_anchored(dir.path(), anchor, |_| Ok(())),
            Err(Error::Regressed { known: 3, found: 2 })
        ));

        // Only the final newline is gone. Without the anchor this is a torn
        // tail; with it, it is the loss of an acknowledged record, and the
        // fragment is not cut off.
        fs::write(&segment, &bytes[..bytes.len() - 1]).unwrap();
        assert!(verify(dir.path()).unwrap().torn_tail.is_some());
        let before = dir_snapshot(dir.path());
        assert!(matches!(
            Journal::open_anchored(dir.path(), FAST, anchor, |_| Ok(())),
            Err(Error::Regressed { known: 3, found: 2 })
        ));
        assert_eq!(dir_snapshot(dir.path()), before);

        // Everything is gone.
        fs::remove_file(&segment).unwrap();
        assert!(matches!(
            Journal::open_anchored(dir.path(), FAST, anchor, |_| Ok(())),
            Err(Error::Regressed { known: 3, found: 0 })
        ));
    }

    /// Length of the line holding record `seq`, newline included.
    fn written_len(bytes: &[u8], seq: usize) -> usize {
        bytes
            .split_inclusive(|byte| *byte == b'\n')
            .nth(seq - 1)
            .unwrap()
            .len()
    }

    #[test]
    fn another_history_is_reported_as_diverged() {
        let dir = tempfile::tempdir().unwrap();
        let (mut journal, _, _) = collect(dir.path(), FAST);
        let first_history = fill(&mut journal, 2);
        drop(journal);
        let anchor = Head {
            seq: 2,
            hash: first_history[1].hash,
        };

        // Start over with different content: a valid journal, but not ours.
        fs::remove_file(last_segment(dir.path())).unwrap();
        let (mut journal, _, _) = collect(dir.path(), FAST);
        for n in 0..3 {
            journal
                .append("t", "other.history", &json!({"n": n}))
                .unwrap();
        }
        drop(journal);

        assert_eq!(verify(dir.path()).unwrap().records, 3);
        let mut visited = 0;
        let result = scan_anchored(dir.path(), anchor, |_| {
            visited += 1;
            Ok(())
        });
        assert!(matches!(result, Err(Error::Diverged { seq: 2 })));
        assert_eq!(visited, 1, "the visitor must not see the foreign record");
    }

    const SMALL: Options = Options {
        segment_max_bytes: 400,
        durability: Durability::NoSync,
    };

    /// Twenty records in several segments.
    fn several_segments(dir: &Path) -> Vec<Record> {
        let (mut journal, _, _) = collect(dir, SMALL);
        let written = fill(&mut journal, 20);
        assert!(list_segments(dir).unwrap().len() > 3);
        written
    }

    fn head_of(record: &Record) -> Head {
        Head {
            seq: record.seq,
            hash: record.hash,
        }
    }

    #[test]
    fn opening_after_an_anchor_visits_what_follows_it_and_nothing_else() {
        let dir = tempfile::tempdir().unwrap();
        let written = several_segments(dir.path());

        for anchor in &written {
            let mut seen = Vec::new();
            let (journal, report) =
                Journal::open_after(dir.path(), SMALL, head_of(anchor), |record| {
                    seen.push(record.clone());
                    Ok(())
                })
                .unwrap();
            assert_eq!(seen, written[anchor.seq as usize..], "after {}", anchor.seq);
            assert_eq!(journal.head(), Some(head_of(&written[19])));
            assert_eq!(report.head, journal.head());
            assert_eq!(report.records, 20);
            assert_eq!(report.repaired, None);
        }

        // What is appended after such an opening continues the chain.
        let (mut journal, _) =
            Journal::open_after(dir.path(), SMALL, head_of(&written[19]), |_| Ok(())).unwrap();
        let more = fill(&mut journal, 5);
        drop(journal);
        assert_eq!(more[0].seq, 21);
        assert_eq!(more[0].prev, written[19].hash);
        assert_eq!(verify(dir.path()).unwrap().records, 25);
    }

    #[test]
    fn opening_after_an_anchor_reads_only_from_the_anchor_s_segment() {
        let dir = tempfile::tempdir().unwrap();
        let written = several_segments(dir.path());
        let segments = list_segments(dir.path()).unwrap();

        // Damage in the first segment: the whole journal no longer
        // verifies, and an opening after a later anchor does not look
        // there.
        let (_, first) = &segments[0];
        let mut bytes = fs::read(first).unwrap();
        bytes[80] ^= 1;
        fs::write(first, &bytes).unwrap();
        assert!(matches!(verify(dir.path()), Err(Error::Corrupt { .. })));
        assert!(Journal::open(dir.path(), SMALL, |_| Ok(())).is_err());

        let in_first = head_of(&written[0]);
        assert!(matches!(
            Journal::open_after(dir.path(), SMALL, in_first, |_| Ok(())),
            Err(Error::Corrupt { .. })
        ));
        let (last_first_seq, _) = segments[segments.len() - 1];
        let in_last = head_of(&written[last_first_seq as usize - 1]);
        let mut seen = 0;
        Journal::open_after(dir.path(), SMALL, in_last, |_| {
            seen += 1;
            Ok(())
        })
        .unwrap();
        assert_eq!(seen, 20 - last_first_seq);

        // Damage after the anchor is seen wherever the anchor is.
        let (_, last) = &segments[segments.len() - 1];
        let mut bytes = fs::read(last).unwrap();
        bytes[80] ^= 1;
        fs::write(last, &bytes).unwrap();
        let in_second = head_of(&written[segments[1].0 as usize - 1]);
        assert!(matches!(
            Journal::open_after(dir.path(), SMALL, in_second, |_| Ok(())),
            Err(Error::Corrupt { .. })
        ));
    }

    #[test]
    fn opening_after_an_anchor_still_finds_it_gone_or_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let written = several_segments(dir.path());
        let segments = list_segments(dir.path()).unwrap();
        let anchor = head_of(&written[19]);

        // Another record where the anchor was.
        let other = Head {
            seq: 20,
            hash: written[18].hash,
        };
        assert!(matches!(
            Journal::open_after(dir.path(), SMALL, other, |_| Ok(())),
            Err(Error::Diverged { seq: 20 })
        ));

        // The last record's newline is gone: not a torn tail to cut off,
        // but the loss of a record that was acknowledged.
        let (_, last) = &segments[segments.len() - 1];
        let bytes = fs::read(last).unwrap();
        fs::write(last, &bytes[..bytes.len() - 1]).unwrap();
        let before = dir_snapshot(dir.path());
        assert!(matches!(
            Journal::open_after(dir.path(), SMALL, anchor, |_| Ok(())),
            Err(Error::Regressed {
                known: 20,
                found: 19
            })
        ));
        assert_eq!(dir_snapshot(dir.path()), before);

        // The anchor's segment is gone: the one before it ends too early.
        fs::remove_file(last).unwrap();
        assert!(matches!(
            Journal::open_after(dir.path(), SMALL, anchor, |_| Ok(())),
            Err(Error::Regressed { known: 20, .. })
        ));

        // Everything is gone.
        for (_, path) in &segments[..segments.len() - 1] {
            fs::remove_file(path).unwrap();
        }
        assert!(matches!(
            Journal::open_after(dir.path(), SMALL, anchor, |_| Ok(())),
            Err(Error::Regressed {
                known: 20,
                found: 0
            })
        ));
    }

    #[test]
    fn opening_after_an_anchor_cuts_off_a_torn_tail_and_visits_what_was_whole() {
        let dir = tempfile::tempdir().unwrap();
        let written = several_segments(dir.path());
        let last = last_segment(dir.path());
        let mut file = OpenOptions::new().append(true).open(&last).unwrap();
        file.write_all(b"half a rec").unwrap();
        drop(file);

        let mut seen = Vec::new();
        let (mut journal, report) =
            Journal::open_after(dir.path(), SMALL, head_of(&written[17]), |record| {
                seen.push(record.seq);
                Ok(())
            })
            .unwrap();
        assert_eq!(seen, [19, 20]);
        assert_eq!(report.repaired.unwrap().dropped_bytes, 10);
        assert_eq!(fill(&mut journal, 1)[0].seq, 21);
        drop(journal);
        assert_eq!(verify(dir.path()).unwrap().records, 21);
    }
}
