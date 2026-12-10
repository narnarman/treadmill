//! Property tests for the journal.
//!
//! Each property builds a real journal in a temporary directory, damages or
//! truncates it in some generated way, and checks what the ledger promises:
//! acknowledged records come back, interrupted appends are cut off, and
//! everything else is reported as corruption without touching the files.

#![allow(clippy::unwrap_used, reason = "test code")]

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use proptest::prelude::*;
use proptest::sample::Index;
use serde_json::{Map, Number, Value, json};
use treadmill_ledger::{
    ChainHash, Durability, Error, Journal, Options, Record, RunLock, scan, verify,
};

const TS: &str = "2026-12-10T16:04:35.000000Z";

fn options(segment_max_bytes: u64) -> Options {
    Options {
        segment_max_bytes,
        durability: Durability::NoSync,
    }
}

fn json_value() -> impl Strategy<Value = Value> {
    let leaf = prop_oneof![
        Just(Value::Null),
        any::<bool>().prop_map(Value::Bool),
        any::<i64>().prop_map(|n| json!(n)),
        any::<u64>().prop_map(|n| json!(n)),
        (prop::num::f64::NORMAL | prop::num::f64::ZERO | prop::num::f64::SUBNORMAL)
            .prop_map(|f| Number::from_f64(f).map_or(Value::Null, Value::Number)),
        // Any text at all, including quotes, backslashes, control characters
        // and raw newlines: none of them may break the one-line framing.
        any::<String>().prop_map(Value::String),
        Just(Value::String("line one\nline two\r\n\u{0}\"}\\".to_owned())),
    ];
    leaf.prop_recursive(3, 24, 4, |inner| {
        prop_oneof![
            prop::collection::vec(inner.clone(), 0..4).prop_map(Value::Array),
            prop::collection::btree_map(any::<String>(), inner, 0..4)
                .prop_map(|map| Value::Object(map.into_iter().collect())),
        ]
    })
}

fn data() -> impl Strategy<Value = Value> {
    prop::collection::btree_map("[a-z\"\\\\\n}{]{0,6}", json_value(), 0..4).prop_map(
        |map: BTreeMap<String, Value>| Value::Object(map.into_iter().collect::<Map<_, _>>()),
    )
}

fn kind() -> impl Strategy<Value = String> {
    "[a-z0-9][a-z0-9.-]{0,20}"
}

fn entries(range: std::ops::Range<usize>) -> impl Strategy<Value = Vec<(String, Value)>> {
    prop::collection::vec((kind(), data()), range)
}

/// Small enough that most journals span several segments.
fn segment_max() -> impl Strategy<Value = u64> {
    prop_oneof![1_u64..600, 600_u64..6000, Just(u64::MAX)]
}

fn write_journal(dir: &Path, entries: &[(String, Value)], segment_max_bytes: u64) -> Vec<Record> {
    let (mut journal, report) = Journal::open(dir, options(segment_max_bytes), |_| Ok(())).unwrap();
    assert_eq!(report.records, 0);
    entries
        .iter()
        .map(|(kind, data)| journal.append(TS, kind, data).unwrap())
        .collect()
}

fn read_journal(dir: &Path) -> Result<Vec<Record>, Error> {
    let mut records = Vec::new();
    scan(dir, |record| {
        records.push(record.clone());
        Ok(())
    })?;
    Ok(records)
}

/// Segment files in order, with the first sequence number from their names.
fn segments(dir: &Path) -> Vec<(u64, PathBuf)> {
    let mut found: Vec<(u64, PathBuf)> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter_map(|path| {
            let name = path.file_name()?.to_str()?;
            let digits = name.strip_prefix("journal-")?.strip_suffix(".jsonl")?;
            Some((digits.parse().ok()?, path))
        })
        .collect();
    found.sort();
    found
}

/// Every file of the directory with its content.
fn snapshot(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    fs::read_dir(dir)
        .unwrap()
        .map(|entry| {
            let path = entry.unwrap().path();
            let bytes = fs::read(&path).unwrap();
            (path, bytes)
        })
        .collect()
}

fn is_corrupt<T>(result: &Result<T, Error>) -> bool {
    matches!(result, Err(Error::Corrupt { .. }))
}

