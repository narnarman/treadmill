//! What the engine needs from the world around it.
//!
//! The tick and the phase runners reach everything outside themselves
//! through the interfaces in this module: the clock, the ledger, the
//! repository, the programs they run. Two sets of implementations exist.
//! [`crate::world`] has the real ones: the system clock, git, child
//! processes. The simulation in this crate's tests has the others: a clock
//! that jumps, a repository in memory, agents that follow a script, and a
//! switch that makes everything fail from a chosen moment on, which is how
//! a crash at any point is rehearsed thousands of times a second.
//!
//! Several iterations can be at work at the same time, each in a thread of
//! its own (`loop.lanes`), so the interfaces are shared between threads. The
//! engine sees to it that only the operations of [`Runner`] are called while
//! another call is under way; everything else happens one at a time.
//!
//! The forge is reached through [`treadmill_forge::Forge`], which already
//! is such an interface. Which forge that is depends on the configuration,
//! and the configuration is read anew for every iteration, so the engine
//! is given all of them: [`Forges`].

use std::error::Error;
use std::path::{Path, PathBuf};

use treadmill_agent::{AgentError, AgentOutcome, AgentRequest};
use treadmill_core::{
    CampaignState, ChangedPath, Event, ExecutorConfig, ForgeConfig, PathChange, Timestamp,
};
use treadmill_forge::Forge;
use treadmill_git::Oid;
use treadmill_proc::Cancel;

use crate::experiments::{ExperimentReport, ExperimentRun};
use crate::gates::{GateError, GateReport, GateRun};
use crate::names;

/// Something outside the engine did not work.
///
/// The engine does not look into the reason. It writes the message down,
/// lets go of what it was doing and tries again later; see
/// [`crate::tick()`].
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct PortError {
    /// What went wrong, for a person.
    pub message: String,
    /// True when nothing failed and the operation was cut short because the
    /// engine was asked to stop.
    pub interrupted: bool,
}

impl PortError {
    /// A failure with the given account of it.
    #[must_use]
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            interrupted: false,
        }
    }

    /// The account of an error and everything that caused it, in one line.
    #[must_use]
    pub fn from_error(error: &(dyn Error + 'static)) -> Self {
        let mut message = error.to_string();
        let mut source = error.source();
        while let Some(cause) = source {
            let text = cause.to_string();
            if !message.contains(&text) {
                message.push_str(": ");
                message.push_str(&text);
            }
            source = cause.source();
        }
        Self::new(message)
    }
}

/// What an operator asked a running engine to do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StopAction {
    /// Finish the step that is running, then start nothing new.
    Pause,
    /// End the step that is running now, then start nothing new.
    Stop,
}

/// A request left by `treadmill pause` or `treadmill stop` for an engine
/// that was busy when it was made.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StopRequest {
    /// How urgent it is.
    pub action: StopAction,
    /// The operator's reason, recorded with the pause.
    pub reason: String,
}

/// The machine the engine runs on: its clock, its environment, the
/// campaign's state directory, and what the operator left there.
pub trait Host: Sync {
    /// The time now.
    fn now(&self) -> Timestamp;

    /// The value of an environment variable of the engine's own process.
    fn env_var(&self, name: &str) -> Option<Vec<u8>>;

    /// The directory for the files of one run, such as the transcripts of
    /// an agent call. `relative` is a path below the state directory, such
    /// as `runs/i000007/build`. The directory need not exist yet.
    fn run_dir(&self, relative: &str) -> PathBuf;

    /// Removes the run files of every iteration before `before` and returns
    /// how many iterations lost theirs. The journal keeps what happened;
    /// these are the transcripts and reports beside it.
    ///
    /// # Errors
    ///
    /// Returns an error when a directory cannot be read or removed.
    fn forget_runs(&self, before: u64) -> Result<u64, PortError>;

    /// Writes a file below the state directory, replacing what is there.
    /// These files are derived: reports and summaries for people and for
    /// the next planner, and measurements kept so that a commit is not
    /// measured twice. Nothing the engine decides depends on one of them
    /// having been written: what is lost is written or measured again.
    ///
    /// # Errors
    ///
    /// Returns an error when the file cannot be written.
    fn write_record(&self, relative: &str, content: &[u8]) -> Result<(), PortError>;

