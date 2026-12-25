//! Writing a stream to a file without letting the file grow without bound.

use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};

/// What was captured from one output stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StreamReport {
    /// The capture file.
    pub path: PathBuf,
    /// How many bytes the child wrote to the stream, kept or not.
    pub bytes: u64,
    /// True when the middle of the stream was left out of the file.
    pub truncated: bool,
    /// True when the stream reached its end. False when the supervisor gave
    /// up reading because something outside the process group still held the
    /// pipe open.
    pub closed: bool,
    /// The first error writing the capture file, if any. The child's output
    /// was still read to the end so that it could not block on a full pipe.
    pub error: Option<String>,
}

/// Keeps the head and the tail of a stream.
///
/// The first half of the limit is written to the file as it arrives. After
/// that only the most recent bytes are remembered, and [`finish`] appends
/// them behind a marker that says how much is missing. A stream shorter than
/// the limit is stored exactly.
///
/// The beginning of an output usually says what was run and the end says how
/// it failed; the middle of a runaway log says the same thing a million
/// times.
///
/// [`finish`]: CaptureWriter::finish
#[derive(Debug)]
pub(crate) struct CaptureWriter {
    path: PathBuf,
    file: File,
    head_limit: u64,
    tail_limit: usize,
    head_written: u64,
    tail: VecDeque<u8>,
    total: u64,
    error: Option<String>,
}

impl CaptureWriter {
    /// Creates (or truncates) the capture file. `max_bytes` bounds the kept
    /// content, not counting the one-line marker. A new file is for its
    /// owner only.
    pub(crate) fn create(path: &Path, max_bytes: u64) -> io::Result<Self> {
        // What a program prints may hold what it read; it is nobody else's
        // business on a machine that others use too.
        let file = File::options()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)?;
        let head_limit = max_bytes.div_ceil(2);
        let tail_limit = usize::try_from(max_bytes - head_limit).unwrap_or(usize::MAX);
        Ok(Self {
            path: path.to_owned(),
            file,
            head_limit,
            tail_limit,
            head_written: 0,
            tail: VecDeque::new(),
            total: 0,
            error: None,
        })
    }

    fn write_file(&mut self, data: &[u8]) {
        if self.error.is_none()
            && let Err(error) = self.file.write_all(data)
        {
            self.error = Some(error.to_string());
        }
    }

    /// Takes the next piece of the stream. Never fails: a write error is
    /// remembered and reported by [`finish`](Self::finish).
    pub(crate) fn write(&mut self, mut data: &[u8]) {
        self.total += data.len() as u64;

        let head_room = self.head_limit - self.head_written;
        if head_room > 0 {
            let take = usize::try_from(head_room).map_or(data.len(), |room| room.min(data.len()));
            let (head, rest) = data.split_at(take);
            self.write_file(head);
            self.head_written += take as u64;
            data = rest;
        }
        if data.is_empty() || self.tail_limit == 0 {
            return;
        }

        if data.len() >= self.tail_limit {
            self.tail.clear();
            self.tail.extend(&data[data.len() - self.tail_limit..]);
        } else {
            let overflow = (self.tail.len() + data.len()).saturating_sub(self.tail_limit);
            self.tail.drain(..overflow);
            self.tail.extend(data);
        }
    }

    /// Writes the tail and closes the file.
    pub(crate) fn finish(mut self, closed: bool) -> StreamReport {
        let omitted = self.total - self.head_written - self.tail.len() as u64;
        if omitted > 0 {
            let marker = format!("\n[treadmill: {omitted} bytes omitted]\n");
            self.write_file(marker.as_bytes());
        }
        let (front, back) = self.tail.as_slices();
        let (front, back) = (front.to_vec(), back.to_vec());
        self.write_file(&front);
        self.write_file(&back);
        if self.error.is_none()
            && let Err(error) = self.file.flush()
        {
            self.error = Some(error.to_string());
        }
        StreamReport {
            path: self.path,
            bytes: self.total,
            truncated: omitted > 0,
            closed,
            error: self.error,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    fn capture(max: u64, pieces: &[&[u8]]) -> (Vec<u8>, StreamReport) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out");
        let mut writer = CaptureWriter::create(&path, max).unwrap();
        for piece in pieces {
            writer.write(piece);
        }
        let report = writer.finish(true);
        (fs::read(&path).unwrap(), report)
    }

    #[test]
    fn short_streams_are_kept_exactly() {
        let (content, report) = capture(10, &[b"hello", b"", b" you"]);
        assert_eq!(content, b"hello you");
        assert_eq!(report.bytes, 9);
        assert!(!report.truncated);
        assert!(report.closed);
        assert_eq!(report.error, None);

        // Exactly at the limit is still exact.
        let (content, report) = capture(10, &[b"0123456789"]);
        assert_eq!(content, b"0123456789");
        assert!(!report.truncated);
    }

    #[test]
    fn long_streams_keep_head_and_tail() {
        let (content, report) = capture(10, &[b"0123456789abcdefghij"]);
        assert_eq!(content, b"01234\n[treadmill: 10 bytes omitted]\nfghij");
        assert_eq!(report.bytes, 20);
        assert!(report.truncated);
    }

    #[test]
    fn the_result_does_not_depend_on_how_the_stream_is_cut() {
        let data: Vec<u8> = (0..=255_u8).cycle().take(5000).collect();
        let (whole, _) = capture(301, &[&data]);
        for chunk in [1, 2, 7, 150, 151, 299, 300, 301, 1024] {
            let pieces: Vec<&[u8]> = data.chunks(chunk).collect();
            let (content, report) = capture(301, &pieces);
            assert_eq!(content, whole, "chunks of {chunk}");
            assert_eq!(report.bytes, 5000);
        }
        // Head is the larger half of an odd limit.
        assert_eq!(&whole[..151], &data[..151]);
        assert_eq!(&whole[whole.len() - 150..], &data[5000 - 150..]);
    }

    #[test]
    fn a_zero_limit_keeps_nothing_but_still_counts() {
        let (content, report) = capture(0, &[b"abc", b"def"]);
        assert_eq!(content, b"\n[treadmill: 6 bytes omitted]\n");
        assert_eq!(report.bytes, 6);
        assert!(report.truncated);

        let (content, report) = capture(1, &[b"abc"]);
        assert_eq!(content, b"a\n[treadmill: 2 bytes omitted]\n");
        assert!(report.truncated);
    }

    #[test]
    fn the_file_never_exceeds_the_limit_plus_one_marker() {
        for total in [0_usize, 1, 99, 100, 101, 10_000] {
            let data = vec![b'x'; total];
            let (content, _) = capture(100, &[&data]);
            assert!(
                content.len() <= 100 + 64,
                "{total} bytes became {}",
                content.len()
            );
        }
    }
}
