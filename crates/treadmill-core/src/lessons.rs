//! What a campaign has learned, as it is passed on to its agents.
//!
//! Every call of an agent starts from nothing. What an iteration found out
//! about the repository (how to build it, what does not work, what to
//! leave alone) reaches the next one through a file in the repository
//! that agents add to and the engine puts into every prompt.
//!
//! The file is the repository's: it changes through the change of an
//! iteration, like everything else. The engine reads it and never writes
//! it. What it does is keep the prompt from growing with the file: no
//! more than a limit is passed on, the end of the file first, because
//! lessons are added at the end.

/// How many bytes of the file are passed on when the campaign does not
/// say.
pub const DEFAULT_LEARNINGS_MAX_BYTES: usize = 16 * 1024;

/// The most a campaign can ask for.
pub const MAX_LEARNINGS_MAX_BYTES: usize = 256 * 1024;

/// The part of the lessons that goes into a prompt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Lessons {
    /// The text that is passed on. Empty when there are no lessons.
    pub text: String,
    /// How long the file is, in bytes, when that is more than is passed
    /// on.
    pub cut_from: Option<usize>,
}

impl Lessons {
    /// The lessons in `file`, of which at most `max_bytes` are passed on.
    ///
    /// A file that is longer is cut at its start, at the beginning of a
    /// line: what was learned last is what is kept. A file of which no
    /// whole line fits gives its last bytes.
    #[must_use]
    pub fn of(file: &str, max_bytes: usize) -> Self {
        let whole = file.trim();
        if whole.len() <= max_bytes {
            return Self {
                text: whole.to_owned(),
                cut_from: None,
            };
        }
        let mut start = whole.len() - max_bytes;
        while !whole.is_char_boundary(start) {
            start += 1;
        }
        let end = &whole[start..];
        // The first line of what is left is torn, unless the cut fell on
        // the start of one.
        let torn = start > 0 && !whole[..start].ends_with('\n');
        let text = match end.split_once('\n') {
            Some((_, rest)) if torn && !rest.trim().is_empty() => rest,
            _ => end,
        };
        Self {
            text: text.trim().to_owned(),
            cut_from: Some(whole.len()),
        }
    }

    /// The lessons of a file of `file_bytes` bytes of which only the `end`
    /// was read. When that is not the whole file, its first line is taken
    /// to be torn, and the length that is reported is the file's.
    #[must_use]
    pub fn of_end(end: &str, file_bytes: u64, max_bytes: usize) -> Self {
        let whole = u64::try_from(end.len()).is_ok_and(|read| read >= file_bytes);
        if whole {
            return Self::of(end, max_bytes);
        }
        let rest = end.split_once('\n').map_or(end, |(_, rest)| rest);
        let mut lessons = Self::of(rest, max_bytes);
        lessons.cut_from = Some(usize::try_from(file_bytes).unwrap_or(usize::MAX));
        lessons
    }

    /// The lessons as an agent is told them. `path` is where the file is
    /// in the repository, and `max_bytes` what was passed to
    /// [`of`](Self::of).
    #[must_use]
    pub fn describe(&self, path: &str, max_bytes: usize) -> String {
        match self.cut_from {
            _ if self.text.is_empty() => {
                format!("(`{path}` has no lessons yet.)")
            }
            None => self.text.clone(),
            Some(length) => format!(
                "(`{path}` is {length} bytes long, and no more than {max_bytes} are passed on. \
                 What follows is its end. Whoever looks back on an iteration is asked to make \
                 the file shorter.)\n\n{}",
                self.text
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_within_the_limit_is_passed_on_whole() {
        let lessons = Lessons::of(
            "\n- Run the tests with --locked.\n- Mind the cache.\n\n",
            100,
        );
        assert_eq!(
            lessons.text,
            "- Run the tests with --locked.\n- Mind the cache."
        );
        assert_eq!(lessons.cut_from, None);
        assert_eq!(lessons.describe("L.md", 100), lessons.text);
    }

    #[test]
    fn the_end_of_a_file_too_long_to_read_whole_still_gives_its_last_lessons() {
        // Read whole: the same as `of`.
        let whole = "- one\n- two\n";
        assert_eq!(
            Lessons::of_end(whole, whole.len() as u64, 100),
            Lessons::of(whole, 100)
        );
        // Only the end was read, and it begins in the middle of a line.
        let lessons = Lessons::of_end("rn line\n- newer\n- newest\n", 1_000_000, 100);
        assert_eq!(lessons.text, "- newer\n- newest");
        assert_eq!(lessons.cut_from, Some(1_000_000));
        assert!(
            lessons
                .describe("L.md", 100)
                .starts_with("(`L.md` is 1000000 bytes long, and no more than 100 are passed on."),
        );
        // What was read is cut again when it is still too long.
        let lessons = Lessons::of_end("rn line\n- newer\n- newest\n", 1_000_000, 10);
        assert_eq!(lessons.text, "- newest");
        assert_eq!(lessons.cut_from, Some(1_000_000));
    }

    #[test]
    fn no_file_and_an_empty_file_are_no_lessons() {
        for file in ["", "  \n\n"] {
            let lessons = Lessons::of(file, 100);
            assert_eq!(lessons.text, "");
            assert_eq!(lessons.cut_from, None);
            assert_eq!(
                lessons.describe(".treadmill/LEARNINGS.md", 100),
                "(`.treadmill/LEARNINGS.md` has no lessons yet.)"
            );
        }
    }

    #[test]
    fn a_file_over_the_limit_gives_its_last_whole_lines() {
        let file = "- one\n- two\n- three\n- four\n";
        // The limit falls inside "- two".
        let lessons = Lessons::of(file, 17);
        assert_eq!(lessons.text, "- three\n- four");
        assert_eq!(lessons.cut_from, Some(26));
        let told = lessons.describe("L.md", 17);
        assert!(
            told.starts_with("(`L.md` is 26 bytes long, and no more than 17"),
            "{told}"
        );
        assert!(told.ends_with("- three\n- four"), "{told}");

        // A cut that falls on the start of a line tears nothing.
        let lessons = Lessons::of(file, 14);
        assert_eq!(lessons.text, "- three\n- four");
    }

    #[test]
    fn one_line_that_is_too_long_gives_its_end() {
        let lessons = Lessons::of(&"x".repeat(50), 10);
        assert_eq!(lessons.text, "x".repeat(10));
        assert_eq!(lessons.cut_from, Some(50));
    }

    #[test]
    fn a_cut_never_falls_inside_a_character() {
        let file = "가나다라마바사";
        for max in 1..file.len() {
            let lessons = Lessons::of(file, max);
            assert!(lessons.text.len() <= max, "{max}");
            assert!(file.ends_with(&lessons.text), "{max}");
        }
    }
}
