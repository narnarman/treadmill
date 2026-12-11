//! The mirror of the journal: a copy on a branch at the remote.
//!
//! The journal in the state directory is the only thing a campaign cannot
//! do without, and it is on one disk. The mirror puts a copy of it where
//! the code is: on a branch of its own at the remote, with a history of its
//! own, apart from the code. A campaign whose machine is lost is taken up
//! somewhere else from that copy ([`Mirror::restore`]).
//!
//! # What the branch holds
//!
//! A commit of the branch is a journal directory: files that are named and
//! built like segment files, which, put into an empty directory, are a
//! journal that can be opened. They are cut differently from the files in
//! the state directory, because a journal grows at its end and git keeps
//! whole files:
//!
//! * a segment the journal has finished with is kept **whole**, once;
//! * the segment it is still writing to is kept **in pieces**, one per
//!   push, each holding the records that were new at that push.
//!
//! So a push adds one small file, and no file that is on the branch ever
//! changes. When a segment is finished, its pieces make way for the whole
//! file.
//!
//! # The mirror only moves forward
//!
//! A push is a fast-forward or it does not happen. Before anything is
//! written, the last record of the mirror is looked up in the journal: it
//! has to be there, under the same number, with the same hash. The chain of
//! hashes makes that one comparison stand for every record before it. When
//! it fails, the mirror holds records this journal does not have: somebody
//! else has continued the campaign from the mirror, or this journal lost
//! its end. Either way two histories exist, and the engine must not add to
//! one of them as if it were the only one ([`Mirrored::Diverged`]).
//!
//! Nothing here keeps state of its own. Every call starts from what the
//! remote has and what the journal holds, so a call that was cut off is
//! simply made again.
//!
//! # What is pushed is looked through first
//!
//! The copy is as readable as the repository is. Every byte that is about
//! to be stored for a push goes through the same search for credentials as
//! a change does ([`treadmill_core::scan_secrets`]), and one finding stops
//! the push ([`MirrorError::Credential`]). The engine keeps credentials
//! out of what it records in the first place; this is the look at the door
//! for what got in some other way.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use treadmill_core::scan_secrets;
use treadmill_git::{Git, Oid, StoredFile};
use treadmill_ledger::{
    Head, SegmentFile, find_record, last_record_in, segment_file_name, segment_files,
    segment_first_seq, verify, write_atomic,
};

/// A journal, the repository to push it from, and the branch it goes to.
#[derive(Clone, Copy, Debug)]
pub struct Mirror<'a> {
    /// Git, set up for the campaign's remote.
    pub git: &'a Git,
    /// The engine's own repository.
    pub repo: &'a Path,
    /// The name of the remote in that repository.
    pub remote: &'a str,
    /// The branch of the remote that holds the mirror.
    pub branch: &'a str,
    /// The directory of the journal.
    pub ledger: &'a Path,
    /// A directory for files that live for one call.
    pub scratch: &'a Path,
    /// Values the engine was trusted with. Like anything that has the
    /// shape of a credential, they are not pushed.
    pub known_secrets: &'a [&'a [u8]],
}

/// What the remote's copy is, measured against the journal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Standing {
    /// The remote has no such branch.
    Absent,
    /// The branch holds the beginning of this journal, or all of it.
    Ours {
        /// The commit the branch is at.
        commit: Oid,
        /// The last record it holds. `None` for a copy without records.
        head: Option<Head>,
        /// Its files.
        files: Vec<StoredFile>,
    },
    /// The branch holds something this journal is not a continuation of.
    Diverged {
        /// What was found, for a person.
        detail: String,
    },
}

/// What a call to [`Mirror::publish`] came to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Mirrored {
    /// The remote already had every record.
    UpToDate {
        /// The number of the last record, 0 for an empty journal.
        head_seq: u64,
    },
    /// The branch was moved forward.
    Published {
        /// The commit it is at now.
        commit: Oid,
        /// The number of the last record it holds.
        head_seq: u64,
    },
    /// Nothing was pushed: the branch holds something this journal is not a
    /// continuation of.
    Diverged {
        /// What was found, for a person.
        detail: String,
    },
}