    /// Reads a file written by [`write_record`](Self::write_record), or
    /// `None` when there is none.
    ///
    /// # Errors
    ///
    /// Returns an error when the file exists and cannot be read.
    fn read_record(&self, relative: &str) -> Result<Option<Vec<u8>>, PortError>;

    /// The request an operator left for the running engine, if any.
    fn stop_request(&self) -> Option<StopRequest>;

    /// Removes the request, once it has been honoured.
    ///
    /// # Errors
    ///
    /// Returns an error when the request cannot be removed.
    fn clear_stop_request(&self) -> Result<(), PortError>;
}

/// The event could not be recorded.
#[derive(Debug, thiserror::Error)]
pub enum RecordError {
    /// The state machine does not allow the event now. This is a bug in the
    /// engine: it asked for something that does not follow from the state.
    #[error("the ledger refused a {kind} record: {reason}")]
    Refused {
        /// The kind of the event.
        kind: &'static str,
        /// What the state machine said.
        reason: String,
    },
    /// The event is allowed and could not be made durable.
    #[error("the ledger could not be written: {0}")]
    Storage(#[source] Box<dyn Error + Send + Sync + 'static>),
}

/// The campaign's record of what it intended and what it did.
pub trait Ledger: Send {
    /// The state all records so far add up to.
    fn state(&self) -> &CampaignState;

    /// Makes one event durable and folds it into the state. When this
    /// returns `Ok`, the event has happened for good.
    ///
    /// # Errors
    ///
    /// Returns [`RecordError`] when the event was not recorded. The state is
    /// then as it was.
    fn record(&mut self, now: Timestamp, event: &Event) -> Result<(), RecordError>;
}

/// One path that differs between two commits.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Changed {
    /// The path from the root of the repository.
    pub path: String,
    /// What happened to it.
    pub change: PathChange,
    /// Lines added and deleted, or `None` when lines cannot be counted, as
    /// for a binary file.
    pub lines: Option<(u64, u64)>,
    /// True when the path is another repository recorded as a pointer.
    pub nested_repository: bool,
    /// True when the path is a symbolic link now. Its content is then the
    /// link's target.
    pub symlink: bool,
    /// True when the path was a symbolic link before.
    pub was_symlink: bool,
}

impl Changed {
    /// The form the merge policy of the iteration `iter` takes.
    #[must_use]
    pub fn as_policy_input(&self, iter: u64) -> ChangedPath<'_> {
        ChangedPath {
            path: &self.path,
            change: self.change,
            lines: self.lines,
            nested_repository: self.nested_repository,
            record: !self.nested_repository && names::is_record(&self.path, iter),
        }
    }
}

/// How taking the base branch into an iteration's branch came out.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TakeIn {
    /// The branch already contained that commit.
    UpToDate,
    /// The branch has a new commit that joins the two.
    Merged {
        /// The new head of the branch.
        commit: Oid,
    },
    /// The two do not go together. The working tree is as it was.
    Conflict {
        /// The files in conflict.
        paths: Vec<String>,
    },
}

/// The repository the campaign works on, seen one iteration at a time.
///
/// An iteration has one branch and one working tree, both named after its
/// number. Every operation says which iteration it means; none of them
/// takes a branch name or a directory, so the engine cannot reach outside
/// what belongs to an iteration.
///
/// Operations that change something are safe to repeat: an engine that was
/// killed after one of them and before it could write that down does it
/// again and gets the same result.
pub trait Workspace: Sync {
    /// Asks the remote where the base branch is and fetches it. `None`
    /// when the remote has no such branch.
    ///
    /// # Errors
    ///
    /// Returns an error when the remote cannot be reached.
    fn fetch_base(&self) -> Result<Option<Oid>, PortError>;

    /// The content of a file in a commit or a tree, or `None` when it has
    /// no file at that path.
    ///
    /// # Errors
    ///
    /// Returns an error when the object is not there or cannot be read.
    fn file_at(&self, commit: &Oid, path: &str) -> Result<Option<Vec<u8>>, PortError>;

    /// How many bytes [`file_at`](Self::file_at) would return, without
    /// reading them. A file may be too large to be read.
    ///
    /// # Errors
    ///
    /// Returns an error when the object cannot be looked at.
    fn size_at(&self, commit: &Oid, path: &str) -> Result<Option<u64>, PortError>;

