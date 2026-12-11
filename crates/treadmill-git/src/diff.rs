//! What changed between two commits, as numbers and paths.
//!
//! The merge policy decides on this: how large a change is, which paths it
//! touches, whether it carries anything that is not an ordinary file. The
//! content of the change is not read here.

use std::path::Path;

use crate::error::Error;
use crate::name::Oid;
use crate::run::{Git, Reach};

/// How a path changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ChangeKind {
    /// The path is new.
    Added,
    /// The path is gone.
    Deleted,
    /// The content or the permissions changed.
    Modified,
    /// The path changed what it is: a file became a symbolic link, for
    /// instance.
    TypeChanged,
}

/// What kind of thing a path is in one of the two commits.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum EntryKind {
    /// Not there.
    Absent,
    /// An ordinary file, executable or not.
    File,
    /// A symbolic link.
    Symlink,
    /// A commit of another repository (a submodule, or a repository that was
    /// created or cloned inside the working tree). Its content is not part
    /// of the change at all.
    Gitlink,
    /// Something else.
    Other,
}

impl EntryKind {
    fn of_mode(mode: u32) -> Self {
        match mode {
            0 => Self::Absent,
            0o100_644 | 0o100_755 | 0o100_664 => Self::File,
            0o120_000 => Self::Symlink,
            0o160_000 => Self::Gitlink,
            _ => Self::Other,
        }
    }
}

/// One changed path.
///
/// A rename shows up as two entries, a deletion and an addition, so that a
/// check on paths sees both the old and the new one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileChange {
    /// The path, relative to the repository root. Bytes that are not UTF-8
    /// are replaced.
    pub path: String,
    /// How it changed.
    pub kind: ChangeKind,
    /// What it was before.
    pub before: EntryKind,
    /// What it is now.
    pub after: EntryKind,
    /// Lines added and deleted; `None` for content that git treats as
    /// binary and for gitlinks.
    pub lines: Option<(u64, u64)>,
    /// True when the file became executable or stopped being so.
    pub mode_changed: bool,
}

/// Everything that changed between two commits, sorted by path.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DiffSummary {
    /// The changed paths.
    pub files: Vec<FileChange>,
}

impl DiffSummary {
    /// True when the two commits have the same content.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    /// Lines added, over all text files.
    #[must_use]
    pub fn added_lines(&self) -> u64 {
        self.files
            .iter()
            .filter_map(|file| file.lines)
            .fold(0, |sum, (added, _)| sum.saturating_add(added))
    }

    /// Lines deleted, over all text files.
    #[must_use]
    pub fn deleted_lines(&self) -> u64 {
        self.files
            .iter()
            .filter_map(|file| file.lines)
            .fold(0, |sum, (_, deleted)| sum.saturating_add(deleted))
    }

    /// The changed paths whose line counts are unknown: binary files and
    /// gitlinks.
    pub fn uncounted(&self) -> impl Iterator<Item = &FileChange> {
        self.files.iter().filter(|file| file.lines.is_none())
    }
}

/// The fields of one `--raw` record ahead of its path.
struct RawEntry {
    old_mode: u32,
    new_mode: u32,
    status: u8,
}

/// Reads `:100644 100755 <oid> <oid> M`.
fn parse_raw(token: &[u8]) -> Option<RawEntry> {
    let text = std::str::from_utf8(token.strip_prefix(b":")?).ok()?;
    let mut fields = text.split(' ');
    let old_mode = u32::from_str_radix(fields.next()?, 8).ok()?;
    let new_mode = u32::from_str_radix(fields.next()?, 8).ok()?;
    let _old_oid = fields.next()?;
    let _new_oid = fields.next()?;
    let status = fields.next()?;
    if fields.next().is_some() || status.is_empty() {
        return None;
    }
    Some(RawEntry {
        old_mode,
        new_mode,
        status: status.as_bytes()[0],
    })
}

/// Lines added and deleted, where git counted them.
type Lines = Option<(u64, u64)>;

/// Reads `12\t3\tpath` or `-\t-\tpath`.
fn parse_numstat(token: &[u8]) -> Option<(Lines, &[u8])> {
    let mut fields = token.splitn(3, |byte| *byte == b'\t');
    let added = fields.next()?;
    let deleted = fields.next()?;
    let path = fields.next()?;
    let lines = if added == b"-" && deleted == b"-" {
        None
    } else {
        let number = |bytes: &[u8]| std::str::from_utf8(bytes).ok()?.parse::<u64>().ok();
        Some((number(added)?, number(deleted)?))
    };
    Some((lines, path))
}

