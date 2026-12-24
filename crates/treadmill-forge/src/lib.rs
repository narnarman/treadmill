//! Where a branch becomes a change that can be merged.
//!
//! A *forge* is the place that keeps proposals to change a base branch:
//! GitHub with its pull requests, GitLab with its merge requests. The engine
//! calls such a proposal a *change*. It opens one per iteration, reports its
//! experiments there, and merges or closes it at the end.
//!
//! [`Forge`] is what the engine needs from such a place, and nothing more.
//! [`LocalForge`] is the implementation that needs no service at all: the
//! changes are files in the engine's state directory and a merge is a commit
//! pushed to the remote with plain git. With it the whole engine runs, and is
//! tested, without a network.
//!
//! # Every operation can be repeated
//!
//! The engine may die between asking a forge for something and writing down
//! that it did. When it comes back it asks again. So each operation is
//! defined by the state it leaves, not by the act:
//!
//! * [`Forge::find_change`] is the probe. It reports what is there now,
//!   including what a person did in the meantime: merged the change by hand,
//!   closed it, pushed to its branch.
//! * [`Forge::open_change`] returns the open change of a head branch when
//!   there is one already.
//! * [`Forge::merge`] of a change that is merged says so and merges nothing.
//! * [`Forge::close`], [`Forge::set_draft`], [`Forge::upsert_comment`],
//!   [`Forge::flag`] and [`Forge::note_control`] set a state and do not
//!   mind finding it set.
//!
//! # A merge names the commit it means
//!
//! The engine runs its gates on one commit. [`MergeRequest::expected_head`]
//! is that commit, and a forge merges it or nothing: when the head branch
//! points somewhere else by then, the answer is [`MergeResult::HeadMoved`]
//! and the gates run again.

mod error;
mod github;
pub mod http;
mod local;

use std::fmt;

pub use error::ForgeError;
pub use github::{
    ControlView, GithubForge, GithubOptions, HOLD_LABEL, NEEDS_HUMAN_LABEL, RepositoryView,
    STOP_LABEL,
};
pub use local::{LocalForge, MERGE_FAILPOINTS};
pub use treadmill_git::Oid;

/// Names a change at its forge. What the text is belongs to the forge: a
/// pull request number at GitHub, the head branch for [`LocalForge`].
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ChangeId(String);

impl ChangeId {
    /// Wraps the text a forge gave out earlier, for example one read back
    /// from the journal.
    #[must_use]
    pub fn new(text: impl Into<String>) -> Self {
        Self(text.into())
    }

    /// The text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ChangeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// What to propose.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChangeSpec {
    /// The branch with the work. It must be at the remote already.
    pub head: String,
    /// The branch the work is meant for.
    pub base: String,
    /// One line that says what the change is.
    pub title: String,
    /// The description.
    pub body: String,
    /// Whether the change starts as a draft: visible, and not to be merged
    /// yet.
    pub draft: bool,
}

/// Where a change stands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChangeState {
    /// Proposed and undecided.
    Open,
    /// Its content is in the base branch.
    Merged {
        /// The commit on the base branch that carries the change, when the
        /// forge knows it. A change that a person merged by other means may
        /// have none.
        commit: Option<Oid>,
    },
    /// Turned down or withdrawn. Its content is not in the base branch.
    Closed {
        /// Why, when the forge knows.
        reason: Option<String>,
    },
}

impl ChangeState {
    /// `open`, `merged` or `closed`.
    #[must_use]
    pub const fn name(&self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Merged { .. } => "merged",
            Self::Closed { .. } => "closed",
        }
    }
}

/// A change as the forge shows it at the moment of asking.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Change {
    /// The name to use in later calls.
    pub id: ChangeId,
    /// The branch with the work.
    pub head: String,
    /// The branch the work is meant for.
    pub base: String,
    /// The title.
    pub title: String,
    /// Whether it is a draft.
    pub draft: bool,
    /// Where it stands.
    pub state: ChangeState,
    /// The commit the head branch points at now, or `None` when the branch
    /// is gone. Results of gates belong to one commit: when this differs
    /// from the commit they ran on, they say nothing about the change.
    pub head_commit: Option<Oid>,
    /// True when a person asked that the change be left alone for now. The
    /// engine does not merge a held change.
    pub held: bool,
    /// True when the change is marked as waiting for a person (see
    /// [`Forge::flag`]).
    pub flagged: bool,
    /// Where a person can look at the change, when there is such a place.
    pub url: Option<String>,
}

