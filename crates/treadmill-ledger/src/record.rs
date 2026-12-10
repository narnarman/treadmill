//! The on-disk form of one journal record.
//!
//! A record is one line of JSON:
//!
//! ```text
//! {"hash":"<64 hex>","v":1,"seq":42,"ts":"...","prev":"<64 hex>","kind":"...","data":{...}}
//! ```
//!
//! `hash` is always the first field and has a fixed width, so the line starts
//! with a 75-byte head: `{"hash":"`, 64 hexadecimal characters, `",`. The
//! *body* is the same JSON object without the `hash` field, that is `{`
//! followed by everything after the head. `hash` is the SHA-256 of the body
//! bytes exactly as written.
//!
//! Verifying a line therefore never re-serializes JSON: cut the head, put a
//! `{` in front of the rest, hash, compare. Float formatting or key order can
//! not make a valid record look damaged. Because the body contains `prev`,
//! every hash commits to all records before it.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::error::Error;
use crate::hash::{ChainHash, HEX_LEN};

/// The record format this build writes and reads.
pub const FORMAT_VERSION: u32 = 1;

/// Largest accepted line, including the trailing newline.
pub const MAX_LINE_BYTES: usize = 1024 * 1024;

/// Longest accepted kind.
pub const MAX_KIND_BYTES: usize = 64;

const HEAD_OPEN: &[u8] = b"{\"hash\":\"";
const HEAD_CLOSE: &[u8] = b"\",";
/// Length of `{"hash":"<64 hex>",`.
pub(crate) const HEAD_LEN: usize = HEAD_OPEN.len() + HEX_LEN + HEAD_CLOSE.len();

/// One entry of the journal.
#[derive(Clone, Debug, PartialEq)]
pub struct Record {
    /// Position in the journal, starting at 1 with no gaps.
    pub seq: u64,
    /// When the record was written, as given by the writer. Informational:
    /// order is defined by `seq`.
    pub ts: String,
    /// Hash of the previous record, or [`ChainHash::GENESIS`] for the first.
    pub prev: ChainHash,
    /// What kind of event this is.
    pub kind: String,
    /// The event's content. Always a JSON object.
    pub data: Value,
    /// Hash of this record's body.
    pub hash: ChainHash,
}

#[derive(Serialize)]
struct BodyRef<'a> {
    v: u32,
    seq: u64,
    ts: &'a str,
    prev: &'a ChainHash,
    kind: &'a str,
    data: &'a Value,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BodyOwned {
    #[allow(
        dead_code,
        reason = "checked through VersionProbe before this is parsed"
    )]
    v: u32,
    seq: u64,
    ts: String,
    prev: ChainHash,
    kind: String,
    data: Value,
}

#[derive(Deserialize)]
struct VersionProbe {
    v: u32,
}

/// Why a line is not a valid record.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub(crate) enum DecodeError {
    #[error("the line does not start with a well-formed hash field")]
    Head,
    #[error("the record's content does not match its hash")]
    HashMismatch,
    #[error("the record's body is not valid: {0}")]
    Body(String),
    /// The hash matches, so the record is intact, but its version is unknown.
    #[error("unsupported format version {0}")]
    UnsupportedVersion(u32),
}

/// Checks the arguments of an append.
pub(crate) fn validate(ts: &str, kind: &str, data: &Value) -> Result<(), Error> {
    let kind_ok = !kind.is_empty()
        && kind.len() <= MAX_KIND_BYTES
        && kind.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || b".-".contains(&byte)
        });
    if !kind_ok {
        return Err(Error::InvalidKind {
            kind: kind.to_owned(),
        });
    }
    if ts.is_empty() || ts.chars().any(char::is_control) {
        return Err(Error::InvalidTimestamp { ts: ts.to_owned() });
    }
    if !data.is_object() {
        return Err(Error::InvalidData);
    }
    Ok(())
}

/// Encodes one record as a newline-terminated line and returns its hash.
pub(crate) fn encode(
    seq: u64,
    ts: &str,
    prev: &ChainHash,
    kind: &str,
    data: &Value,
) -> Result<(Vec<u8>, ChainHash), Error> {
    let body = serde_json::to_vec(&BodyRef {
        v: FORMAT_VERSION,
        seq,
        ts,
        prev,
        kind,
        data,
    })
    .map_err(Error::Encode)?;
    let hash = ChainHash::of(&body);

    let mut line = Vec::with_capacity(HEAD_LEN + body.len());
    line.extend_from_slice(HEAD_OPEN);
    hash.write_hex(&mut line);
    line.extend_from_slice(HEAD_CLOSE);
    // The body is a JSON object, so it starts with `{`; the head replaces it.
    line.extend_from_slice(&body[1..]);
    line.push(b'\n');

    if line.len() > MAX_LINE_BYTES {
        return Err(Error::RecordTooLarge {
            bytes: line.len(),
            limit: MAX_LINE_BYTES,
        });
    }
    Ok((line, hash))
}

