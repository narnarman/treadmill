//! Log levels for the system journal.
//!
//! When standard error is a stream into the journal, each message is
//! given the prefix the journal reads a level from (`<4>` and the like,
//! as `sd-daemon(3)` describes them), so that `journalctl -p warning`
//! finds what needs a person. Anywhere else nothing is added: a terminal,
//! a pipe and a file get the lines as they are.
//!
//! systemd says which stream is the journal's in `JOURNAL_STREAM`, as the
//! device and inode numbers of the stream. Comparing them with what
//! standard error is tells a service's own stderr from one that was
//! redirected further down, as the manual asks for.

use std::os::unix::fs::MetadataExt as _;

/// The variable systemd sets for a service whose output goes to the journal.
pub(crate) const STREAM_ENV: &str = "JOURNAL_STREAM";

/// What a message is, in the journal's terms.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Level {
    /// The command, or a tick of the engine that stays, failed: `err`.
    Error,
    /// Something a person should look at: `warning`.
    Warning,
    /// Everything else the engine says about its work: `info`.
    Info,
}

impl Level {
    /// The level of a notice: a warning when it says it is one.
    pub(crate) fn of_notice(text: &str) -> Self {
        if text.starts_with("warning:") {
            Self::Warning
        } else {
            Self::Info
        }
    }

    /// What goes in front of a line at this level, or nothing when the
    /// output is not the journal's.
    pub(crate) const fn prefix(self, leveled: bool) -> &'static str {
        match (leveled, self) {
            (false, _) => "",
            (true, Self::Error) => "<3>",
            (true, Self::Warning) => "<4>",
            (true, Self::Info) => "<6>",
        }
    }
}

/// True when `stream` (the value of `JOURNAL_STREAM`) names the file with
/// these device and inode numbers.
pub(crate) fn names(stream: &str, device: u64, inode: u64) -> bool {
    stream
        .split_once(':')
        .is_some_and(|(dev, ino)| dev.parse() == Ok(device) && ino.parse() == Ok(inode))
}

/// True when this process's standard error is the journal's stream.
pub(crate) fn stderr_is_the_journal() -> bool {
    let Some(stream) = std::env::var_os(STREAM_ENV) else {
        return false;
    };
    let Some(stream) = stream.to_str() else {
        return false;
    };
    // The link in /proc resolves to the open file itself, whatever it is.
    std::fs::metadata("/proc/self/fd/2").is_ok_and(|meta| names(stream, meta.dev(), meta.ino()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stream_is_named_by_its_device_and_inode() {
        assert!(names("8:1234", 8, 1234));
        assert!(!names("8:1234", 8, 1235));
        assert!(!names("9:1234", 8, 1234));
        for unreadable in ["", "8", "8:", ":1234", "8:1234:5", "a:b", "8:-1"] {
            assert!(!names(unreadable, 8, 1234), "{unreadable}");
        }
    }

    #[test]
    fn a_level_is_written_only_for_the_journal() {
        assert_eq!(
            Level::of_notice("warning: no budget is set"),
            Level::Warning
        );
        assert_eq!(Level::of_notice("the campaign is paused"), Level::Info);
        assert_eq!(Level::Warning.prefix(true), "<4>");
        assert_eq!(Level::Error.prefix(true), "<3>");
        assert_eq!(Level::Info.prefix(true), "<6>");
        for level in [Level::Error, Level::Warning, Level::Info] {
            assert_eq!(level.prefix(false), "");
        }
    }
}
