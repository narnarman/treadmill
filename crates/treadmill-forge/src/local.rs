//! The forge that needs no service: changes are files, a merge is a push.
//!
//! # What is kept where
//!
//! ```text
//! <dir>/changes/<head>.json    one record per head branch ('/' written as '~')
//! <dir>/holds/<head>           present while a person holds the change
//! refs/treadmill/merge/<head>  in the engine's repository, during a merge
//! ```
//!
//! The record holds what only this forge knows: title, body, draft flag,
//! comments, and how the change ended. Everything else is read from the
//! remote each time: where the head branch is, where the base branch is and
//! whether the base contains the change. A record is therefore a note, and
//! the remote is the truth. If a person merges the branch by hand or deletes
//! it, the next look finds out.
//!
//! # How a merge survives a crash
//!
//! A merge is three steps: make the commit, push it to the base branch,
//! write "merged" into the record. The process can die between any two.
//! Before the push, the commit is pinned under a ref named after the head
//! branch. Whoever looks at the change next asks one question: is the pinned
//! commit in the base branch? If so the merge happened and only the record
//! is brought up to date. If not, nothing happened and the merge is done
//! from the start; the unused commit is forgotten.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use treadmill_failpoint::failpoint;
use treadmill_git::{Error as GitError, Git, MAX_BRANCH_LEN, Oid, is_valid_branch_name};
use treadmill_ledger::write_atomic;

use crate::{
    Change, ChangeId, ChangeSpec, ChangeState, CheckSummary, ControlSignals, Forge, ForgeError,
    MergeRequest, MergeResult,
};

/// The version of the record format this code writes and reads.
const RECORD_VERSION: u32 = 1;

/// The pin of a merge in progress is `refs/treadmill/merge/<head>`.
const PIN_PREFIX: &str = "merge/";

/// Longest comment marker, in bytes.
const MAX_MARKER_LEN: usize = 200;

/// The places inside a merge where a debug build can be made to die (see
/// the `treadmill-failpoint` crate): after the merge commit is pinned and
/// before it is pushed, and after the push and before the record says
/// "merged".
pub const MERGE_FAILPOINTS: [&str; 2] = ["forge.merge.pinned", "forge.merge.pushed"];

const HEAD_GONE: &str = "the head branch is gone from the remote";
const HEAD_EMPTY: &str = "the head branch no longer has commits of its own";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum RecordState {
    Open,
    Merged,
    Closed,
}

/// What this forge writes down about one change.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    version: u32,
    head: String,
    base: String,
    title: String,
    body: String,
    draft: bool,
    state: RecordState,
    /// Where the base branch was when the change was opened.
    opened_base: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    merge_commit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    closed_reason: Option<String>,
    /// Comments by marker.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    comments: BTreeMap<String, String>,
    /// The engine left the change to a person.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    flagged: bool,
}

/// A forge made of files and plain git.
///
/// It serves one remote of the engine's own repository. A change is a branch
/// at that remote plus a record in `dir`; merging a change moves the base
/// branch of the remote forward by one commit that holds the whole change.
///
/// There is nobody to review and nothing to click. It is meant for trying
/// the engine out, for working offline and for tests. What a person can do
/// to a change here is what git lets them do, and all of it is noticed:
///
/// * merge the head branch into the base branch and push: the change shows
///   as merged. A squash or a rebase of a change that was left to a person
///   is recognised by its content (see [`Git::has_content_of`]);
/// * delete the head branch at the remote: the change shows as closed;
/// * push to the head branch: the change shows the new commit, and a merge
///   that expected the old one is declined;
/// * [`set_hold`](Self::set_hold): the change shows as held.
///
/// This forge has no checks of its own and no place to steer the campaign
/// from; `treadmill pause` is how it is made to rest. A change the engine
/// leaves to a person is marked in its record.
#[derive(Debug)]
pub struct LocalForge {
    git: Arc<Git>,
    repo: PathBuf,
    remote: String,
    dir: PathBuf,
}

