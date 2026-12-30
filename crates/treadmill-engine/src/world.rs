//! The real world behind the engine's interfaces: the system clock, the
//! state directory, git, and child processes.
//!
//! # The state directory
//!
//! ```text
//! <state>/ledger/      the journal and the snapshot (the command line's)
//! <state>/repo/        the engine's own bare repository
//! <state>/worktrees/   one working tree per open iteration: i000007
//! <state>/forge/       the records of the local forge
//! <state>/runs/        what each iteration ran and printed
//! <state>/control/     requests to a busy engine
//! <state>/scratch/     short-lived files of git commands
//! ```

use std::fs;
use std::io::{self, Read as _, Seek as _};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use treadmill_agent::{
    AgentError, AgentOutcome, AgentRequest, ApiExecutor, CommandExecutor, Executor as _,
};
use treadmill_core::{ExecutorConfig, PathChange, Timestamp};
use treadmill_git::{ChangeKind, EntryKind, Error as GitError, Git, Ignored, Merged, Oid};
use treadmill_ledger::write_atomic;
use treadmill_proc::Cancel;

use crate::control;
use crate::experiments::{ExperimentReport, ExperimentRun, run_experiments};
use crate::gates::{GateError, GateReport, GateRun, run_gates};
use crate::mirror::{Mirror, MirrorError, Mirrored, Standing};
use crate::names::{self, REMOTE};
use crate::ports::{
    Changed, Host, JournalMirror, MirrorState, PortError, Runner, StopRequest, TakeIn, Workspace,
    below,
};
use crate::wire::CurlWire;

/// The engine's bare repository, below the state directory.
pub const REPO_DIR: &str = "repo";
/// The working trees, below the state directory.
pub const WORKTREES_DIR: &str = "worktrees";
/// The records of the local forge, below the state directory.
pub const FORGE_DIR: &str = "forge";
/// How many objects may lie outside a pack before the repository is
/// packed. The engine's git never packs by itself (a command of the engine
/// starts nothing that outlives it), so without this every commit of every
/// iteration stays a few files for good. Packing reads the whole
/// repository, which is why it does not happen after every iteration.
pub const PACK_AT_LOOSE_OBJECTS: u64 = 2000;

/// The scratch directory of git commands, below the state directory.
pub const SCRATCH_DIR: &str = "scratch";

fn io_error(what: &str, path: &Path, error: &io::Error) -> PortError {
    PortError::new(format!("{what} {}: {error}", path.display()))
}

fn git_error(error: &GitError) -> PortError {
    PortError {
        interrupted: error.is_interruption(),
        ..PortError::from_error(error)
    }
}

/// The machine the engine runs on.
#[derive(Clone, Debug)]
pub struct SystemHost {
    state_dir: PathBuf,
}

impl SystemHost {
    /// The host of the campaign whose state is in `state_dir`.
    #[must_use]
    pub fn new(state_dir: impl Into<PathBuf>) -> Self {
        Self {
            state_dir: state_dir.into(),
        }
    }
}

impl Host for SystemHost {
    fn now(&self) -> Timestamp {
        // A clock outside the years 0 to 9999 is not one to argue with.
        Timestamp::try_from(SystemTime::now()).unwrap_or(Timestamp::MAX)
    }

    fn env_var(&self, name: &str) -> Option<Vec<u8>> {
        std::env::var_os(name).map(|value| value.as_encoded_bytes().to_vec())
    }

    fn run_dir(&self, relative: &str) -> PathBuf {
        below(&self.state_dir, relative)
    }