fn line_ends(bytes: &[u8]) -> Vec<usize> {
    bytes
        .iter()
        .enumerate()
        .filter(|(_, byte)| **byte == b'\n')
        .map(|(index, _)| index + 1)
        .collect()
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 96, ..ProptestConfig::default() })]

    /// What was appended is what comes back, in order, with an unbroken
    /// chain, however the records are spread over segments and however often
    /// the journal is reopened in between.
    #[test]
    fn records_round_trip_across_segments_and_reopens(
        entries in entries(0..24),
        segment_max in segment_max(),
        reopen_before in prop::collection::vec(any::<bool>(), 24),
    ) {
        let dir = tempfile::tempdir().unwrap();
        let mut written = Vec::new();
        let (mut journal, _) = Journal::open(dir.path(), options(segment_max), |_| Ok(())).unwrap();
        for (index, (kind, data)) in entries.iter().enumerate() {
            if reopen_before[index] {
                drop(journal);
                let mut replayed = Vec::new();
                let (reopened, report) = Journal::open(dir.path(), options(segment_max), |record| {
                    replayed.push(record.clone());
                    Ok(())
                })
                .unwrap();
                prop_assert!(report.repaired.is_none());
                prop_assert_eq!(&replayed, &written);
                journal = reopened;
            }
            written.push(journal.append(TS, kind, data).unwrap());
        }
        let head = journal.head();
        drop(journal);

        let read = read_journal(dir.path()).unwrap();
        prop_assert_eq!(&read, &written);

        let report = verify(dir.path()).unwrap();
        prop_assert_eq!(report.records, entries.len() as u64);
        prop_assert_eq!(report.head, head);
        prop_assert!(report.torn_tail.is_none());

        let mut prev = ChainHash::GENESIS;
        for (index, (record, (kind, data))) in read.iter().zip(&entries).enumerate() {
            prop_assert_eq!(record.seq, index as u64 + 1);
            prop_assert_eq!(record.prev, prev);
            prop_assert_eq!(&record.kind, kind);
            prop_assert_eq!(&record.data, data);
            prop_assert_eq!(record.ts.as_str(), TS);
            prev = record.hash;
        }

        // Segments: named for their first record, never empty, and over the
        // size limit only when a single record does not fit.
        let mut next_seq = 1;
        let found = segments(dir.path());
        prop_assert_eq!(found.len(), report.segments);
        for (first_seq, path) in found {
            let bytes = fs::read(&path).unwrap();
            let lines = line_ends(&bytes).len() as u64;
            prop_assert_eq!(first_seq, next_seq);
            prop_assert!(lines >= 1);
            prop_assert!(bytes.len() as u64 <= segment_max || lines == 1);
            next_seq += lines;
        }
        prop_assert_eq!(next_seq, entries.len() as u64 + 1);
    }

    /// A crash can stop an append after any number of bytes. Whatever is left
    /// of the last segment, opening succeeds, exactly the complete records
    /// survive, the cut-off bytes are kept, and the journal accepts appends
    /// again.
    #[test]
    fn a_crash_at_any_byte_loses_only_the_unfinished_record(
        entries in entries(1..14),
        segment_max in segment_max(),
        cut in any::<Index>(),
    ) {
        let dir = tempfile::tempdir().unwrap();
        let written = write_journal(dir.path(), &entries, segment_max);

        let (last_first_seq, last_path) = segments(dir.path()).pop().unwrap();
        let bytes = fs::read(&last_path).unwrap();
        let cut = cut.index(bytes.len() + 1);
        fs::write(&last_path, &bytes[..cut]).unwrap();

        let ends = line_ends(&bytes);
        let complete_in_last = ends.iter().filter(|end| **end <= cut).count();
        let kept_len = ends.iter().copied().filter(|end| *end <= cut).max().unwrap_or(0);
        let survivors = (last_first_seq - 1) as usize + complete_in_last;

        let mut replayed = Vec::new();
        let (mut journal, report) = Journal::open(dir.path(), options(segment_max), |record| {
            replayed.push(record.clone());
            Ok(())
        })
        .unwrap();
        prop_assert_eq!(&replayed[..], &written[..survivors]);
        prop_assert_eq!(report.records, survivors as u64);
        match &report.repaired {
            Some(repair) => {
                prop_assert!(cut > kept_len);
                prop_assert_eq!(repair.offset, kept_len as u64);
                prop_assert_eq!(repair.dropped_bytes, (cut - kept_len) as u64);
                prop_assert_eq!(fs::read(&repair.backup).unwrap(), &bytes[kept_len..cut]);
                prop_assert_eq!(fs::read(&last_path).unwrap(), &bytes[..kept_len]);
            }
            None => prop_assert_eq!(cut, kept_len),
        }

        let appended = journal.append(TS, "after.crash", &json!({})).unwrap();
        prop_assert_eq!(appended.seq, survivors as u64 + 1);
        drop(journal);

        let report = verify(dir.path()).unwrap();
        prop_assert_eq!(report.records, survivors as u64 + 1);
        prop_assert!(report.torn_tail.is_none());
    }

    /// Debris after the last record that contains no newline is what an
    /// interrupted append leaves behind: it is cut off and every record
    /// stays.
    #[test]
    fn debris_without_a_newline_is_cut_off(
        entries in entries(1..10),
        segment_max in segment_max(),
        debris in prop::collection::vec(any::<u8>().prop_filter("no newline", |byte| *byte != b'\n'), 1..300),
    ) {
        let dir = tempfile::tempdir().unwrap();
        let written = write_journal(dir.path(), &entries, segment_max);
        let (_, last_path) = segments(dir.path()).pop().unwrap();
        let mut bytes = fs::read(&last_path).unwrap();
        let intact_len = bytes.len();
        bytes.extend_from_slice(&debris);
        fs::write(&last_path, &bytes).unwrap();

        // A read-only scan reports the tail and changes nothing.
        let report = verify(dir.path()).unwrap();
        let tail = report.torn_tail.expect("the debris is a torn tail");
        prop_assert_eq!(tail.offset, intact_len as u64);
        prop_assert_eq!(tail.bytes, debris.len() as u64);
        prop_assert_eq!(fs::read(&last_path).unwrap().len(), bytes.len());

        let mut replayed = Vec::new();
        let (_, report) = Journal::open(dir.path(), options(segment_max), |record| {
            replayed.push(record.clone());
            Ok(())
        })
        .unwrap();
        prop_assert_eq!(&replayed, &written);
        let repair = report.repaired.expect("the tail is repaired");
        prop_assert_eq!(repair.dropped_bytes, debris.len() as u64);
        prop_assert_eq!(fs::read(&repair.backup).unwrap(), debris);
        prop_assert_eq!(fs::read(&last_path).unwrap().len(), intact_len);
    }

    /// An append writes one line, so debris that contains a newline cannot
    /// come from an interrupted append. It is corruption, and a failed open
    /// leaves every file as it was.
    #[test]
    fn debris_with_a_newline_is_corruption(
        entries in entries(1..10),
        segment_max in segment_max(),
        before in prop::collection::vec(any::<u8>(), 0..80),
        after in prop::collection::vec(any::<u8>(), 0..80),
    ) {
        let dir = tempfile::tempdir().unwrap();
        write_journal(dir.path(), &entries, segment_max);
        let (_, last_path) = segments(dir.path()).pop().unwrap();
        let mut bytes = fs::read(&last_path).unwrap();
        bytes.extend_from_slice(&before);
        bytes.push(b'\n');
        bytes.extend_from_slice(&after);
        fs::write(&last_path, &bytes).unwrap();

        let untouched = snapshot(dir.path());
        prop_assert!(is_corrupt(&verify(dir.path())));
        let opened = Journal::open(dir.path(), options(segment_max), |_| Ok(()));
        prop_assert!(is_corrupt(&opened));
        prop_assert_eq!(snapshot(dir.path()), untouched);
    }

    /// Changing any one byte of a journal that ends at a record boundary is
    /// detected, wherever the byte is: in a hash, in the content, in a
    /// newline, in the last record or the first, in any segment.
    #[test]
    fn every_single_byte_change_is_detected(
        entries in entries(1..10),
        segment_max in segment_max(),
        position in any::<Index>(),
        delta in 1_u8..=255,
    ) {
        let dir = tempfile::tempdir().unwrap();
        write_journal(dir.path(), &entries, segment_max);

        let files = segments(dir.path());
        let sizes: Vec<usize> = files
            .iter()
            .map(|(_, path)| fs::metadata(path).unwrap().len() as usize)
            .collect();
        let mut offset = position.index(sizes.iter().sum());
        let mut target = 0;
        while offset >= sizes[target] {
            offset -= sizes[target];
            target += 1;
        }
        let path = &files[target].1;
        let mut bytes = fs::read(path).unwrap();
        bytes[offset] = bytes[offset].wrapping_add(delta);
        fs::write(path, &bytes).unwrap();

        let untouched = snapshot(dir.path());
        prop_assert!(
            is_corrupt(&verify(dir.path())),
            "a change at byte {} of segment {} went unnoticed", offset, target
        );
        let opened = Journal::open(dir.path(), options(segment_max), |_| Ok(()));
        prop_assert!(is_corrupt(&opened));
        prop_assert_eq!(snapshot(dir.path()), untouched);
    }

    /// Removing or duplicating a whole record in the middle breaks the chain.
    #[test]
    fn dropped_and_repeated_records_are_detected(
        entries in entries(3..10),
        victim in any::<Index>(),
        duplicate in any::<bool>(),
    ) {
        let dir = tempfile::tempdir().unwrap();
        write_journal(dir.path(), &entries, u64::MAX);
        let (_, path) = segments(dir.path()).pop().unwrap();
        let bytes = fs::read(&path).unwrap();
        let ends = line_ends(&bytes);

        // Never the last record: without it the file is a valid shorter
        // journal, which only an external head (the state snapshot) can tell.
        let line = victim.index(ends.len() - 1);
        let start = if line == 0 { 0 } else { ends[line - 1] };
        let end = ends[line];
        let mut damaged = bytes[..start].to_vec();
        if duplicate {
            damaged.extend_from_slice(&bytes[start..end]);
            damaged.extend_from_slice(&bytes[start..end]);
        }
        damaged.extend_from_slice(&bytes[end..]);
        fs::write(&path, &damaged).unwrap();

        prop_assert!(is_corrupt(&verify(dir.path())));
    }
}

#[test]
fn the_lock_and_the_journal_share_a_state_directory() {
    let state = tempfile::tempdir().unwrap();
    let lock = RunLock::try_acquire(state.path()).unwrap().expect("free");
    let ledger = state.path().join("ledger");
    let written = write_journal(&ledger, &[("a.b".to_owned(), json!({}))], u64::MAX);
    assert_eq!(read_journal(&ledger).unwrap(), written);
    // The lock file lives outside the ledger directory and is not a segment.
    assert_eq!(lock.path(), state.path().join("lock"));
    assert_eq!(segments(&ledger).len(), 1);
}