/// What the forge's own checks (continuous integration) say about a change.
///
/// The engine's gates are not in here: it runs those itself. A forge without
/// checks reports three empty lists.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CheckSummary {
    /// Names of the checks that succeeded.
    pub passed: Vec<String>,
    /// Names of the checks that failed.
    pub failed: Vec<String>,
    /// Names of the checks that have not finished.
    pub pending: Vec<String>,
}

/// [`CheckSummary`] in one word.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CheckState {
    /// There are no checks.
    None,
    /// Nothing failed so far and something is still running.
    Pending,
    /// At least one check failed.
    Failed,
    /// Every check succeeded.
    Passed,
}

impl CheckSummary {
    /// The summary in one word. One failure decides, even while other checks
    /// are still running.
    #[must_use]
    pub const fn state(&self) -> CheckState {
        if !self.failed.is_empty() {
            CheckState::Failed
        } else if !self.pending.is_empty() {
            CheckState::Pending
        } else if self.passed.is_empty() {
            CheckState::None
        } else {
            CheckState::Passed
        }
    }
}

/// The longest first line of a commit message, in bytes, that every forge
/// passes on as it is. A longer one may be cut.
pub const MAX_SUBJECT_BYTES: usize = 250;

/// What to merge, and how it is to be written down.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MergeRequest {
    /// The commit the engine's gates passed on. Nothing else is merged.
    pub expected_head: Oid,
    /// The message of the one commit the change becomes on the base branch.
    /// Its first line is the first line of that commit's message when it
    /// is no longer than [`MAX_SUBJECT_BYTES`].
    pub message: String,
}

/// What became of a request to merge.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MergeResult {
    /// The change is in the base branch, by this call or since earlier.
    Merged {
        /// The commit on the base branch that carries the change, when the
        /// forge knows it.
        commit: Option<Oid>,
    },
    /// The head branch does not point at the expected commit. Nothing was
    /// merged; the gates have to run on what is there now.
    HeadMoved {
        /// Where the head branch points, or `None` when it is gone.
        actual: Option<Oid>,
    },
    /// The base branch has commits the head branch lacks. Nothing was
    /// merged; the head branch has to take in the base first, which is also
    /// when conflicts show.
    Behind {
        /// Where the base branch points. The forge only names the commit:
        /// whoever wants to work with it fetches the base branch first.
        base: Oid,
    },
    /// The forge does not merge this change as it stands: it is a draft, it
    /// is closed, or a rule of the forge forbids it.
    NotMergeable {
        /// Why, for the journal and for a person.
        reason: String,
    },
}

/// What people asked of the engine through the forge.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ControlSignals {
    /// True when somebody asked the campaign to rest, for example with a
    /// label on its control issue. It is a state and not an event: the
    /// campaign rests for as long as this is true.
    pub stop: bool,
    /// Where people give such signals. `None` when the campaign has no
    /// such place at this forge, and then `stop` is false.
    pub place: Option<ControlPlace>,
}

/// The place at a forge a campaign is steered from, in words. The engine
/// knows nothing about it beyond these: it uses them to tell a person what
/// it saw there and what to do there.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ControlPlace {
    /// The place: `issue #12 of acme/widgets`.
    pub name: String,
    /// What a person puts there to make the campaign rest, and takes away
    /// to let it go on: ``the label `treadmill:stop` ``.
    pub stop_signal: String,
}

/// What the engine needs from the place that keeps its changes.
///
/// Every operation can be repeated; the crate documentation says what that
/// means for each. An error is about the forge or the road to it; an answer
/// the engine can act on is a value.
pub trait Forge {
    /// A word for messages: `local`, `github`.
    fn kind(&self) -> &'static str;

    /// The most recent change proposed from the branch `head`, in whatever
    /// state it is, or `None` when there never was one.
    ///
    /// # Errors
    ///
    /// Returns an error when the name is unusable or the forge cannot be
    /// asked.
    fn find_change(&self, head: &str) -> Result<Option<Change>, ForgeError>;