/// The file name of a head branch: slashes become `~`, which no branch name
/// may contain, so two names never share a file.
fn file_stem(head: &str) -> String {
    head.replace('/', "~")
}

fn pin_key(head: &str) -> String {
    format!("{PIN_PREFIX}{head}")
}

fn io_error(what: &'static str, path: &Path) -> impl FnOnce(io::Error) -> ForgeError {
    let path = path.to_owned();
    move |source| ForgeError::Io { what, path, source }
}

/// A head branch name this forge can keep a record and a pin for.
fn check_head(head: &str) -> Result<(), ForgeError> {
    if is_valid_branch_name(head) && head.len() + PIN_PREFIX.len() <= MAX_BRANCH_LEN {
        Ok(())
    } else {
        Err(ForgeError::InvalidName(head.to_owned()))
    }
}

fn check_base(base: &str) -> Result<(), ForgeError> {
    if is_valid_branch_name(base) {
        Ok(())
    } else {
        Err(ForgeError::InvalidName(base.to_owned()))
    }
}

impl LocalForge {
    /// A forge for the remote `remote` of the engine's repository `repo`,
    /// keeping its records in `dir`.
    ///
    /// Nothing is read or created here; `dir` is made when the first change
    /// is opened.
    #[must_use]
    pub fn new(
        git: Arc<Git>,
        repo: impl Into<PathBuf>,
        remote: impl Into<String>,
        dir: impl Into<PathBuf>,
    ) -> Self {
        Self {
            git,
            repo: repo.into(),
            remote: remote.into(),
            dir: dir.into(),
        }
    }

    fn record_path(&self, head: &str) -> PathBuf {
        self.dir
            .join("changes")
            .join(format!("{}.json", file_stem(head)))
    }

    fn hold_path(&self, head: &str) -> PathBuf {
        self.dir.join("holds").join(file_stem(head))
    }