    fn forget_runs(&self, before: u64) -> Result<u64, PortError> {
        let runs = below(&self.state_dir, names::RUNS_DIR);
        let entries = match fs::read_dir(&runs) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(0),
            Err(error) => return Err(io_error("cannot read", &runs, &error)),
        };
        let mut forgotten = 0;
        for entry in entries {
            let entry = entry.map_err(|error| io_error("cannot read", &runs, &error))?;
            // Only what the engine named itself; a person's file stays.
            let old = entry
                .file_name()
                .to_str()
                .and_then(names::run_of)
                .is_some_and(|iter| iter < before);
            if old {
                let path = entry.path();
                fs::remove_dir_all(&path)
                    .map_err(|error| io_error("cannot remove", &path, &error))?;
                forgotten += 1;
            }
        }
        Ok(forgotten)
    }

    fn write_record(&self, relative: &str, content: &[u8]) -> Result<(), PortError> {
        let path = below(&self.state_dir, relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .map_err(|error| io_error("cannot create", parent, &error))?;
        }
        write_atomic(&path, content).map_err(|error| io_error("cannot write", &path, &error))
    }

    fn read_record(&self, relative: &str) -> Result<Option<Vec<u8>>, PortError> {
        let path = below(&self.state_dir, relative);
        match fs::read(&path) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(io_error("cannot read", &path, &error)),
        }
    }

    fn stop_request(&self) -> Option<StopRequest> {
        control::read_request(&self.state_dir)
    }

    fn clear_stop_request(&self) -> Result<(), PortError> {
        control::clear_request(&self.state_dir).map_err(|error| {
            io_error(
                "cannot remove",
                &control::request_path(&self.state_dir),
                &error,
            )
        })
    }
}

/// The repository of a campaign, through git.
#[derive(Debug)]
pub struct GitWorkspace {
    git: Arc<Git>,
    repo: PathBuf,
    trees: PathBuf,
    base: String,
}

/// The parts of a path inside a working tree, or what is wrong with it.
fn parts(path: &str) -> Result<Vec<&str>, PortError> {
    let refused = || PortError::new(format!("{path:?} is not a path inside the working tree"));
    if path.is_empty() || path.contains('\0') {
        return Err(refused());
    }
    let mut parts = Vec::new();
    for component in Path::new(path).components() {
        match component {
            Component::Normal(part) => match part.to_str() {
                // Nothing of the engine's reaches into git's own files.
                Some(".git") | None => return Err(refused()),
                Some(part) => parts.push(part),
            },
            _ => return Err(refused()),
        }
    }
    if parts.is_empty() {
        return Err(refused());
    }
    Ok(parts)
}

impl GitWorkspace {
    /// The workspace of a campaign: its repository in `repo`, its working
    /// trees under `trees`, and `base` as the branch changes are merged
    /// into.
    #[must_use]
    pub fn new(
        git: Arc<Git>,
        repo: impl Into<PathBuf>,
        trees: impl Into<PathBuf>,
        base: impl Into<String>,
    ) -> Self {
        let (repo, trees) = (repo.into(), trees.into());
        git.own_trees(&repo, &trees);
        Self {
            git,
            repo,
            trees,
            base: base.into(),
        }
    }

    /// The workspace in the usual places below a state directory.
    #[must_use]
    pub fn in_state_dir(git: Arc<Git>, state_dir: &Path, base: impl Into<String>) -> Self {
        Self::new(
            git,
            state_dir.join(REPO_DIR),
            state_dir.join(WORKTREES_DIR),
            base,
        )
    }

    /// Makes sure the engine's repository exists and points at `url`.
    ///
    /// # Errors
    ///
    /// Returns an error when the directory is in use for something else or
    /// git fails.
    pub fn prepare(&self, url: &str) -> Result<(), PortError> {
        self.git
            .ensure_repository(&self.repo, REMOTE, url)
            .map_err(|error| git_error(&error))
    }

    /// The engine's repository.
    #[must_use]
    pub fn repo(&self) -> &Path {
        &self.repo
    }

    /// Walks from the root of the working tree to the directory that holds
    /// `path`, without following a symbolic link. Returns the place of the
    /// file itself, or `None` when a directory on the way is missing or is
    /// not a directory. With `create`, missing directories are made.
    fn locate(&self, iter: u64, path: &str, create: bool) -> Result<Option<PathBuf>, PortError> {
        let parts = parts(path)?;
        let mut current = self.tree_dir(iter);
        let (last, directories) = parts.split_last().unwrap_or((&"", &[]));
        for part in directories {
            current.push(part);
            match fs::symlink_metadata(&current) {
                Ok(meta) if meta.is_dir() => {}
                Ok(_) => return Ok(None),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    if !create {
                        return Ok(None);
                    }
                    fs::create_dir(&current)
                        .map_err(|error| io_error("cannot create", &current, &error))?;
                }
                Err(error) => return Err(io_error("cannot look at", &current, &error)),
            }
        }
        current.push(last);
        Ok(Some(current))
    }

    fn git<T>(result: Result<T, GitError>) -> Result<T, PortError> {
        result.map_err(|error| git_error(&error))
    }
}