    /// Proposes the branch `spec.head` for `spec.base`. When an open change
    /// of that head branch exists, it is returned as it is.
    ///
    /// # Errors
    ///
    /// Returns [`ForgeError::NoSuchBranch`] when the remote lacks one of the
    /// branches, [`ForgeError::NothingToMerge`] when the head branch has no
    /// commit of its own, and an error when the forge cannot be asked.
    fn open_change(&self, spec: &ChangeSpec) -> Result<Change, ForgeError>;

    /// Makes an open change a draft or ready.
    ///
    /// # Errors
    ///
    /// Returns [`ForgeError::NotOpen`] for a change that is merged or closed
    /// and an error when the forge cannot be asked.
    fn set_draft(&self, id: &ChangeId, draft: bool) -> Result<(), ForgeError>;

    /// What the forge's own checks say about the change.
    ///
    /// # Errors
    ///
    /// Returns an error when there is no such change or the forge cannot be
    /// asked.
    fn checks(&self, id: &ChangeId) -> Result<CheckSummary, ForgeError>;

    /// Merges the change into its base branch as one commit, if its head is
    /// still the expected commit.
    ///
    /// # Errors
    ///
    /// Returns an error when there is no such change or the forge cannot be
    /// asked. After an error the change may or may not be merged;
    /// [`find_change`](Self::find_change) tells.
    fn merge(&self, id: &ChangeId, request: &MergeRequest) -> Result<MergeResult, ForgeError>;

    /// Closes an open change without merging it.
    ///
    /// # Errors
    ///
    /// Returns [`ForgeError::NotOpen`] for a change that is merged, and an
    /// error when the forge cannot be asked.
    fn close(&self, id: &ChangeId, reason: &str) -> Result<(), ForgeError>;

    /// Puts the comment known by `marker` on the change, replacing the
    /// earlier comment with that marker if there is one. A change has at
    /// most one comment per marker however often this is called.
    ///
    /// # Errors
    ///
    /// Returns an error when there is no such change, the marker is
    /// unusable or the forge cannot be asked.
    fn upsert_comment(&self, id: &ChangeId, marker: &str, body: &str) -> Result<(), ForgeError>;

    /// Marks an open change as waiting for a person, in the way people at
    /// this forge look for such changes: a label at GitHub. A change that
    /// is marked already stays as it is, and nothing here takes the mark
    /// off again.
    ///
    /// # Errors
    ///
    /// Returns an error when there is no such change or the forge cannot be
    /// asked, and [`ForgeError::Refused`] when the forge does not let the
    /// engine mark changes.
    fn flag(&self, id: &ChangeId) -> Result<(), ForgeError>;

    /// What people asked of the engine through the forge. A forge at which
    /// the campaign has no place for that answers that nobody asked for
    /// anything.
    ///
    /// # Errors
    ///
    /// Returns an error when the forge cannot be asked, or when the place
    /// the campaign is steered from is not there.
    fn control_signals(&self) -> Result<ControlSignals, ForgeError>;

    /// Puts the note known by `marker` at the place the campaign is steered
    /// from ([`ControlSignals::place`]), replacing the earlier note with
    /// that marker if there is one: this is where the engine says what it
    /// made of a signal. Without such a place nothing is written.
    ///
    /// # Errors
    ///
    /// Returns an error when the marker is unusable or the forge cannot be
    /// asked.
    fn note_control(&self, marker: &str, body: &str) -> Result<(), ForgeError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| (*name).to_owned()).collect()
    }

    #[test]
    fn one_failed_check_decides_and_no_checks_are_not_a_pass() {
        let mut summary = CheckSummary::default();
        assert_eq!(summary.state(), CheckState::None);

        summary.passed = names(&["build"]);
        assert_eq!(summary.state(), CheckState::Passed);

        summary.pending = names(&["test"]);
        assert_eq!(summary.state(), CheckState::Pending);

        summary.failed = names(&["lint"]);
        assert_eq!(summary.state(), CheckState::Failed);

        summary.pending.clear();
        assert_eq!(summary.state(), CheckState::Failed);
    }

    #[test]
    fn a_change_id_is_the_text_it_was_made_from() {
        let id = ChangeId::new("treadmill/i000007-dice");
        assert_eq!(id.as_str(), "treadmill/i000007-dice");
        assert_eq!(id.to_string(), "treadmill/i000007-dice");
        assert_eq!(ChangeState::Open.name(), "open");
        assert_eq!(ChangeState::Merged { commit: None }.name(), "merged");
        assert_eq!(ChangeState::Closed { reason: None }.name(), "closed");
    }
}