/// A journal that was brought back from its mirror.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Restored {
    /// The commit of the mirror branch it was read from.
    pub commit: Oid,
    /// Its last record. `None` for a mirror without records.
    pub head: Option<Head>,
    /// How many records it holds.
    pub records: u64,
    /// How many files it came in.
    pub files: usize,
}

/// Why the mirror could not be looked at, written or read back.
#[derive(Debug, thiserror::Error)]
pub enum MirrorError {
    /// Git failed, or the remote could not be reached.
    #[error(transparent)]
    Git(#[from] treadmill_git::Error),
    /// The journal could not be read.
    #[error(transparent)]
    Ledger(#[from] treadmill_ledger::Error),
    /// A file could not be read or written.
    #[error("{what} {}: {source}", path.display())]
    Io {
        /// What was being done.
        what: &'static str,
        /// The file or directory.
        path: PathBuf,
        /// Why.
        #[source]
        source: io::Error,
    },
    /// The journal changed under the call, or is not what its file names
    /// say.
    #[error("the journal in {} is not as it was a moment ago: {what}", path.display())]
    Unsteady {
        /// The journal directory.
        path: PathBuf,
        /// What did not fit.
        what: String,
    },
    /// The remote has no branch to restore from.
    #[error("the remote has no branch {0}; there is no mirror to restore from")]
    NoMirror(String),
    /// The branch does not hold a journal.
    #[error("the branch {branch} at the remote does not hold a journal: {detail}")]
    NotAJournal {
        /// The branch.
        branch: String,
        /// What was found.
        detail: String,
    },
    /// The journal holds something that must not be pushed.
    #[error(
        "record {record} of the journal holds something shaped like a credential ({rule}), and \
         nothing was pushed. The copy cannot move past that record. Take the credential out of \
         use; then keep no copy ([ledger] mirror = \"none\"), or start a new campaign in a new \
         state directory"
    )]
    Credential {
        /// The number of the record.
        record: u64,
        /// The rule that matched.
        rule: &'static str,
    },
    /// The branch is not one the engine may write to.
    #[error("the branch {0} is not one of the engine's own; the journal is not pushed to it")]
    NotOwned(String),
    /// The branch holds a journal, and the caller would not have it.
    #[error("the journal on the branch {branch} at the remote was not put in place: {reason}")]
    Refused {
        /// The branch.
        branch: String,
        /// What the caller had against it.
        reason: String,
    },
    /// The place to restore to is taken.
    #[error(
        "{} already holds files; a journal is only restored into a directory that has none",
        .0.display()
    )]
    Occupied(PathBuf),
}

/// What goes into the next commit of the mirror.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Plan {
    /// The files of the commit, in order, without the new piece.
    files: Vec<Entry>,
    /// The piece that holds what is new in the segment being written to.
    piece: Option<Piece>,
}

/// One file of the next commit.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Entry {
    /// A file the mirror has already, as it is.
    Kept {
        /// Its name.
        name: String,
        /// Its content.
        blob: Oid,
    },
    /// A finished segment of the journal, to be stored whole.
    Whole {
        /// The name of the segment file.
        name: String,
        /// The segment file.
        path: PathBuf,
    },
}

/// The records of the open segment that the mirror does not have yet.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Piece {
    /// The number of the first record of the piece, which names its file.
    first_seq: u64,
    /// The segment file the records are in.
    segment: PathBuf,
    /// The record the piece begins after. `None` when it begins where the
    /// segment file begins.
    after: Option<u64>,
}