impl Workspace for GitWorkspace {
    fn fetch_base(&self) -> Result<Option<Oid>, PortError> {
        Self::git(self.git.fetch_branch(&self.repo, REMOTE, &self.base))
    }

    fn file_at(&self, commit: &Oid, path: &str) -> Result<Option<Vec<u8>>, PortError> {
        Self::git(self.git.read_file(&self.repo, commit, path))
    }

    fn size_at(&self, commit: &Oid, path: &str) -> Result<Option<u64>, PortError> {
        Self::git(self.git.file_size(&self.repo, commit, path))
    }

    fn diff(&self, from: &Oid, to: &Oid) -> Result<Vec<Changed>, PortError> {
        let summary = Self::git(self.git.diff(&self.repo, from, to))?;
        Ok(summary
            .files
            .into_iter()
            .map(|file| Changed {
                change: match file.kind {
                    ChangeKind::Added => PathChange::Added,
                    ChangeKind::Deleted => PathChange::Deleted,
                    ChangeKind::Modified | ChangeKind::TypeChanged => PathChange::Modified,
                },
                lines: file.lines,
                nested_repository: file.before == EntryKind::Gitlink
                    || file.after == EntryKind::Gitlink,
                symlink: file.after == EntryKind::Symlink,
                was_symlink: file.before == EntryKind::Symlink,
                path: file.path,
            })
            .collect())
    }

    fn tree_dir(&self, iter: u64) -> PathBuf {
        self.trees.join(names::label(iter))
    }

    fn wipe(&self, iter: u64) -> Result<(), PortError> {
        let branch = names::branch(iter);
        Self::git(self.git.remove_worktree(&self.repo, &self.tree_dir(iter)))?;
        Self::git(self.git.delete_branch(&self.repo, &branch))?;
        Self::git(self.git.delete_remote_branch(&self.repo, REMOTE, &branch))?;
        self.drop_revert_branch(iter)
    }

    fn ensure_tree(&self, iter: u64, start: &Oid) -> Result<Oid, PortError> {
        let dir = self.tree_dir(iter);
        fs::create_dir_all(&self.trees)
            .map_err(|error| io_error("cannot create", &self.trees, &error))?;
        Self::git(
            self.git
                .ensure_worktree(&self.repo, &dir, &names::branch(iter), start),
        )?;
        Self::git(self.git.head(&dir))
    }

    fn discard_tree(&self, iter: u64) -> Result<(), PortError> {
        Self::git(self.git.remove_worktree(&self.repo, &self.tree_dir(iter)))?;
        Ok(())
    }

    fn read(&self, iter: u64, path: &str, max_bytes: usize) -> Result<Option<Vec<u8>>, PortError> {
        let Some(file) = self.locate(iter, path, false)? else {
            return Ok(None);
        };
        match fs::symlink_metadata(&file) {
            Ok(meta) if meta.is_file() => {}
            Ok(_) => return Ok(None),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(io_error("cannot look at", &file, &error)),
        }
        let limit = u64::try_from(max_bytes)
            .unwrap_or(u64::MAX)
            .saturating_add(1);
        let mut bytes = Vec::new();
        fs::File::open(&file)
            .and_then(|opened| opened.take(limit).read_to_end(&mut bytes))
            .map_err(|error| io_error("cannot read", &file, &error))?;
        Ok(Some(bytes))
    }