/// Reads the output of `git diff --raw --numstat -z --no-renames`.
///
/// The output is a list of tokens that end in NUL. A raw record is two
/// tokens, the fields and the path; a numstat record is one. Raw fields
/// start with a colon, which a numstat record cannot.
fn parse(output: &[u8]) -> Option<DiffSummary> {
    let mut files: Vec<FileChange> = Vec::new();
    let mut counts: Vec<(String, Lines)> = Vec::new();

    let mut tokens = output.split(|byte| *byte == 0);
    while let Some(token) = tokens.next() {
        if token.is_empty() {
            continue;
        }
        if token.starts_with(b":") {
            let entry = parse_raw(token)?;
            // A record without a path is not a record.
            let path = tokens.next().filter(|path| !path.is_empty())?;
            let path = String::from_utf8_lossy(path).into_owned();
            let (before, after) = (
                EntryKind::of_mode(entry.old_mode),
                EntryKind::of_mode(entry.new_mode),
            );
            let kind = match entry.status {
                b'A' => ChangeKind::Added,
                b'D' => ChangeKind::Deleted,
                b'M' => ChangeKind::Modified,
                b'T' => ChangeKind::TypeChanged,
                _ => return None,
            };
            files.push(FileChange {
                path,
                kind,
                before,
                after,
                lines: None,
                mode_changed: before == EntryKind::File
                    && after == EntryKind::File
                    && entry.old_mode != entry.new_mode,
            });
        } else {
            let (lines, path) = parse_numstat(token)?;
            counts.push((String::from_utf8_lossy(path).into_owned(), lines));
        }
    }

    files.sort_by(|left, right| left.path.cmp(&right.path));
    for (path, lines) in counts {
        let index = files
            .binary_search_by(|file| file.path.as_str().cmp(&path))
            .ok()?;
        let file = &mut files[index];
        // Git shows a gitlink as one line of text that names a commit. That
        // line says nothing about the size of the change behind it.
        if file.before != EntryKind::Gitlink && file.after != EntryKind::Gitlink {
            file.lines = lines;
        }
    }
    Some(DiffSummary { files })
}