/// Decides what the next commit holds: `segments` are the journal's files,
/// `kept` the mirror's, and `mirrored` the number of the mirror's last
/// record.
///
/// Finished segments go in whole. A file the mirror has under the same
/// name with the same length is that segment already, because the mirror
/// was found to be the beginning of this journal before this is called.
/// For the segment that is still written to, the pieces the mirror has stay
/// and one more follows them.
fn plan(segments: &[SegmentFile], kept: &[StoredFile], mirrored: Option<u64>) -> Plan {
    let Some((open, finished)) = segments.split_last() else {
        return Plan {
            files: Vec::new(),
            piece: None,
        };
    };
    let mut files = Vec::with_capacity(kept.len() + 1);
    for segment in finished {
        let name = segment_file_name(segment.first_seq);
        files.push(
            match kept
                .iter()
                .find(|file| file.name == name && file.size == segment.len)
            {
                Some(file) => Entry::Kept {
                    name,
                    blob: file.blob.clone(),
                },
                None => Entry::Whole {
                    name,
                    path: segment.path.clone(),
                },
            },
        );
    }
    for file in kept {
        if segment_first_seq(&file.name).is_some_and(|first| first >= open.first_seq) {
            files.push(Entry::Kept {
                name: file.name.clone(),
                blob: file.blob.clone(),
            });
        }
    }
    let first_seq = (mirrored.unwrap_or(0) + 1).max(open.first_seq);
    Plan {
        files,
        piece: Some(Piece {
            first_seq,
            segment: open.path.clone(),
            after: (first_seq > open.first_seq).then(|| first_seq - 1),
        }),
    }
}