    fn read_end(
        &self,
        iter: u64,
        path: &str,
        max_bytes: usize,
    ) -> Result<Option<(Vec<u8>, u64)>, PortError> {
        let Some(file) = self.locate(iter, path, false)? else {
            return Ok(None);
        };
        let length = match fs::symlink_metadata(&file) {
            Ok(meta) if meta.is_file() => meta.len(),
            Ok(_) => return Ok(None),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(io_error("cannot look at", &file, &error)),
        };
        let limit = u64::try_from(max_bytes).unwrap_or(u64::MAX);
        let mut bytes = Vec::new();
        fs::File::open(&file)
            .and_then(|mut opened| {
                opened.seek(io::SeekFrom::Start(length.saturating_sub(limit)))?;
                opened.take(limit).read_to_end(&mut bytes)
            })
            .map_err(|error| io_error("cannot read", &file, &error))?;
        Ok(Some((bytes, length)))
    }

    fn write(&self, iter: u64, path: &str, content: &[u8]) -> Result<(), PortError> {
        let Some(file) = self.locate(iter, path, true)? else {
            return Err(PortError::new(format!(
                "cannot write {path}: something on the way to it in the working tree is not a \
                 directory"
            )));
        };
        match fs::symlink_metadata(&file) {
            // A link is replaced by a file, never written through.
            Ok(meta) if meta.file_type().is_symlink() => fs::remove_file(&file)
                .map_err(|error| io_error("cannot replace the link", &file, &error))?,
            Ok(meta) if meta.is_dir() => {
                return Err(PortError::new(format!(
                    "cannot write {path}: there is a directory of that name in the working tree"
                )));
            }
            _ => {}
        }
        fs::write(&file, content).map_err(|error| io_error("cannot write", &file, &error))
    }