    /// What differs between two commits or trees, by path.
    ///
    /// # Errors
    ///
    /// Returns an error when an object is not there or cannot be read.
    fn diff(&self, from: &Oid, to: &Oid) -> Result<Vec<Changed>, PortError>;

    /// The directory of the iteration's working tree. It need not exist.
    fn tree_dir(&self, iter: u64) -> PathBuf;

    /// Removes whatever carries the iteration's name: its working tree, its
    /// branch here, and its branch and its revert branch at the remote. An
    /// iteration starts from nothing of its own.
    ///
    /// # Errors
    ///
    /// Returns an error when something could not be removed.
    fn wipe(&self, iter: u64) -> Result<(), PortError>;

    /// Makes sure the iteration's working tree exists, on the iteration's
    /// branch. A branch that does not exist yet starts at `start`. Returns
    /// the commit the tree is at.
    ///
    /// # Errors
    ///
    /// Returns an error when the tree cannot be made.
    fn ensure_tree(&self, iter: u64, start: &Oid) -> Result<Oid, PortError>;

    /// Removes the iteration's working tree with everything in it. The
    /// branch stays.
    ///
    /// # Errors
    ///
    /// Returns an error when the tree cannot be removed.
    fn discard_tree(&self, iter: u64) -> Result<(), PortError>;

    /// Reads a file of the working tree. `None` when there is no ordinary
    /// file at that path; a symbolic link anywhere on the way is not
    /// followed and counts as no file. At most `max_bytes + 1` bytes are
    /// returned, so that the caller can tell a file that is too long.
    ///
    /// # Errors
    ///
    /// Returns an error when the file exists and cannot be read.
    fn read(&self, iter: u64, path: &str, max_bytes: usize) -> Result<Option<Vec<u8>>, PortError>;

    /// Reads the end of a file of the working tree: its last `max_bytes`
    /// bytes at most, and how long the whole file is. `None` as for
    /// [`read`](Self::read).
    ///
    /// # Errors
    ///
    /// Returns an error when the file exists and cannot be read.
    fn read_end(
        &self,
        iter: u64,
        path: &str,
        max_bytes: usize,
    ) -> Result<Option<(Vec<u8>, u64)>, PortError>;

    /// Writes a file of the working tree, making its directories. A
    /// symbolic link on the way is an error: the engine writes inside the
    /// tree or not at all.
    ///
    /// # Errors
    ///
    /// Returns an error when the file cannot be written there.
    fn write(&self, iter: u64, path: &str, content: &[u8]) -> Result<(), PortError>;

    /// The names of the ordinary files directly in a directory of the
    /// working tree, sorted. Empty when there is no such directory.
    ///
    /// # Errors
    ///
    /// Returns an error when the directory exists and cannot be read.
    fn list(&self, iter: u64, dir: &str) -> Result<Vec<String>, PortError>;

    /// Takes stock of the working tree as it is now, uncommitted work
    /// included, and returns the id of that content. Equal content gives
    /// equal ids.
    ///
    /// # Errors
    ///
    /// Returns an error when the tree cannot be read.
    fn snapshot(&self, iter: u64) -> Result<Oid, PortError>;

    /// Commits everything in the working tree as the one commit that
    /// follows `parent` and returns the head of the branch. With nothing
    /// to commit, that is `parent`. What else was committed on the branch
    /// after `parent`, by a program that ran in the tree, is not in its
    /// history any more.
    ///
    /// # Errors
    ///
    /// Returns an error when the commit cannot be made.
    fn commit(&self, iter: u64, parent: &Oid, message: &str) -> Result<Oid, PortError>;

    /// Commits the content `tree`, an id that
    /// [`snapshot`](Self::snapshot) returned earlier, as the one commit
    /// that follows `parent`, and returns the head of the branch, as
    /// [`commit`](Self::commit) does. What was written to the working tree
    /// after that snapshot is not part of the commit. When the branch
    /// already ends in this commit, that commit is returned.
    ///
    /// # Errors
    ///
    /// Returns an error when the commit cannot be made.
    fn commit_tree(
        &self,
        iter: u64,
        tree: &Oid,
        parent: &Oid,
        message: &str,
    ) -> Result<Oid, PortError>;

