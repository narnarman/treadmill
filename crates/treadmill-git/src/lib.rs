//! The git operations of the Treadmill engine.
//!
//! The engine does its version control itself: agents only change files in
//! a working tree, and committing, pushing and merging are steps of the
//! engine. This crate is those steps, as calls to the `git` command line.
//!
//! Three things shape it.
//!
//! * **Every operation can be repeated.** The engine may die between any two
//!   steps and run them again. Each operation here first looks at what is
//!   there (the working tree, the branch, the remote) and does only what is
//!   missing. [`Git::commit_all`] with nothing to commit, [`Git::push_branch`]
//!   to a remote that is up to date and [`Git::ensure_worktree`] for a tree
//!   that exists all succeed and say that nothing was done.
//! * **Git runs under supervision, with fixed settings.** Commands go
//!   through the process supervisor: a time limit, a cleared environment, a
//!   process group that is gone when the call returns. Hooks, pagers,
//!   editors, signing and external diff programs are switched off on the
//!   command line, because the repository's configuration and hook
//!   directory can be written by anything that can write the working tree,
//!   which includes the agent.
//! * **History is only ever added to.** There is no forced push, no reset
//!   and no rebase in this crate. A remote branch moves forward or the push
//!   fails with [`Error::NonFastForward`]. Branches are created and deleted
//!   only under the engine's own prefix.
//!
//! The command line is used instead of a library so that working trees,
//! transports and credentials behave exactly as the user's own git does.
//! The oldest supported release is [`MIN_VERSION`].
//!
//! # Example
//!
//! ```no_run
//! use std::path::Path;
//! use treadmill_git::{Git, Options};
//! use treadmill_proc::Cancel;
//!
//! # fn main() -> Result<(), treadmill_git::Error> {
//! let state = Path::new("/var/lib/treadmill/demo");
//! let git = Git::new(Options::new(state.join("tmp")), Cancel::new());
//! git.check_version()?;
//!
//! // The engine's own repository, apart from anybody's checkout.
//! let repo = state.join("repo");
//! git.ensure_repository(&repo, "origin", "https://example.com/demo.git")?;
//! let base = git.fetch_branch(&repo, "origin", "main")?.expect("the base branch");
//!
//! // One working tree and one branch per iteration.
//! let tree = state.join("worktrees/i000007");
//! let branch = "treadmill/i000007-dice-roller";
//! git.ensure_worktree(&repo, &tree, branch, &base)?;
//!
//! // ... an agent changes files in `tree` ...
//!
//! let done = git.commit_all(&tree, "Add a dice roller\n")?;
//! if done.created {
//!     git.push_branch(&repo, "origin", branch)?;
//! }
//! let change = git.diff(&repo, &base, &done.commit)?;
//! println!("{} files, +{} -{}", change.files.len(), change.added_lines(), change.deleted_lines());
//! # Ok(())
//! # }
//! ```

#[cfg(not(unix))]
compile_error!("treadmill-git runs git under the Unix process supervisor and supports Unix only");

mod commit;
mod diff;
mod error;
mod link;
mod name;
mod repo;
mod run;
mod store;
mod worktree;

pub use commit::{Committed, Ignored, Merged};
pub use diff::{ChangeKind, DiffSummary, EntryKind, FileChange};
pub use error::Error;
pub use name::{MAX_BRANCH_LEN, Oid, ParseOidError, is_valid_branch_name};
pub use repo::{Pushed, RemoteLayout};
pub use run::{Credential, Git, Identity, MIN_VERSION, Options, Version};
pub use store::{StoredFile, is_valid_stored_name};
pub use worktree::{Worktree, WorktreeOutcome};