    fn list(&self, iter: u64, dir: &str) -> Result<Vec<String>, PortError> {
        // The directory is located like a file: its parents may not be
        // links, and neither may it.
        let Some(directory) = self.locate(iter, dir, false)? else {
            return Ok(Vec::new());
        };
        match fs::symlink_metadata(&directory) {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => return Ok(Vec::new()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(io_error("cannot look at", &directory, &error)),
        }
        let entries = fs::read_dir(&directory)
            .map_err(|error| io_error("cannot read", &directory, &error))?;
        let mut names = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|error| io_error("cannot read", &directory, &error))?;
            let is_file = entry.file_type().is_ok_and(|kind| kind.is_file());
            if let (true, Ok(name)) = (is_file, entry.file_name().into_string()) {
                names.push(name);
            }
        }
        names.sort_unstable();
        Ok(names)
    }

    fn snapshot(&self, iter: u64) -> Result<Oid, PortError> {
        Self::git(self.git.stage_all(&self.tree_dir(iter)))
    }

    fn commit(&self, iter: u64, parent: &Oid, message: &str) -> Result<Oid, PortError> {
        let tree = self.snapshot(iter)?;
        self.commit_tree(iter, &tree, parent, message)
    }

    fn commit_tree(
        &self,
        iter: u64,
        tree: &Oid,
        parent: &Oid,
        message: &str,
    ) -> Result<Oid, PortError> {
        Ok(Self::git(
            self.git
                .commit_snapshot(&self.tree_dir(iter), tree, parent, message),
        )?
        .commit)
    }

    fn restore(&self, iter: u64) -> Result<Oid, PortError> {
        let dir = self.tree_dir(iter);
        Self::git(self.git.restore_worktree(&dir))?;
        Self::git(self.git.head(&dir))
    }

    fn reset_to(&self, iter: u64, tree: &Oid) -> Result<(), PortError> {
        Self::git(
            self.git
                .restore_snapshot(&self.tree_dir(iter), tree, Ignored::Keep),
        )
    }

    fn lay_out(&self, iter: u64, tree: &Oid) -> Result<(), PortError> {
        Self::git(
            self.git
                .restore_snapshot(&self.tree_dir(iter), tree, Ignored::Remove),
        )
    }

    fn head(&self, iter: u64) -> Result<Option<Oid>, PortError> {
        Self::git(self.git.branch_head(&self.repo, &names::branch(iter)))
    }

    fn take_in(&self, iter: u64, base: &Oid, message: &str) -> Result<TakeIn, PortError> {
        let merged = Self::git(
            self.git
                .merge_into_worktree(&self.tree_dir(iter), base, message),
        )?;
        Ok(match merged {
            Merged::UpToDate => TakeIn::UpToDate,
            Merged::Merged { commit } => TakeIn::Merged { commit },
            Merged::Conflict { paths } => TakeIn::Conflict { paths },
        })
    }

    fn push(&self, iter: u64, commit: &Oid) -> Result<(), PortError> {
        let branch = names::branch(iter);
        if !self.git.owns(&branch) {
            return Err(PortError::new(format!(
                "the branch {branch} is outside the names the engine may push"
            )));
        }
        Self::git(
            self.git
                .advance_remote_branch(&self.repo, REMOTE, &branch, commit),
        )?;
        Ok(())
    }

    fn remote_head(&self, iter: u64) -> Result<Option<Oid>, PortError> {
        Self::git(
            self.git
                .remote_branch(&self.repo, REMOTE, &names::branch(iter)),
        )
    }

    fn drop_remote_branch(&self, iter: u64) -> Result<(), PortError> {
        Self::git(
            self.git
                .delete_remote_branch(&self.repo, REMOTE, &names::branch(iter)),
        )?;
        Ok(())
    }

    fn drop_local_branch(&self, iter: u64) -> Result<(), PortError> {
        Self::git(self.git.delete_branch(&self.repo, &names::branch(iter)))?;
        Ok(())
    }

    fn tidy(&self) -> Result<bool, PortError> {
        if Self::git(self.git.loose_objects(&self.repo))? < PACK_AT_LOOSE_OBJECTS {
            return Ok(false);
        }
        Self::git(self.git.pack(&self.repo))?;
        Ok(true)
    }

    fn push_revert(
        &self,
        iter: u64,
        merged: &Oid,
        subject: &str,
        message: &str,
    ) -> Result<Option<Oid>, PortError> {
        let branch = names::revert_branch(iter);
        if !self.git.owns(&branch) {
            return Err(PortError::new(format!(
                "the branch {branch} is outside the names the engine may push"
            )));
        }
        // A commit with another first line is not the one commit the engine
        // asked the forge to make.
        if Self::git(self.git.subject(&self.repo, merged))? != subject.trim() {
            return Ok(None);
        }
        // An engine that died after its push left the branch behind. Its
        // commit is used again: a second one would have another name, and
        // the change that was proposed for the first would not be about it.
        if let Some(there) = Self::git(self.git.remote_branch(&self.repo, REMOTE, &branch))? {
            if Self::git(self.git.undoes(&self.repo, &there, merged))? {
                return Ok(Some(there));
            }
            return Err(PortError::new(format!(
                "the remote has a branch {branch} at {}, which is not the undoing of {}",
                there.short(12),
                merged.short(12)
            )));
        }
        let Some(commit) = Self::git(self.git.undo(&self.repo, merged, message))? else {
            return Ok(None);
        };
        Self::git(
            self.git
                .advance_remote_branch(&self.repo, REMOTE, &branch, &commit),
        )?;
        Ok(Some(commit))
    }

    fn drop_revert_branch(&self, iter: u64) -> Result<(), PortError> {
        Self::git(
            self.git
                .delete_remote_branch(&self.repo, REMOTE, &names::revert_branch(iter)),
        )?;
        Ok(())
    }
}

/// The copy of the journal at the campaign's remote, through git.
#[derive(Debug)]
pub struct GitMirror {
    git: Arc<Git>,
    repo: PathBuf,
    ledger: PathBuf,
    scratch: PathBuf,
}

impl GitMirror {
    /// The mirror of the journal in `ledger`, pushed from the engine's
    /// repository in `repo`. `scratch` is a directory for files that live
    /// for one call.
    #[must_use]
    pub fn new(
        git: Arc<Git>,
        repo: impl Into<PathBuf>,
        ledger: impl Into<PathBuf>,
        scratch: impl Into<PathBuf>,
    ) -> Self {
        Self {
            git,
            repo: repo.into(),
            ledger: ledger.into(),
            scratch: scratch.into(),
        }
    }