    /// Reads the record of a head branch, or `None` when there is none.
    fn load(&self, head: &str) -> Result<Option<Record>, ForgeError> {
        check_head(head)?;
        let path = self.record_path(head);
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(io_error("cannot read", &path)(error)),
        };
        let corrupt = |reason: String| ForgeError::Corrupt {
            path: path.clone(),
            reason,
        };
        let record: Record =
            serde_json::from_slice(&bytes).map_err(|error| corrupt(error.to_string()))?;
        if record.version != RECORD_VERSION {
            return Err(corrupt(format!(
                "it has format version {}, and this program reads version {RECORD_VERSION}",
                record.version
            )));
        }
        if record.head != head {
            return Err(corrupt(format!("it is about the branch {:?}", record.head)));
        }
        if !is_valid_branch_name(&record.base) {
            return Err(corrupt(format!(
                "its base {:?} is not a branch name",
                record.base
            )));
        }
        for commit in [Some(&record.opened_base), record.merge_commit.as_ref()]
            .into_iter()
            .flatten()
        {
            if commit.parse::<Oid>().is_err() {
                return Err(corrupt(format!("{commit:?} is not a commit id")));
            }
        }
        Ok(Some(record))
    }

    fn load_existing(&self, id: &ChangeId) -> Result<Record, ForgeError> {
        self.load(id.as_str())?
            .ok_or_else(|| ForgeError::NoSuchChange(id.clone()))
    }

    fn save(&self, record: &Record) -> Result<(), ForgeError> {
        let path = self.record_path(&record.head);
        let dir = self.dir.join("changes");
        fs::create_dir_all(&dir).map_err(io_error("cannot create", &dir))?;
        let mut bytes = serde_json::to_vec_pretty(record).map_err(|error| ForgeError::Corrupt {
            path: path.clone(),
            reason: error.to_string(),
        })?;
        bytes.push(b'\n');
        write_atomic(&path, &bytes).map_err(io_error("cannot write", &path))
    }

    /// Ends an open record and drops the pin, which has done its work.
    fn dispose(
        &self,
        record: &mut Record,
        state: RecordState,
        merge_commit: Option<&Oid>,
        closed_reason: Option<&str>,
    ) -> Result<(), ForgeError> {
        record.state = state;
        record.merge_commit = merge_commit.map(ToString::to_string);
        record.closed_reason = closed_reason.map(ToOwned::to_owned);
        self.save(record)?;
        self.git.unpin(&self.repo, &pin_key(&record.head))?;
        Ok(())
    }

    /// Brings a record in line with what the remote shows and returns where
    /// the head branch is there.
    ///
    /// This is where a merge that was interrupted after its push is
    /// completed, and where what a person did with plain git is noticed.
    fn refresh(&self, record: &mut Record) -> Result<Option<Oid>, ForgeError> {
        let (git, repo, remote) = (&*self.git, self.repo.as_path(), self.remote.as_str());
        if record.state != RecordState::Open {
            // A pin can be left when the process died right after writing
            // the record.
            git.unpin(repo, &pin_key(&record.head))?;
            return Ok(git.remote_branch(repo, remote, &record.head)?);
        }

        let base = git.fetch_branch(repo, remote, &record.base)?;
        if let (Some(pin), Some(base)) = (git.pinned(repo, &pin_key(&record.head))?, &base)
            && git.is_ancestor(repo, &pin, base)?
        {
            // The push of an earlier merge arrived; only the record was
            // missing.
            self.dispose(record, RecordState::Merged, Some(&pin), None)?;
            return Ok(git.remote_branch(repo, remote, &record.head)?);
        }

        let head = git.remote_branch(repo, remote, &record.head)?;
        // Whoever merges by hand often deletes the branch right after. What
        // it held is then the last this repository saw of it.
        let last = match &head {
            Some(head) => Some(head.clone()),
            None => git.tracking_head(repo, remote, &record.head)?,
        };
        let became = match (&last, &base) {
            (Some(last), Some(base)) => self.became(record, last, base)?,
            _ => None,
        };
        match (&head, became) {
            (_, Some(RecordState::Merged)) => {
                self.dispose(record, RecordState::Merged, None, None)?;
            }
            (None, _) => self.dispose(record, RecordState::Closed, None, Some(HEAD_GONE))?,
            (Some(_), Some(RecordState::Closed)) => {
                self.dispose(record, RecordState::Closed, None, Some(HEAD_EMPTY))?;
            }
            _ => {}
        }
        Ok(head)
    }

    /// What somebody made of an open change with plain git, going by where
    /// the base branch is now. `None` when the change is as open as it was.
    fn became(
        &self,
        record: &Record,
        head: &Oid,
        base: &Oid,
    ) -> Result<Option<RecordState>, ForgeError> {
        let (git, repo) = (&*self.git, self.repo.as_path());
        // The base holds everything the head branch has. Either somebody
        // merged the branch, or the branch was set back to a commit the
        // base had all along.
        if git.is_ancestor(repo, head, base)? {
            let opened_base: Oid = record
                .opened_base
                .parse()
                .map_err(|_| ForgeError::Corrupt {
                    path: self.record_path(&record.head),
                    reason: format!("{:?} is not a commit id", record.opened_base),
                })?;
            return Ok(Some(if git.is_ancestor(repo, head, &opened_base)? {
                RecordState::Closed
            } else {
                RecordState::Merged
            }));
        }
        // A squash leaves no trace in the history, only in the content. It
        // is looked for once the change lies with a person: until then
        // nobody else has a reason to merge it, and equal content on the
        // base branch is more likely another iteration's work.
        if !record.flagged || base.as_str() == record.opened_base {
            return Ok(None);
        }
        // Somebody may have pushed to the branch since it was fetched. A
        // commit this repository does not have is nobody's ancestor.
        if !git.is_ancestor(repo, head, head)?
            && git.fetch_branch(repo, &self.remote, &record.head)?.as_ref() != Some(head)
        {
            return Ok(None);
        }
        Ok(git
            .has_content_of(repo, base, head)?
            .then_some(RecordState::Merged))
    }

    fn change(&self, record: &Record, head_commit: Option<Oid>) -> Result<Change, ForgeError> {
        let state = match record.state {
            RecordState::Open => ChangeState::Open,
            RecordState::Merged => ChangeState::Merged {
                commit: record
                    .merge_commit
                    .as_ref()
                    .and_then(|commit| commit.parse().ok()),
            },
            RecordState::Closed => ChangeState::Closed {
                reason: record.closed_reason.clone(),
            },
        };
        let hold = self.hold_path(&record.head);
        let held = hold
            .try_exists()
            .map_err(io_error("cannot look for", &hold))?;
        Ok(Change {
            id: ChangeId::new(record.head.clone()),
            head: record.head.clone(),
            base: record.base.clone(),
            title: record.title.clone(),
            draft: record.draft,
            state,
            head_commit,
            held,
            flagged: record.flagged,
            url: None,
        })
    }

    /// Holds a change, or lets it go again. A held change is reported with
    /// [`Change::held`] set, and the engine does not merge it.
    ///
    /// This is the one thing a person tells this forge directly. It is kept
    /// apart from the record, so that it cannot collide with the engine
    /// writing the record at the same moment.
    ///
    /// # Errors
    ///
    /// Returns an error when there is no such change or the mark cannot be
    /// written.
    pub fn set_hold(&self, id: &ChangeId, held: bool) -> Result<(), ForgeError> {
        let record = self.load_existing(id)?;
        let path = self.hold_path(&record.head);
        if held {
            let dir = self.dir.join("holds");
            fs::create_dir_all(&dir).map_err(io_error("cannot create", &dir))?;
            write_atomic(&path, b"").map_err(io_error("cannot write", &path))
        } else {
            match fs::remove_file(&path) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(io_error("cannot remove", &path)(error)),
            }
        }
    }

    /// The comment known by `marker` on a change, if there is one.
    ///
    /// # Errors
    ///
    /// Returns an error when there is no such change or its record cannot be
    /// read.
    pub fn comment(&self, id: &ChangeId, marker: &str) -> Result<Option<String>, ForgeError> {
        Ok(self.load_existing(id)?.comments.get(marker).cloned())
    }
}