impl Git {
    /// Compares the content of two commits.
    ///
    /// For "what would merging this branch change", pass the base commit the
    /// branch contains and the head of the branch.
    ///
    /// # Errors
    ///
    /// Returns an error when a commit is not in the repository or git fails.
    pub fn diff(&self, repo: &Path, from: &Oid, to: &Oid) -> Result<DiffSummary, Error> {
        let output = self.run_ok(
            repo,
            &[
                "diff",
                "--raw",
                "--numstat",
                "-z",
                "--no-renames",
                "--no-abbrev",
                // No program named by the repository's configuration or
                // attributes gets to run on the content.
                "--no-ext-diff",
                "--no-textconv",
                from.as_str(),
                to.as_str(),
                "--",
            ],
            Reach::Local,
        )?;
        parse(&output.stdout).ok_or_else(|| output.unexpected("not a list of changes"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OLD: &str = "1111111111111111111111111111111111111111";
    const NEW: &str = "2222222222222222222222222222222222222222";
    const NONE: &str = "0000000000000000000000000000000000000000";

    fn raw(
        old_mode: &str,
        new_mode: &str,
        old: &str,
        new: &str,
        status: &str,
        path: &str,
    ) -> Vec<u8> {
        format!(":{old_mode} {new_mode} {old} {new} {status}\0{path}\0").into_bytes()
    }

    fn numstat(added: &str, deleted: &str, path: &str) -> Vec<u8> {
        format!("{added}\t{deleted}\t{path}\0").into_bytes()
    }

    #[test]
    fn records_of_both_kinds_are_joined_by_path() {
        let output = [
            raw("100644", "100644", OLD, NEW, "M", "src/lib.rs"),
            raw("000000", "100644", NONE, NEW, "A", "new file.txt"),
            raw("100644", "000000", OLD, NONE, "D", "gone.txt"),
            raw("100644", "100755", OLD, OLD, "M", "run.sh"),
            raw("000000", "100644", NONE, NEW, "A", "logo.png"),
            numstat("12", "3", "src/lib.rs"),
            numstat("40", "0", "new file.txt"),
            numstat("0", "7", "gone.txt"),
            numstat("0", "0", "run.sh"),
            numstat("-", "-", "logo.png"),
        ]
        .concat();
        let summary = parse(&output).unwrap();

        let paths: Vec<&str> = summary
            .files
            .iter()
            .map(|file| file.path.as_str())
            .collect();
        assert_eq!(
            paths,
            [
                "gone.txt",
                "logo.png",
                "new file.txt",
                "run.sh",
                "src/lib.rs"
            ]
        );
        assert_eq!(summary.added_lines(), 52);
        assert_eq!(summary.deleted_lines(), 10);

        let by_path = |path: &str| summary.files.iter().find(|file| file.path == path).unwrap();
        assert_eq!(by_path("gone.txt").kind, ChangeKind::Deleted);
        assert_eq!(by_path("gone.txt").after, EntryKind::Absent);
        assert_eq!(by_path("new file.txt").kind, ChangeKind::Added);
        assert_eq!(by_path("new file.txt").lines, Some((40, 0)));
        assert!(by_path("run.sh").mode_changed);
        assert!(!by_path("src/lib.rs").mode_changed);
        assert_eq!(by_path("logo.png").lines, None);
        let uncounted: Vec<&str> = summary.uncounted().map(|file| file.path.as_str()).collect();
        assert_eq!(uncounted, ["logo.png"]);
    }

    #[test]
    fn links_and_embedded_repositories_are_told_apart_from_files() {
        let output = [
            raw("000000", "120000", NONE, NEW, "A", "link"),
            raw("000000", "160000", NONE, NEW, "A", "vendor/lib"),
            raw("100644", "120000", OLD, NEW, "T", "was-a-file"),
            numstat("1", "0", "link"),
            numstat("1", "0", "vendor/lib"),
            numstat("1", "5", "was-a-file"),
        ]
        .concat();
        let summary = parse(&output).unwrap();
        let by_path = |path: &str| summary.files.iter().find(|file| file.path == path).unwrap();
        assert_eq!(by_path("link").after, EntryKind::Symlink);
        assert_eq!(by_path("link").lines, Some((1, 0)));
        assert_eq!(by_path("vendor/lib").after, EntryKind::Gitlink);
        // The one line git counts for the pointer is not kept.
        assert_eq!(by_path("vendor/lib").lines, None);
        assert_eq!(summary.added_lines(), 2);
        assert_eq!(by_path("was-a-file").kind, ChangeKind::TypeChanged);
        assert_eq!(by_path("was-a-file").before, EntryKind::File);
        assert!(!by_path("was-a-file").mode_changed);
    }

    #[test]
    fn odd_paths_do_not_shift_the_records() {
        // A path may hold tabs, colons, line breaks and bytes that are not
        // UTF-8. Only NUL ends it.
        let mut output = raw(
            "000000",
            "100644",
            NONE,
            NEW,
            "A",
            ":colon\tand tab\nand break",
        );
        output.extend(raw("000000", "100644", NONE, NEW, "A", "plain"));
        output.extend(b":000000 100644 ".iter());
        output.extend(format!("{NONE} {NEW} A\0").bytes());
        output.extend(b"caf\xe9\0".iter());
        output.extend(numstat("1", "0", ":colon\tand tab\nand break"));
        output.extend(numstat("2", "0", "plain"));
        output.extend(b"3\t0\tcaf\xe9\0".iter());

        let summary = parse(&output).unwrap();
        assert_eq!(summary.files.len(), 3);
        assert_eq!(summary.added_lines(), 6);
        assert!(
            summary
                .files
                .iter()
                .any(|file| file.path == ":colon\tand tab\nand break" && file.lines == Some((1, 0)))
        );
        assert!(summary.files.iter().any(|file| file.path == "caf\u{fffd}"));
    }

    #[test]
    fn no_output_means_no_change() {
        let summary = parse(b"").unwrap();
        assert!(summary.is_empty());
        assert_eq!(summary.added_lines(), 0);
    }

    #[test]
    fn output_in_another_shape_is_refused_not_guessed_at() {
        // A rename record: this crate asks for none.
        let rename = format!(":100644 100644 {OLD} {NEW} R100\0old\0new\0");
        assert!(parse(rename.as_bytes()).is_none());
        // A raw record without its path.
        assert!(parse(format!(":100644 100644 {OLD} {NEW} M\0").as_bytes()).is_none());
        // Counts for a path that has no raw record.
        assert!(parse(&numstat("1", "1", "stray")).is_none());
        // Not numbers.
        assert!(parse(b"x\ty\tpath\0").is_none());
        // Too few fields.
        assert!(parse(b"just text\0").is_none());
        assert!(parse(format!(":100644 {OLD} M\0path\0").as_bytes()).is_none());
    }
}