/// Splits a line into the hash it claims and the bytes after the head.
fn split_head(line: &[u8]) -> Option<(ChainHash, &[u8])> {
    if line.len() <= HEAD_LEN || !line.starts_with(HEAD_OPEN) {
        return None;
    }
    let hex_end = HEAD_OPEN.len() + HEX_LEN;
    if &line[hex_end..HEAD_LEN] != HEAD_CLOSE {
        return None;
    }
    let hash = ChainHash::from_hex(&line[HEAD_OPEN.len()..hex_end])?;
    Some((hash, &line[HEAD_LEN..]))
}

/// Decodes one line, without its trailing newline.
pub(crate) fn decode(line: &[u8]) -> Result<Record, DecodeError> {
    if line.len() >= MAX_LINE_BYTES {
        return Err(DecodeError::Head);
    }
    let (hash, rest) = split_head(line).ok_or(DecodeError::Head)?;

    let mut body = Vec::with_capacity(rest.len() + 1);
    body.push(b'{');
    body.extend_from_slice(rest);
    if ChainHash::of(&body) != hash {
        return Err(DecodeError::HashMismatch);
    }

    let probe: VersionProbe =
        serde_json::from_slice(&body).map_err(|error| DecodeError::Body(error.to_string()))?;
    if probe.v != FORMAT_VERSION {
        return Err(DecodeError::UnsupportedVersion(probe.v));
    }
    let parsed: BodyOwned =
        serde_json::from_slice(&body).map_err(|error| DecodeError::Body(error.to_string()))?;
    if !parsed.data.is_object() {
        return Err(DecodeError::Body("data is not an object".to_owned()));
    }
    Ok(Record {
        seq: parsed.seq,
        ts: parsed.ts,
        prev: parsed.prev,
        kind: parsed.kind,
        data: parsed.data,
        hash,
    })
}

/// What an unterminated run of bytes at the end of a journal is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Fragment {
    /// No complete record: a partially written line, zeros or other debris.
    Partial,
    /// Exactly one complete record that only lacks its newline. The append
    /// was cut off before it finished, so the record was never acknowledged.
    CompleteUnterminated,
    /// A complete record followed by more bytes. An append cannot produce
    /// this; a damaged newline can.
    CompleteWithTrailingBytes,
}