    /// Makes the working tree hold exactly its last commit and returns
    /// that commit. Nothing else is left in it, files the repository
    /// ignores included: what is judged next is what a fresh checkout of
    /// the commit would be.
    ///
    /// # Errors
    ///
    /// Returns an error when the tree cannot be restored.
    fn restore(&self, iter: u64) -> Result<Oid, PortError>;

    /// Makes the working tree hold exactly the content `tree`, apart from
    /// files the repository ignores. `tree` is an id that
    /// [`snapshot`](Self::snapshot) returned earlier, or a commit, whose
    /// content is then meant. The branch is not touched.
    ///
    /// # Errors
    ///
    /// Returns an error when the tree cannot be put back.
    fn reset_to(&self, iter: u64, tree: &Oid) -> Result<(), PortError>;

    /// As [`reset_to`](Self::reset_to), and files the repository ignores
    /// are removed as well. This is how a commit is laid out that is
    /// judged or measured and is not the branch's.
    ///
    /// # Errors
    ///
    /// Returns an error when the tree cannot be laid out.
    fn lay_out(&self, iter: u64, tree: &Oid) -> Result<(), PortError>;

    /// The head of the iteration's branch here, or `None` when there is no
    /// such branch.
    ///
    /// # Errors
    ///
    /// Returns an error when the repository cannot be read.
    fn head(&self, iter: u64) -> Result<Option<Oid>, PortError>;

    /// Merges the commit `base` into the iteration's branch.
    ///
    /// # Errors
    ///
    /// Returns an error when the working tree has uncommitted changes or
    /// the merge cannot be run at all. A conflict is not an error.
    fn take_in(&self, iter: u64, base: &Oid, message: &str) -> Result<TakeIn, PortError>;

    /// Makes the iteration's branch at the remote point at `commit`, moving
    /// it forward only.
    ///
    /// # Errors
    ///
    /// Returns an error when the remote cannot be reached or has commits
    /// that `commit` does not contain.
    fn push(&self, iter: u64, commit: &Oid) -> Result<(), PortError>;

    /// Where the iteration's branch is at the remote right now.
    ///
    /// # Errors
    ///
    /// Returns an error when the remote cannot be reached.
    fn remote_head(&self, iter: u64) -> Result<Option<Oid>, PortError>;

    /// Deletes the iteration's branch at the remote, if it is there.
    ///
    /// # Errors
    ///
    /// Returns an error when the remote cannot be reached.
    fn drop_remote_branch(&self, iter: u64) -> Result<(), PortError>;

    /// Keeps the repository from turning into a great many small files:
    /// packs its objects once enough of them lie loose. Returns whether it
    /// packed. Nothing is thrown away. Called at the end of an iteration;
    /// others may be at work in their own working trees.
    ///
    /// # Errors
    ///
    /// Returns an error when the repository cannot be looked at or packed.
    fn tidy(&self) -> Result<bool, PortError>;

    /// Deletes the iteration's branch here, if it is there. The working
    /// tree must be gone first.
    ///
    /// # Errors
    ///
    /// Returns an error when the branch cannot be deleted.
    fn drop_local_branch(&self, iter: u64) -> Result<(), PortError>;

    /// Puts the undoing of `merged` on the iteration's revert branch at the
    /// remote and returns it: one commit that comes right after `merged`
    /// and holds exactly what the commit before `merged` held.
    ///
    /// Returns `None`, and pushes nothing, when `merged` is not one commit
    /// that the engine's merge put on top of what was there before:
    ///
    /// * it has not exactly one commit before it, so there is no single
    ///   content to go back to; or
    /// * its message does not begin with the line `subject`, the first line
    ///   of the message the engine gave its merge. The change then reached
    ///   the base branch in another way, commit by commit for one, and the
    ///   commit before `merged` may hold a part of it already. Putting that
    ///   back would undo the change by half.
    ///
    /// A revert branch that already holds the undoing of `merged` is left
    /// as it is and its commit returned, so that an engine that died after
    /// the push proposes the same commit again.
    ///
    /// # Errors
    ///
    /// Returns an error when the remote cannot be reached, when the
    /// repository does not have `merged`, or when the revert branch holds
    /// something else.
    fn push_revert(
        &self,
        iter: u64,
        merged: &Oid,
        subject: &str,
        message: &str,
    ) -> Result<Option<Oid>, PortError>;