impl Forge for LocalForge {
    fn kind(&self) -> &'static str {
        "local"
    }

    fn find_change(&self, head: &str) -> Result<Option<Change>, ForgeError> {
        let Some(mut record) = self.load(head)? else {
            return Ok(None);
        };
        let head_commit = self.refresh(&mut record)?;
        self.change(&record, head_commit).map(Some)
    }

    fn open_change(&self, spec: &ChangeSpec) -> Result<Change, ForgeError> {
        check_head(&spec.head)?;
        check_base(&spec.base)?;
        if spec.head == spec.base {
            return Err(ForgeError::InvalidRequest(format!(
                "the branch {} cannot be proposed for itself",
                spec.head
            )));
        }
        if spec.title.trim().is_empty() || spec.title.contains(['\n', '\r']) {
            return Err(ForgeError::InvalidRequest(
                "the title of a change is one line that is not empty".to_owned(),
            ));
        }
        let (git, repo, remote) = (&*self.git, self.repo.as_path(), self.remote.as_str());

        if let Some(mut record) = self.load(&spec.head)? {
            let head_commit = self.refresh(&mut record)?;
            if record.state == RecordState::Open {
                return self.change(&record, head_commit);
            }
            // A change that has ended does not stand in the way of a new one
            // from the same branch.
        }

        let no_branch = |branch: &str| ForgeError::NoSuchBranch {
            branch: branch.to_owned(),
        };
        let base = git
            .fetch_branch(repo, remote, &spec.base)?
            .ok_or_else(|| no_branch(&spec.base))?;
        let head = git
            .fetch_branch(repo, remote, &spec.head)?
            .ok_or_else(|| no_branch(&spec.head))?;
        if git.is_ancestor(repo, &head, &base)? {
            return Err(ForgeError::NothingToMerge {
                head: spec.head.clone(),
                base: spec.base.clone(),
            });
        }

        // A pin from an earlier change of this branch says nothing about the
        // new one.
        git.unpin(repo, &pin_key(&spec.head))?;
        let record = Record {
            version: RECORD_VERSION,
            head: spec.head.clone(),
            base: spec.base.clone(),
            title: spec.title.clone(),
            body: spec.body.clone(),
            draft: spec.draft,
            state: RecordState::Open,
            opened_base: base.to_string(),
            merge_commit: None,
            closed_reason: None,
            comments: BTreeMap::new(),
            flagged: false,
        };
        self.save(&record)?;
        self.change(&record, Some(head))
    }

    fn set_draft(&self, id: &ChangeId, draft: bool) -> Result<(), ForgeError> {
        let mut record = self.load_existing(id)?;
        self.refresh(&mut record)?;
        match record.state {
            RecordState::Open => {}
            RecordState::Merged => {
                return Err(ForgeError::NotOpen {
                    id: id.clone(),
                    state: "merged",
                });
            }
            RecordState::Closed => {
                return Err(ForgeError::NotOpen {
                    id: id.clone(),
                    state: "closed",
                });
            }
        }
        if record.draft != draft {
            record.draft = draft;
            self.save(&record)?;
        }
        Ok(())
    }

    fn checks(&self, id: &ChangeId) -> Result<CheckSummary, ForgeError> {
        self.load_existing(id)?;
        Ok(CheckSummary::default())
    }

    fn merge(&self, id: &ChangeId, request: &MergeRequest) -> Result<MergeResult, ForgeError> {
        if request.message.trim().is_empty() {
            return Err(ForgeError::InvalidRequest(
                "the message of a merge is not empty".to_owned(),
            ));
        }
        let (git, repo, remote) = (&*self.git, self.repo.as_path(), self.remote.as_str());
        let mut record = self.load_existing(id)?;
        self.refresh(&mut record)?;

        let not_mergeable = |reason: &str| {
            Ok(MergeResult::NotMergeable {
                reason: reason.to_owned(),
            })
        };
        match record.state {
            RecordState::Open => {}
            RecordState::Merged => {
                return Ok(MergeResult::Merged {
                    commit: record
                        .merge_commit
                        .as_ref()
                        .and_then(|commit| commit.parse().ok()),
                });
            }
            RecordState::Closed => return not_mergeable("the change is closed"),
        }
        if record.draft {
            return not_mergeable("the change is a draft");
        }
        // The commit has to be in this repository to be merged, and fetching
        // the branch is the look at it that counts: the latest one.
        let fetched = git.fetch_branch(repo, remote, &record.head)?;
        if fetched.as_ref() != Some(&request.expected_head) {
            return Ok(MergeResult::HeadMoved { actual: fetched });
        }
        let Some(base) = git.tracking_head(repo, remote, &record.base)? else {
            return Err(ForgeError::NoSuchBranch {
                branch: record.base.clone(),
            });
        };
        if !git.is_ancestor(repo, &base, &request.expected_head)? {
            return Ok(MergeResult::Behind { base });
        }

        // The content of the new commit is exactly the tree of the expected
        // head: what the gates saw is what reaches the base branch.
        let commit = git.squash(repo, &base, &request.expected_head, &request.message)?;
        let key = pin_key(&record.head);
        git.pin(repo, &key, &commit)?;
        failpoint(MERGE_FAILPOINTS[0]);
        match git.advance_remote_branch(repo, remote, &record.base, &commit) {
            Ok(_) => failpoint(MERGE_FAILPOINTS[1]),
            Err(GitError::NonFastForward { .. }) => {
                // Somebody pushed to the base branch in the meantime.
                git.unpin(repo, &key)?;
                let Some(base) = git.fetch_branch(repo, remote, &record.base)? else {
                    return Err(ForgeError::NoSuchBranch {
                        branch: record.base.clone(),
                    });
                };
                return Ok(MergeResult::Behind { base });
            }
            // The push may or may not have arrived. The pin stays, and the
            // next look at the change decides.
            Err(error) => return Err(error.into()),
        }
        self.dispose(&mut record, RecordState::Merged, Some(&commit), None)?;
        Ok(MergeResult::Merged {
            commit: Some(commit),
        })
    }

    fn close(&self, id: &ChangeId, reason: &str) -> Result<(), ForgeError> {
        let mut record = self.load_existing(id)?;
        self.refresh(&mut record)?;
        match record.state {
            RecordState::Open => {
                let reason = reason.trim();
                self.dispose(
                    &mut record,
                    RecordState::Closed,
                    None,
                    (!reason.is_empty()).then_some(reason),
                )
            }
            RecordState::Closed => Ok(()),
            RecordState::Merged => Err(ForgeError::NotOpen {
                id: id.clone(),
                state: "merged",
            }),
        }
    }

    fn upsert_comment(&self, id: &ChangeId, marker: &str, body: &str) -> Result<(), ForgeError> {
        if marker.is_empty()
            || marker.len() > MAX_MARKER_LEN
            || marker.chars().any(char::is_control)
        {
            return Err(ForgeError::InvalidName(marker.to_owned()));
        }
        let mut record = self.load_existing(id)?;
        if record.comments.get(marker).map(String::as_str) != Some(body) {
            record.comments.insert(marker.to_owned(), body.to_owned());
            self.save(&record)?;
        }
        Ok(())
    }

    fn flag(&self, id: &ChangeId) -> Result<(), ForgeError> {
        let mut record = self.load_existing(id)?;
        if !record.flagged {
            record.flagged = true;
            self.save(&record)?;
        }
        Ok(())
    }

    fn control_signals(&self) -> Result<ControlSignals, ForgeError> {
        Ok(ControlSignals::default())
    }

    fn note_control(&self, _marker: &str, _body: &str) -> Result<(), ForgeError> {
        // There is no place to put it: this forge is steered with the
        // command line, and that is where the engine answers.
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_head_branch_has_a_file_name_of_its_own() {
        assert_eq!(
            file_stem("treadmill/i000007-dice"),
            "treadmill~i000007-dice"
        );
        // A name with `~` in it would collide, and no branch has one.
        assert!(check_head("treadmill~i000007-dice").is_err());
        assert_ne!(file_stem("a/b.json"), file_stem("a/b"));
        assert_ne!(file_stem("a/b/c"), file_stem("a/b-c"));
    }

    #[test]
    fn names_that_cannot_be_kept_are_refused() {
        assert!(check_head("treadmill/i000007-dice").is_ok());
        for bad in [
            "",
            "-x",
            "a..b",
            "../../etc/passwd",
            "a b",
            ".hidden",
            "a//b",
        ] {
            assert!(check_head(bad).is_err(), "{bad:?}");
            assert!(check_base(bad).is_err(), "{bad:?}");
        }
        // The pin of a merge is a ref name too, and has to fit.
        let longest = "x".repeat(MAX_BRANCH_LEN - PIN_PREFIX.len());
        assert!(check_head(&longest).is_ok());
        assert!(check_head(&format!("{longest}x")).is_err());
        assert!(check_base(&format!("{longest}x")).is_ok());
    }

    #[test]
    fn a_record_reads_back_as_written_and_unknown_fields_are_refused() {
        let record = Record {
            version: RECORD_VERSION,
            head: "treadmill/i000001-first".into(),
            base: "main".into(),
            title: "첫 변경".into(),
            body: "본문\n".into(),
            draft: true,
            state: RecordState::Open,
            opened_base: "1".repeat(40),
            merge_commit: None,
            closed_reason: None,
            comments: BTreeMap::from([("report".into(), "pass".into())]),
            flagged: false,
        };
        let text = serde_json::to_string_pretty(&record).unwrap();
        assert!(text.contains(r#""state": "open""#), "{text}");
        assert!(!text.contains("merge_commit"), "{text}");
        // A record written before changes could be marked reads as one
        // that is not marked, and an unmarked one is written as before.
        assert!(!text.contains("flagged"), "{text}");
        let back: Record = serde_json::from_str(&text).unwrap();
        assert_eq!(back, record);

        let odd = text.replacen('{', "{\n  \"surprise\": 1,", 1);
        assert!(serde_json::from_str::<Record>(&odd).is_err());
    }
}