/// Classifies bytes that follow the last valid line and contain no newline.
///
/// A complete record is recognized by its hash, not by its shape: the head
/// claims a hash, and some prefix of the remaining bytes ending in `}` must
/// produce it.
pub(crate) fn classify_fragment(fragment: &[u8]) -> Fragment {
    let Some((claimed, rest)) = split_head(fragment) else {
        return Fragment::Partial;
    };
    let mut hasher = Sha256::new();
    hasher.update(b"{");
    let mut hashed_up_to = 0;
    for (index, byte) in rest.iter().enumerate() {
        if *byte != b'}' {
            continue;
        }
        hasher.update(&rest[hashed_up_to..=index]);
        hashed_up_to = index + 1;
        if ChainHash::finish(hasher.clone()) == claimed {
            return if index + 1 == rest.len() {
                Fragment::CompleteUnterminated
            } else {
                Fragment::CompleteWithTrailingBytes
            };
        }
    }
    Fragment::Partial
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn sample() -> (Vec<u8>, ChainHash) {
        encode(
            7,
            "2026-12-10T16:04:35.123456Z",
            &ChainHash::of(b"previous"),
            "phase.started",
            &json!({"iter": 3, "phase": "build", "attempt": 1}),
        )
        .unwrap()
    }

    #[test]
    fn the_line_layout_is_fixed() {
        let (line, hash) = sample();
        let text = std::str::from_utf8(&line).unwrap();
        let prev = ChainHash::of(b"previous");
        assert_eq!(
            text,
            format!(
                "{{\"hash\":\"{hash}\",\"v\":1,\"seq\":7,\"ts\":\"2026-12-10T16:04:35.123456Z\",\
                 \"prev\":\"{prev}\",\"kind\":\"phase.started\",\
                 \"data\":{{\"attempt\":1,\"iter\":3,\"phase\":\"build\"}}}}\n"
            )
        );
        assert_eq!(HEAD_LEN, 75);
        // The hash covers the object without its hash field.
        let body = format!("{{{}", &text[HEAD_LEN..text.len() - 1]);
        assert_eq!(ChainHash::of(body.as_bytes()), hash);
        // The whole line is one JSON object that generic tools can read.
        let parsed: Value = serde_json::from_str(text).unwrap();
        assert_eq!(parsed["seq"], 7);
        assert_eq!(parsed["hash"], hash.to_string());
    }

    #[test]
    fn decode_reverses_encode() {
        let (line, hash) = sample();
        let record = decode(&line[..line.len() - 1]).unwrap();
        assert_eq!(
            record,
            Record {
                seq: 7,
                ts: "2026-12-10T16:04:35.123456Z".into(),
                prev: ChainHash::of(b"previous"),
                kind: "phase.started".into(),
                data: json!({"iter": 3, "phase": "build", "attempt": 1}),
                hash,
            }
        );
    }

    #[test]
    fn data_may_contain_anything_json_can_hold() {
        // Newlines are escaped by the encoder, so a record is always one line.
        // A nested field named "hash" must not confuse the framing either.
        let data = json!({
            "text": "line one\nline two\t\"quoted\" \u{1F600} 한글",
            "nested": {"hash": "f".repeat(64), "n": [1.5, -2, null, true]},
        });
        let (line, _) = encode(1, "t", &ChainHash::GENESIS, "k", &data).unwrap();
        assert_eq!(line.iter().filter(|byte| **byte == b'\n').count(), 1);
        assert_eq!(decode(&line[..line.len() - 1]).unwrap().data, data);
    }

    #[test]
    fn every_single_byte_change_is_detected() {
        let (line, _) = sample();
        let line = &line[..line.len() - 1];
        for index in 0..line.len() {
            let mut damaged = line.to_vec();
            damaged[index] ^= 0x01;
            assert!(
                decode(&damaged).is_err(),
                "change at byte {index} went unnoticed"
            );
        }
        for cut in 0..line.len() {
            assert!(
                decode(&line[..cut]).is_err(),
                "prefix of {cut} bytes was accepted"
            );
        }
    }

    #[test]
    fn append_arguments_are_validated() {
        let object = json!({});
        assert!(validate("t", "phase.started", &object).is_ok());
        assert!(
            validate("t", "a-b_c.9", &object).is_err(),
            "underscore is not allowed"
        );
        for kind in ["", "Upper", "has space", &"k".repeat(MAX_KIND_BYTES + 1)] {
            assert!(matches!(
                validate("t", kind, &object),
                Err(Error::InvalidKind { .. })
            ));
        }
        for ts in ["", "line\nbreak"] {
            assert!(matches!(
                validate(ts, "k", &object),
                Err(Error::InvalidTimestamp { .. })
            ));
        }
        for data in [json!(null), json!([1]), json!("text"), json!(3)] {
            assert!(matches!(validate("t", "k", &data), Err(Error::InvalidData)));
        }
    }

    #[test]
    fn oversized_records_are_refused() {
        let data = json!({"blob": "x".repeat(MAX_LINE_BYTES)});
        assert!(matches!(
            encode(1, "t", &ChainHash::GENESIS, "k", &data),
            Err(Error::RecordTooLarge { .. })
        ));
    }

    #[test]
    fn intact_records_of_another_version_are_told_apart_from_damage() {
        let body = br#"{"v":2,"seq":1,"ts":"t","prev":"x","kind":"k","data":{},"extra":true}"#;
        let hash = ChainHash::of(body);
        let line = format!(
            "{{\"hash\":\"{hash}\",{}",
            std::str::from_utf8(&body[1..]).unwrap()
        );
        assert_eq!(
            decode(line.as_bytes()),
            Err(DecodeError::UnsupportedVersion(2))
        );
    }

    #[test]
    fn unknown_fields_in_a_version_1_body_are_refused() {
        let prev = ChainHash::GENESIS;
        let body = format!(
            r#"{{"v":1,"seq":1,"ts":"t","prev":"{prev}","kind":"k","data":{{}},"extra":true}}"#
        );
        let hash = ChainHash::of(body.as_bytes());
        let line = format!("{{\"hash\":\"{hash}\",{}", &body[1..]);
        assert!(matches!(decode(line.as_bytes()), Err(DecodeError::Body(_))));
    }

    #[test]
    fn fragments_are_classified_by_hash() {
        let (line, _) = sample();
        let record = &line[..line.len() - 1];

        assert_eq!(classify_fragment(b""), Fragment::Partial);
        assert_eq!(classify_fragment(&[0; 300]), Fragment::Partial);
        assert_eq!(classify_fragment(b"random debris"), Fragment::Partial);
        for cut in 0..record.len() {
            assert_eq!(
                classify_fragment(&record[..cut]),
                Fragment::Partial,
                "prefix of {cut} bytes"
            );
        }
        assert_eq!(classify_fragment(record), Fragment::CompleteUnterminated);

        let mut with_trailing = record.to_vec();
        with_trailing.push(b'X');
        assert_eq!(
            classify_fragment(&with_trailing),
            Fragment::CompleteWithTrailingBytes
        );
        // Two records glued together by a damaged newline.
        with_trailing.extend_from_slice(record);
        assert_eq!(
            classify_fragment(&with_trailing),
            Fragment::CompleteWithTrailingBytes
        );
    }
}