impl Mirror<'_> {
    fn io(what: &'static str, path: &Path) -> impl FnOnce(io::Error) -> MirrorError {
        let path = path.to_owned();
        move |source| MirrorError::Io { what, path, source }
    }

    /// The files of `commit`, or what is wrong with them as the files of a
    /// journal.
    fn journal_files(&self, commit: &Oid) -> Result<Result<Vec<StoredFile>, String>, MirrorError> {
        let files = match self.git.stored_files(self.repo, commit) {
            Ok(files) => files,
            Err(treadmill_git::Error::Unexpected { .. }) => {
                return Ok(Err(
                    "it holds something other than the files of a journal".to_owned()
                ));
            }
            Err(other) => return Err(other.into()),
        };
        if let Some(odd) = files
            .iter()
            .find(|file| segment_first_seq(&file.name).is_none())
        {
            return Ok(Err(format!(
                "its file {} is not a file of a journal",
                odd.name
            )));
        }
        Ok(Ok(files))
    }

    /// Asks the remote for the mirror and holds it against the journal.
    ///
    /// Nothing is written at the remote or in the journal.
    ///
    /// # Errors
    ///
    /// Returns an error when the remote cannot be reached, git fails or the
    /// journal cannot be read. A mirror that does not fit the journal is
    /// not an error: it is [`Standing::Diverged`].
    pub fn look(&self) -> Result<Standing, MirrorError> {
        let Some(commit) = self.git.fetch_branch(self.repo, self.remote, self.branch)? else {
            return Ok(Standing::Absent);
        };
        let diverged = |detail: String| {
            Ok(Standing::Diverged {
                detail: format!(
                    "the branch {} at the remote is not a copy of this journal: {detail}",
                    self.branch
                ),
            })
        };
        let files = match self.journal_files(&commit)? {
            Ok(files) => files,
            Err(detail) => return diverged(detail),
        };
        let Some(last) = files.last() else {
            return Ok(Standing::Ours {
                commit,
                head: None,
                files,
            });
        };
        let bytes = self.git.stored_content(self.repo, &last.blob)?;
        let Some(head) = last_record_in(&bytes) else {
            return diverged(format!("its file {} does not end in a record", last.name));
        };
        match find_record(self.ledger, head.seq)? {
            None => diverged(format!(
                "it ends at record {}, which this journal does not reach. The campaign was \
                 continued somewhere else, or this journal lost its end",
                head.seq
            )),
            Some(found) if found.head.hash != head.hash => diverged(format!(
                "its record {} is not this journal's record {}. Two histories of the campaign \
                 exist",
                head.seq, head.seq
            )),
            Some(_) => Ok(Standing::Ours {
                commit,
                head: Some(head),
                files,
            }),
        }
    }

    /// Fails when `bytes`, the records from number `first_seq` on, hold
    /// something that must not be pushed.
    fn clean(&self, bytes: &[u8], first_seq: u64) -> Result<(), MirrorError> {
        match scan_secrets(bytes, self.known_secrets).first() {
            None => Ok(()),
            // One record is one line.
            Some(finding) => Err(MirrorError::Credential {
                record: first_seq + finding.line.saturating_sub(1),
                rule: finding.rule,
            }),
        }
    }

    /// The records of the open segment that come after `piece.after`, up to
    /// the last one that is complete. Empty when there are none.
    fn new_records(&self, piece: &Piece) -> Result<Vec<u8>, MirrorError> {
        let unsteady = |what: String| MirrorError::Unsteady {
            path: self.ledger.to_owned(),
            what,
        };
        let start = match piece.after {
            None => 0,
            Some(seq) => {
                let found = find_record(self.ledger, seq)?
                    .ok_or_else(|| unsteady(format!("record {seq} is gone")))?;
                if found.segment != piece.segment {
                    return Err(unsteady(format!(
                        "record {seq} is not in the file {}",
                        piece.segment.display()
                    )));
                }
                usize::try_from(found.end).unwrap_or(usize::MAX)
            }
        };
        let bytes = fs::read(&piece.segment).map_err(Self::io("cannot read", &piece.segment))?;
        // A line that is being written right now is not a record yet.
        let end = bytes
            .iter()
            .rposition(|byte| *byte == b'\n')
            .map_or(0, |newline| newline + 1);
        Ok(bytes.get(start..end).unwrap_or_default().to_vec())
    }

    /// Brings the mirror up to the end of the journal.
    ///
    /// The remote branch is created or moved forward by one commit. When it
    /// has every record already, nothing is sent. Safe to repeat, and safe
    /// to cut off anywhere: the next call starts from what the remote has.
    ///
    /// # Errors
    ///
    /// Returns an error when the remote cannot be reached, git fails or the
    /// journal cannot be read, [`MirrorError::Credential`] when what would
    /// be pushed holds something shaped like one, and
    /// [`MirrorError::NotOwned`] for a branch outside the engine's own. A mirror that does not fit the journal is
    /// not an error: it is [`Mirrored::Diverged`], and nothing was pushed.
    pub fn publish(&self) -> Result<Mirrored, MirrorError> {
        // The one push in the engine that names its branch from the
        // configuration: it stays among the branches the engine owns.
        if !self.git.owns(self.branch) {
            return Err(MirrorError::NotOwned(self.branch.to_owned()));
        }
        let (parent, head, kept) = match self.look()? {
            Standing::Diverged { detail } => return Ok(Mirrored::Diverged { detail }),
            Standing::Absent => (None, None, Vec::new()),
            Standing::Ours {
                commit,
                head,
                files,
            } => (Some(commit), head, files),
        };
        let mirrored = head.map_or(0, |head| head.seq);
        let segments = segment_files(self.ledger)?;
        // Record numbers have no gaps: the segments the journal has
        // finished with end one record before the open one begins.
        let finished_through = segments
            .last()
            .map_or(0, |open| open.first_seq.saturating_sub(1));
        let plan = plan(&segments, &kept, head.map(|head| head.seq));

        let mut files: Vec<(String, Oid)> = Vec::with_capacity(plan.files.len() + 1);
        for entry in plan.files {
            files.push(match entry {
                Entry::Kept { name, blob } => (name, blob),
                Entry::Whole { name, path } => {
                    let bytes = fs::read(&path).map_err(Self::io("cannot read", &path))?;
                    self.clean(&bytes, segment_first_seq(&name).unwrap_or(1))?;
                    let blob = self.git.store_file(self.repo, &path)?;
                    (name, blob)
                }
            });
        }
        let mut head_seq = mirrored.max(finished_through);
        if let Some(piece) = &plan.piece {
            let bytes = self.new_records(piece)?;
            if let Some(last) = last_record_in(&bytes) {
                self.clean(&bytes, piece.first_seq)?;
                fs::create_dir_all(self.scratch)
                    .map_err(Self::io("cannot create", self.scratch))?;
                let file =
                    self.scratch
                        .join(format!("mirror-{}-{}", std::process::id(), piece.first_seq));
                fs::write(&file, &bytes).map_err(Self::io("cannot write", &file))?;
                let stored = self.git.store_file(self.repo, &file);
                let _ = fs::remove_file(&file);
                files.push((segment_file_name(piece.first_seq), stored?));
                head_seq = last.seq;
            }
        }
        files.sort_by(|one, other| one.0.cmp(&other.0));

        let same = parent.is_some()
            && files.len() == kept.len()
            && files
                .iter()
                .zip(&kept)
                .all(|(new, old)| new.0 == old.name && new.1 == old.blob);
        if same {
            return Ok(Mirrored::UpToDate { head_seq: mirrored });
        }
        if parent.is_none() && files.is_empty() {
            // A journal without a record: nothing to keep a copy of.
            return Ok(Mirrored::UpToDate { head_seq: 0 });
        }

        let message = format!("Mirror the journal up to record {head_seq}\n");
        let commit = self
            .git
            .commit_files(self.repo, &files, parent.as_ref(), &message)?;
        match self
            .git
            .advance_remote_branch(self.repo, self.remote, self.branch, &commit)
        {
            Ok(_) => Ok(Mirrored::Published { commit, head_seq }),
            // Somebody moved the branch between the look and the push.
            Err(treadmill_git::Error::NonFastForward { .. }) => Ok(Mirrored::Diverged {
                detail: format!(
                    "the branch {} at the remote was written to by somebody else while this \
                     journal was being pushed to it",
                    self.branch
                ),
            }),
            Err(other) => Err(other.into()),
        }
    }

    /// Reads the mirror back into `ledger`, which must not hold a journal,
    /// and verifies it.
    ///
    /// The files are written next to the directory first and moved into
    /// place when every one of them is there and the chain of records is
    /// sound, so a restore that is cut off leaves no half a journal where a
    /// journal is looked for. Before the move, `accept` is shown the
    /// directory with the verified journal; when it returns a reason not
    /// to take it, nothing is put in place.
    ///
    /// # Errors
    ///
    /// Returns [`MirrorError::NoMirror`] when the remote has no such
    /// branch, [`MirrorError::NotAJournal`] when the branch holds something
    /// else or a journal that does not verify, [`MirrorError::Refused`]
    /// when `accept` would not have it, [`MirrorError::Occupied`] when the
    /// directory holds files, and an error when the remote cannot be
    /// reached, git fails or a file cannot be written.
    pub fn restore(
        &self,
        accept: impl FnOnce(&Path) -> Result<(), String>,
    ) -> Result<Restored, MirrorError> {
        let not_a_journal = |detail: String| MirrorError::NotAJournal {
            branch: self.branch.to_owned(),
            detail,
        };
        let commit = self
            .git
            .fetch_branch(self.repo, self.remote, self.branch)?
            .ok_or_else(|| MirrorError::NoMirror(self.branch.to_owned()))?;
        let files = self.journal_files(&commit)?.map_err(not_a_journal)?;

        match fs::read_dir(self.ledger) {
            Ok(mut entries) => {
                if entries.next().is_some() {
                    return Err(MirrorError::Occupied(self.ledger.to_owned()));
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(Self::io("cannot look into", self.ledger)(error)),
        }

        let mut name = self
            .ledger
            .file_name()
            .map(std::ffi::OsStr::to_os_string)
            .unwrap_or_default();
        name.push(".restoring");
        let staging = self.ledger.with_file_name(name);
        // What an earlier restore left when it was cut off.
        match fs::remove_dir_all(&staging) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(Self::io("cannot remove", &staging)(error)),
        }
        fs::create_dir_all(&staging).map_err(Self::io("cannot create", &staging))?;
        let filled = (|| {
            for file in &files {
                let bytes = self.git.stored_content(self.repo, &file.blob)?;
                let path = staging.join(&file.name);
                write_atomic(&path, &bytes).map_err(Self::io("cannot write", &path))?;
            }
            let report = verify(&staging).map_err(|error| not_a_journal(error.to_string()))?;
            if report.torn_tail.is_some() {
                return Err(not_a_journal(
                    "its last file ends in the middle of a record".to_owned(),
                ));
            }
            accept(&staging).map_err(|reason| MirrorError::Refused {
                branch: self.branch.to_owned(),
                reason,
            })?;
            Ok(report)
        })();
        let report = match filled {
            Ok(report) => report,
            Err(error) => {
                let _ = fs::remove_dir_all(&staging);
                return Err(error);
            }
        };
        // An empty directory in the way is replaced; anything else was
        // refused above.
        match fs::remove_dir(self.ledger) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(Self::io("cannot remove", self.ledger)(error)),
        }
        fs::rename(&staging, self.ledger).map_err(Self::io("cannot move into place", &staging))?;
        Ok(Restored {
            commit,
            head: report.head,
            records: report.records,
            files: files.len(),
        })
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "test code")]

    use super::*;

    fn segment(first_seq: u64, len: u64) -> SegmentFile {
        SegmentFile {
            first_seq,
            path: PathBuf::from(format!("/ledger/{}", segment_file_name(first_seq))),
            len,
        }
    }

    fn blob(n: u8) -> Oid {
        format!("{n:02x}").repeat(20).parse().unwrap()
    }

    fn kept(first_seq: u64, size: u64, n: u8) -> StoredFile {
        StoredFile {
            name: segment_file_name(first_seq),
            blob: blob(n),
            size,
        }
    }

    /// The files of a plan as `(first record, where it comes from)`, and
    /// its new piece as `(first record, the mirrored record before it)`.
    type Shape = (Vec<(u64, &'static str)>, Option<(u64, Option<u64>)>);

    fn shape(plan: &Plan) -> Shape {
        let files = plan
            .files
            .iter()
            .map(|entry| match entry {
                Entry::Kept { name, .. } => (segment_first_seq(name).unwrap(), "kept"),
                Entry::Whole { name, .. } => (segment_first_seq(name).unwrap(), "whole"),
            })
            .collect();
        let piece = plan
            .piece
            .as_ref()
            .map(|piece| (piece.first_seq, piece.after));
        (files, piece)
    }

    #[test]
    fn a_journal_without_files_has_nothing_to_mirror() {
        assert_eq!(shape(&plan(&[], &[], None)), (vec![], None));
    }

    #[test]
    fn the_first_push_holds_the_open_segment_from_its_start() {
        let plan = plan(&[segment(1, 500)], &[], None);
        assert_eq!(shape(&plan), (vec![], Some((1, None))));
    }

    #[test]
    fn a_later_push_adds_a_piece_after_the_last_mirrored_record() {
        // The mirror has records 1 to 40 in two pieces.
        let mirror = [kept(1, 300, 1), kept(26, 200, 2)];
        let plan = plan(&[segment(1, 900)], &mirror, Some(40));
        assert_eq!(
            shape(&plan),
            (vec![(1, "kept"), (26, "kept")], Some((41, Some(40))))
        );
    }

    #[test]
    fn a_finished_segment_replaces_its_pieces_with_the_whole_file() {
        // Since the last push the journal finished its first segment, which
        // ends at record 59, and began one with record 60.
        let mirror = [kept(1, 300, 1), kept(26, 200, 2)];
        let plan = plan(&[segment(1, 1000), segment(60, 100)], &mirror, Some(40));
        assert_eq!(shape(&plan), (vec![(1, "whole")], Some((60, None))));
        assert!(matches!(
            &plan.files[0],
            Entry::Whole { path, .. } if path == Path::new("/ledger/journal-00000000000000000001.jsonl")
        ));
    }

    #[test]
    fn a_whole_segment_the_mirror_has_is_not_stored_again() {
        let mirror = [kept(1, 1000, 1), kept(60, 100, 2), kept(70, 50, 3)];
        let plan = plan(&[segment(1, 1000), segment(60, 400)], &mirror, Some(75));
        assert_eq!(
            shape(&plan),
            (
                vec![(1, "kept"), (60, "kept"), (70, "kept")],
                Some((76, Some(75)))
            )
        );
    }

    #[test]
    fn a_restored_journal_keeps_the_pieces_it_came_in() {
        // The journal was restored from the mirror, so its files are the
        // mirror's: every piece is a segment of its own, and the last one
        // is written to.
        let mirror = [kept(1, 1000, 1), kept(60, 100, 2), kept(70, 50, 3)];
        let segments = [segment(1, 1000), segment(60, 100), segment(70, 90)];
        let plan = plan(&segments, &mirror, Some(75));
        assert_eq!(
            shape(&plan),
            (
                vec![(1, "kept"), (60, "kept"), (70, "kept")],
                Some((76, Some(75)))
            )
        );
    }
}