    /// The mirror on `branch`, for what this module does not pass on:
    /// reading a journal back.
    #[must_use]
    pub fn on<'a>(&'a self, branch: &'a str, known_secrets: &'a [&'a [u8]]) -> Mirror<'a> {
        Mirror {
            git: &self.git,
            repo: &self.repo,
            remote: REMOTE,
            branch,
            ledger: &self.ledger,
            scratch: &self.scratch,
            known_secrets,
        }
    }
}

/// What a failure of the mirror is to the engine.
#[must_use]
pub fn mirror_error(error: &MirrorError) -> PortError {
    PortError {
        interrupted: matches!(error, MirrorError::Git(git) if git.is_interruption()),
        ..PortError::from_error(error)
    }
}

impl JournalMirror for GitMirror {
    fn look(&self, branch: &str) -> Result<MirrorState, PortError> {
        match self.on(branch, &[]).look() {
            Ok(Standing::Absent) => Ok(MirrorState::Follows { head_seq: 0 }),
            Ok(Standing::Ours { head, .. }) => Ok(MirrorState::Follows {
                head_seq: head.map_or(0, |head| head.seq),
            }),
            Ok(Standing::Diverged { detail }) => Ok(MirrorState::Diverged { detail }),
            Err(error) => Err(mirror_error(&error)),
        }
    }

    fn publish(&self, branch: &str, known_secrets: &[&[u8]]) -> Result<MirrorState, PortError> {
        match self.on(branch, known_secrets).publish() {
            Ok(Mirrored::UpToDate { head_seq } | Mirrored::Published { head_seq, .. }) => {
                Ok(MirrorState::Follows { head_seq })
            }
            Ok(Mirrored::Diverged { detail }) => Ok(MirrorState::Diverged { detail }),
            Err(error) => Err(mirror_error(&error)),
        }
    }
}

/// Gates and agents as child processes under the supervisor.
#[derive(Clone, Copy, Debug, Default)]
pub struct ProcessRunner;

impl Runner for ProcessRunner {
    fn gates(&self, run: &GateRun<'_>, cancel: &Cancel) -> Result<GateReport, GateError> {
        run_gates(run, cancel)
    }

    fn experiments(
        &self,
        run: &ExperimentRun<'_>,
        cancel: &Cancel,
    ) -> Result<ExperimentReport, GateError> {
        run_experiments(run, cancel)
    }

    fn agent(
        &self,
        executor: &ExecutorConfig,
        request: &AgentRequest<'_>,
        cancel: &Cancel,
    ) -> Result<AgentOutcome, AgentError> {
        // An agent that cannot start because the machine does not allow
        // the confinement has not failed at its work: no attempt is spent
        // on it.
        if !request.sandbox.is_none() {
            crate::gates::private_dir(request.out_dir)
                .map_err(|error| error.to_string())
                .and_then(|()| {
                    crate::sandbox::check(request.sandbox, request.workdir, request.out_dir, cancel)
                })
                .map_err(|reason| {
                    AgentError::InvalidRequest(format!("cannot confine the agent: {reason}"))
                })?;
        }
        let Some(api) = &executor.api else {
            return CommandExecutor::new(executor.clone()).run(request, cancel);
        };
        // Read at the moment of the call, so that a key that was changed
        // is the one that is used.
        let key = match &api.api_key_env {
            None => None,
            Some(variable) => match std::env::var(variable) {
                Ok(key) if !key.trim().is_empty() => Some(key.trim().to_owned()),
                _ => {
                    return Err(AgentError::InvalidRequest(format!(
                        "the executor {} takes its key from the environment variable \
                         {variable}, which is not set for this process",
                        executor.name
                    )));
                }
            },
        };
        ApiExecutor::new(executor.clone(), &CurlWire, key).run(request, cancel)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_plain_relative_paths_lead_into_a_working_tree() {
        assert_eq!(parts("a/b/c.txt").unwrap(), ["a", "b", "c.txt"]);
        assert_eq!(
            parts(".treadmill/backlog").unwrap(),
            [".treadmill", "backlog"]
        );
        for bad in [
            "",
            "/etc/passwd",
            "../outside",
            "a/../../outside",
            "./a",
            ".git/config",
            "a/.git/hooks/pre-commit",
            "a\0b",
        ] {
            assert!(parts(bad).is_err(), "{bad:?}");
        }
    }
}