    /// Deletes the iteration's revert branch at the remote, if it is there.
    ///
    /// # Errors
    ///
    /// Returns an error when the remote cannot be reached.
    fn drop_revert_branch(&self, iter: u64) -> Result<(), PortError>;
}

/// How the copy of the journal at the remote stands against the journal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MirrorState {
    /// The copy is the beginning of the journal, or all of it.
    Follows {
        /// The number of the last record the copy holds. 0 when it holds
        /// none, or when there is no copy yet.
        head_seq: u64,
    },
    /// The copy holds records the journal does not have: the campaign was
    /// continued from the copy somewhere else, the journal lost its end, or
    /// the branch is another campaign's. Two histories exist, and nothing
    /// was written to the copy.
    Diverged {
        /// What was found, for a person.
        detail: String,
    },
}

/// The copy of the journal that is kept at the remote, on a branch of its
/// own, so that a campaign outlives the disk its state directory is on.
///
/// The copy only moves forward, and it is the journal that is the truth: a
/// copy that falls behind is caught up by the next call, and a call that
/// was cut off is simply made again.
pub trait JournalMirror: Sync {
    /// Asks the remote for the copy on `branch` and holds it against the
    /// journal. Nothing is written.
    ///
    /// # Errors
    ///
    /// Returns an error when the remote cannot be reached or the journal
    /// cannot be read. A copy that does not fit the journal is not an
    /// error.
    fn look(&self, branch: &str) -> Result<MirrorState, PortError>;

    /// Brings the copy on `branch` up to the end of the journal, making
    /// the branch when the remote has none of that name. Returns how the
    /// copy stands afterwards.
    ///
    /// `known_secrets` are values the engine was trusted with. What is
    /// about to be pushed is searched for them and for anything else with
    /// the shape of a credential, and is not pushed when one is found.
    ///
    /// # Errors
    ///
    /// Returns an error when the remote cannot be reached or refuses the
    /// push, when the journal cannot be read, or when it holds something
    /// that must not be pushed. A copy that does not fit the journal is
    /// not an error, and nothing is pushed to it.
    fn publish(&self, branch: &str, known_secrets: &[&[u8]]) -> Result<MirrorState, PortError>;
}

/// The programs the engine runs: gates, experiments and agents.
pub trait Runner: Sync {
    /// Runs gates in a working tree and judges the result.
    ///
    /// # Errors
    ///
    /// Returns [`GateError`] when the gates could not be run at all.
    fn gates(&self, run: &GateRun<'_>, cancel: &Cancel) -> Result<GateReport, GateError>;

    /// Runs experiments in a working tree and reads the numbers their
    /// trials report.
    ///
    /// # Errors
    ///
    /// Returns [`GateError`] when the experiments could not be run at all.
    fn experiments(
        &self,
        run: &ExperimentRun<'_>,
        cancel: &Cancel,
    ) -> Result<ExperimentReport, GateError>;

    /// Calls an agent once.
    ///
    /// # Errors
    ///
    /// Returns [`AgentError`] when the call could not be made at all. A
    /// call that was made and went badly is an [`AgentOutcome`].
    fn agent(
        &self,
        executor: &ExecutorConfig,
        request: &AgentRequest<'_>,
        cancel: &Cancel,
    ) -> Result<AgentOutcome, AgentError>;
}

/// The forges a campaign can use.
pub trait Forges: Sync {
    /// The forge a configuration asks for.
    ///
    /// # Errors
    ///
    /// Returns an error when that forge cannot be set up on this machine:
    /// its token is not in the environment, or the address of the
    /// campaign's repository does not say which repository at the forge is
    /// meant.
    fn select(&self, config: &ForgeConfig) -> Result<&dyn Forge, PortError>;
}

/// Where a relative path below the state directory is.
pub(crate) fn below(root: &Path, relative: &str) -> PathBuf {
    relative
        .split('/')
        .filter(|part| !part.is_empty())
        .fold(root.to_owned(), |path, part| path.join(part))
}
