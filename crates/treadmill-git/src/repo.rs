//! Repositories, refs and remotes.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use crate::error::Error;
use crate::name::{Oid, branch_ref, is_valid_branch_name};
use crate::run::{Git, Reach};

/// How many steps back [`Git::has_content_of`] looks.
pub(crate) const MAX_WALKED: u32 = 100;

/// What a push did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pushed {
    /// The remote branch already pointed at the commit.
    UpToDate,
    /// The remote branch was created or moved forward.
    Updated,
}

/// Whether `name` can name a remote: letters, digits, `-` and `_`, starting
/// with a letter or digit.
fn is_valid_remote_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    bytes
        .next()
        .is_some_and(|byte| byte.is_ascii_alphanumeric())
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
        && name.len() <= 64
}

pub(crate) fn check_branch(name: &str) -> Result<(), Error> {
    if is_valid_branch_name(name) {
        Ok(())
    } else {
        Err(Error::InvalidBranch(name.to_owned()))
    }
}

fn check_remote(name: &str) -> Result<(), Error> {
    if is_valid_remote_name(name) {
        Ok(())
    } else {
        Err(Error::InvalidRemote(name.to_owned()))
    }
}

/// `path` with symbolic links resolved, also when its last part does not
/// exist yet.
pub(crate) fn canonical(path: &Path) -> PathBuf {
    if let Ok(resolved) = fs::canonicalize(path) {
        return resolved;
    }
    match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) if !parent.as_os_str().is_empty() => {
            canonical(parent).join(name)
        }
        _ => path.to_owned(),
    }
}

/// What a repository in a directory of this machine looks like from
/// outside, as far as it matters to somebody who pushes to it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteLayout {
    /// True when the repository has no working tree of its own.
    pub bare: bool,
    /// The branch its working tree is on, when it has one and is on a
    /// branch.
    pub checked_out: Option<String>,
    /// Its `receive.denyCurrentBranch` setting, when it has one. Without it
    /// git refuses a push to the checked-out branch.
    pub deny_current_branch: Option<String>,
}

impl RemoteLayout {
    /// Whether a push to `branch` is refused because the branch is checked
    /// out there and nothing says the push may update it.
    #[must_use]
    pub fn refuses_push_to(&self, branch: &str) -> bool {
        !self.bare
            && self.checked_out.as_deref() == Some(branch)
            && !matches!(
                self.deny_current_branch.as_deref(),
                Some("ignore" | "warn" | "updateInstead" | "false")
            )
    }
}

impl Git {
    /// Looks at the repository in `dir`, which somebody else owns: nothing
    /// is changed. Returns `None` when `dir` is not a repository.
    ///
    /// This serves one question of the health check: will a merge, which is
    /// a push to the base branch, be accepted there?
    ///
    /// # Errors
    ///
    /// Returns an error when git cannot be run.
    pub fn inspect_remote_directory(&self, dir: &Path) -> Result<Option<RemoteLayout>, Error> {
        if !dir.is_dir() {
            return Ok(None);
        }
        let bare = self.run(dir, &["rev-parse", "--is-bare-repository"], Reach::Local)?;
        if bare.code != 0 {
            return Ok(None);
        }
        let bare = bare.text() == "true";
        let head = self.run(
            dir,
            &["symbolic-ref", "--quiet", "--short", "HEAD"],
            Reach::Local,
        )?;
        let setting = self.run(
            dir,
            &["config", "--get", "receive.denyCurrentBranch"],
            Reach::Local,
        )?;
        Ok(Some(RemoteLayout {
            bare,
            checked_out: (!bare && head.code == 0).then(|| head.text()),
            deny_current_branch: (setting.code == 0).then(|| setting.text()),
        }))
    }

    pub(crate) fn check_owned(&self, branch: &str) -> Result<(), Error> {
        check_branch(branch)?;
        if self.owns(branch) {
            Ok(())
        } else {
            Err(Error::NotOwned {
                branch: branch.to_owned(),
                prefix: self.options().owned_prefix.clone(),
            })
        }
    }

    /// Reads one line with an object id, or `None` when git said "no such
    /// thing" with exit code 1.
    pub(crate) fn optional_oid(&self, dir: &Path, args: &[&str]) -> Result<Option<Oid>, Error> {
        let output = self.run(dir, args, Reach::Local)?;
        match output.code {
            0 => output
                .text()
                .parse()
                .map(Some)
                .map_err(|_| output.unexpected("not an object id")),
            1 => Ok(None),
            _ => Err(output.failed()),
        }
    }

    /// Makes `dir` a bare repository whose remote `remote` points at `url`.
    ///
    /// Safe to repeat: an existing repository is kept, and only the remote's
    /// address is corrected if it differs. The engine keeps its own
    /// repository like this, apart from anybody's checkout, and hangs its
    /// working trees off it.
    ///
    /// # Errors
    ///
    /// Returns an error when `dir` exists and is something other than a bare
    /// repository of its own, or when git fails.
    pub fn ensure_repository(&self, dir: &Path, remote: &str, url: &str) -> Result<(), Error> {
        check_remote(remote)?;
        fs::create_dir_all(dir).map_err(|source| Error::Io {
            what: "cannot create the repository directory",
            path: dir.to_owned(),
            source,
        })?;

        let empty = fs::read_dir(dir)
            .map_err(|source| Error::Io {
                what: "cannot read the repository directory",
                path: dir.to_owned(),
                source,
            })?
            .next()
            .is_none();
        if empty {
            self.run_ok(dir, &["init", "--quiet", "--bare", "."], Reach::Local)?;
        }

        // A directory inside somebody else's repository would answer with
        // that repository. Only a repository that is this very directory
        // counts.
        let probe = self.run(dir, &["rev-parse", "--absolute-git-dir"], Reach::Local)?;
        let own = probe.code == 0 && canonical(Path::new(&probe.text())) == canonical(dir);
        if !own {
            return Err(Error::NotARepository {
                path: dir.to_owned(),
            });
        }

        let key = format!("remote.{remote}.url");
        let current = self.run(dir, &["config", "--get", &key], Reach::Local)?;
        match current.code {
            0 if current.text() == url => {}
            0 => {
                self.run_ok(dir, &["remote", "set-url", remote, url], Reach::Local)?;
            }
            1 => {
                self.run_ok(dir, &["remote", "add", remote, url], Reach::Local)?;
            }
            _ => return Err(current.failed()),
        }
        Ok(())
    }

    /// The commit a local branch points at, if the branch exists.
    ///
    /// # Errors
    ///
    /// Returns an error when the name is unusable or git fails.
    pub fn branch_head(&self, repo: &Path, branch: &str) -> Result<Option<Oid>, Error> {
        check_branch(branch)?;
        let rev = format!("{}^{{commit}}", branch_ref(branch));
        self.optional_oid(repo, &["rev-parse", "--verify", "--quiet", &rev])
    }

    /// The commit that `remote`'s branch pointed at when it was last
    /// fetched, if it has been fetched.
    ///
    /// # Errors
    ///
    /// Returns an error when a name is unusable or git fails.
    pub fn tracking_head(
        &self,
        repo: &Path,
        remote: &str,
        branch: &str,
    ) -> Result<Option<Oid>, Error> {
        check_remote(remote)?;
        check_branch(branch)?;
        let rev = format!("refs/remotes/{remote}/{branch}^{{commit}}");
        self.optional_oid(repo, &["rev-parse", "--verify", "--quiet", &rev])
    }

    /// The commit checked out in a working tree.
    ///
    /// # Errors
    ///
    /// Returns an error when the working tree has no commit yet or git
    /// fails.
    pub fn head(&self, worktree: &Path) -> Result<Oid, Error> {
        let output = self.run_ok(
            worktree,
            &["rev-parse", "--verify", "--quiet", "HEAD^{commit}"],
            Reach::Local,
        )?;
        output
            .text()
            .parse()
            .map_err(|_| output.unexpected("not an object id"))
    }

    /// The tree of a commit.
    ///
    /// # Errors
    ///
    /// Returns an error when the commit is not in the repository or git
    /// fails.
    pub fn tree_of(&self, repo: &Path, commit: &Oid) -> Result<Oid, Error> {
        let rev = format!("{commit}^{{tree}}");
        let output = self.run_ok(
            repo,
            &["rev-parse", "--verify", "--quiet", &rev],
            Reach::Local,
        )?;
        output
            .text()
            .parse()
            .map_err(|_| output.unexpected("not an object id"))
    }

    /// Whether the repository has the commit.
    pub(crate) fn has_object(&self, repo: &Path, oid: &Oid) -> Result<bool, Error> {
        let rev = format!("{oid}^{{commit}}");
        let output = self.run(repo, &["cat-file", "-e", &rev], Reach::Local)?;
        Ok(output.code == 0)
    }

    /// Whether `ancestor` is `descendant` or one of the commits it is built
    /// on. A commit that the repository does not have is nobody's ancestor.
    ///
    /// # Errors
    ///
    /// Returns an error when git fails.
    pub fn is_ancestor(
        &self,
        repo: &Path,
        ancestor: &Oid,
        descendant: &Oid,
    ) -> Result<bool, Error> {
        if !self.has_object(repo, ancestor)? || !self.has_object(repo, descendant)? {
            return Ok(false);
        }
        let output = self.run(
            repo,
            &[
                "merge-base",
                "--is-ancestor",
                ancestor.as_str(),
                descendant.as_str(),
            ],
            Reach::Local,
        )?;
        match output.code {
            0 => Ok(true),
            1 => Ok(false),
            _ => Err(output.failed()),
        }
    }

    /// The best common ancestor of two commits, if they share history.
    ///
    /// # Errors
    ///
    /// Returns an error when git fails.
    pub fn merge_base(&self, repo: &Path, one: &Oid, other: &Oid) -> Result<Option<Oid>, Error> {
        self.optional_oid(repo, &["merge-base", one.as_str(), other.as_str()])
    }

    /// Whether `base` was given the content of `head` without its commits, as
    /// a squash or a rebase does: at some point on the way from the best
    /// common ancestor to `base`, every path that `head` changed since that
    /// ancestor was as `head` has it.
    ///
    /// False when `head` changed nothing, when what was taken in was altered
    /// on the way, and when `base` had other changes to one of the same
    /// files: nothing then shows that the work is in there. Only the last
    /// hundred steps of `base` are looked at.
    ///
    /// # Errors
    ///
    /// Returns an error when a commit is not in the repository or git
    /// fails.
    pub fn has_content_of(&self, repo: &Path, base: &Oid, head: &Oid) -> Result<bool, Error> {
        let Some(fork) = self.merge_base(repo, base, head)? else {
            return Ok(false);
        };
        let wanted = self.entries(repo, &fork, head)?;
        if wanted.is_empty() {
            return Ok(false);
        }
        let range = format!("{fork}..{base}");
        let most = format!("--max-count={MAX_WALKED}");
        let output = self.run_ok(
            repo,
            &["rev-list", "--first-parent", &most, &range, "--"],
            Reach::Local,
        )?;
        for line in output.text().lines() {
            let step: Oid = line
                .parse()
                .map_err(|_| output.unexpected("not a list of commits"))?;
            let there = self.entries(repo, &fork, &step)?;
            if wanted
                .iter()
                .all(|(path, entry)| there.get(path) == Some(entry))
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The paths that differ between two commits, each with the mode and
    /// the object it has in `to`.
    fn entries(
        &self,
        repo: &Path,
        from: &Oid,
        to: &Oid,
    ) -> Result<BTreeMap<Vec<u8>, Vec<u8>>, Error> {
        let output = self.run_ok(
            repo,
            &[
                "diff-tree",
                "-r",
                "-z",
                "--raw",
                "--no-renames",
                "--no-abbrev",
                from.as_str(),
                to.as_str(),
                "--",
            ],
            Reach::Local,
        )?;
        let unexpected = || output.unexpected("not a list of changes");
        let mut entries = BTreeMap::new();
        let mut tokens = output.stdout.split(|byte| *byte == 0);
        while let Some(record) = tokens.next().filter(|token| !token.is_empty()) {
            // `:<old mode> <new mode> <old object> <new object> <status>`
            let mut fields = record.split(|byte| *byte == b' ');
            let (Some(mode), Some(object)) = (fields.nth(1), fields.nth(1)) else {
                return Err(unexpected());
            };
            let path = tokens.next().ok_or_else(unexpected)?;
            entries.insert(path.to_vec(), [mode, object].join(&b' '));
        }
        Ok(entries)
    }

    /// The content of a file as it is in a commit or a tree, or `None` when
    /// there is no file at that path. A directory is not a file, and neither
    /// is the commit of another repository. For a symbolic link the content
    /// is the path it points to.
    ///
    /// This is how the engine reads its own configuration and the mission:
    /// from the base branch, never from a working tree that an agent has
    /// written to.
    ///
    /// # Errors
    ///
    /// Returns an error when git fails.
    pub fn read_file(
        &self,
        repo: &Path,
        commit: &Oid,
        path: &str,
    ) -> Result<Option<Vec<u8>>, Error> {
        let object = format!("{commit}:{path}");
        let Some(blob) = self.optional_oid(repo, &["rev-parse", "--verify", "--quiet", &object])?
        else {
            return Ok(None);
        };
        // A directory is a tree, and the commit of another repository is
        // an object this repository does not have.
        let kind = self.run(repo, &["cat-file", "-t", blob.as_str()], Reach::Local)?;
        if kind.code != 0 || kind.text() != "blob" {
            return Ok(None);
        }
        let output = self.run_ok(repo, &["cat-file", "blob", blob.as_str()], Reach::Local)?;
        Ok(Some(output.stdout))
    }

    /// How many bytes [`read_file`](Self::read_file) would return for the
    /// same file, or `None` where it returns `None`. The content is not
    /// read: git fails to hand over a file that is larger than what is kept
    /// of its output.
    ///
    /// # Errors
    ///
    /// Returns an error when git fails.
    pub fn file_size(&self, repo: &Path, commit: &Oid, path: &str) -> Result<Option<u64>, Error> {
        let object = format!("{commit}:{path}");
        let kind = self.run(repo, &["cat-file", "-t", &object], Reach::Local)?;
        if kind.code != 0 || kind.text() != "blob" {
            return Ok(None);
        }
        let output = self.run_ok(repo, &["cat-file", "-s", &object], Reach::Local)?;
        let size = output.text().parse();
        size.map(Some)
            .map_err(|_| output.unexpected("not a number of bytes"))
    }

    /// Asks the remote what its branch points at right now.
    ///
    /// # Errors
    ///
    /// Returns an error when a name is unusable, the remote cannot be
    /// reached or git fails.
    pub fn remote_branch(
        &self,
        repo: &Path,
        remote: &str,
        branch: &str,
    ) -> Result<Option<Oid>, Error> {
        check_remote(remote)?;
        check_branch(branch)?;
        let wanted = branch_ref(branch);
        let output = self.run_ok(
            repo,
            &["ls-remote", "--refs", remote, &wanted],
            Reach::Network,
        )?;
        for line in output.text().lines() {
            if let Some((oid, name)) = line.split_once('\t')
                && name == wanted
            {
                return oid
                    .parse()
                    .map(Some)
                    .map_err(|_| output.unexpected("not an object id"));
            }
        }
        Ok(None)
    }

    /// Fetches one branch of the remote and returns the commit it points at,
    /// or `None` when the remote has no such branch.
    ///
    /// # Errors
    ///
    /// Returns an error when a name is unusable, the remote cannot be
    /// reached or git fails.
    pub fn fetch_branch(
        &self,
        repo: &Path,
        remote: &str,
        branch: &str,
    ) -> Result<Option<Oid>, Error> {
        let tracking = format!("refs/remotes/{remote}/{branch}");
        // Asking first tells "there is no such branch" apart from every
        // other way a fetch can fail.
        if self.remote_branch(repo, remote, branch)?.is_none() {
            let _ = self.run(repo, &["update-ref", "-d", &tracking], Reach::Local)?;
            return Ok(None);
        }
        let refspec = format!("+{}:{tracking}", branch_ref(branch));
        self.run_ok(
            repo,
            &["fetch", "--quiet", "--no-tags", remote, &refspec],
            Reach::Network,
        )?;
        self.tracking_head(repo, remote, branch)
    }

    /// Makes the remote's branch point at `commit`, moving it forward only.
    fn push_commit(
        &self,
        repo: &Path,
        remote: &str,
        commit: &Oid,
        branch: &str,
    ) -> Result<Pushed, Error> {
        match self.remote_branch(repo, remote, branch)? {
            Some(there) if there == *commit => return Ok(Pushed::UpToDate),
            // Moving the branch must not drop commits. A commit this
            // repository has never seen cannot be part of what is pushed.
            Some(there) if !self.is_ancestor(repo, &there, commit)? => {
                return Err(Error::NonFastForward {
                    branch: branch.to_owned(),
                });
            }
            _ => {}
        }
        let refspec = format!("{commit}:{}", branch_ref(branch));
        let output = self.run(repo, &["push", "--quiet", remote, &refspec], Reach::Network)?;
        if output.code == 0 {
            return Ok(Pushed::Updated);
        }
        // The push was refused. Somebody may have moved the branch between
        // the look above and the push. The remote is asked once more, so
        // that the answer does not depend on the wording of git's message.
        match self.remote_branch(repo, remote, branch)? {
            Some(there) if there == *commit => Ok(Pushed::Updated),
            Some(there) if !self.is_ancestor(repo, &there, commit)? => Err(Error::NonFastForward {
                branch: branch.to_owned(),
            }),
            _ => Err(output.failed()),
        }
    }

    /// Pushes a branch the engine owns to the remote. The remote branch is
    /// created or moved forward; it is never rewound or overwritten.
    ///
    /// Safe to repeat: when the remote already has the commit, nothing is
    /// sent.
    ///
    /// # Errors
    ///
    /// Returns [`Error::NonFastForward`] when the remote branch has commits
    /// the local one lacks, [`Error::NotOwned`] for a branch outside the
    /// engine's prefix, and an error when the local branch does not exist or
    /// git fails.
    pub fn push_branch(&self, repo: &Path, remote: &str, branch: &str) -> Result<Pushed, Error> {
        self.check_owned(branch)?;
        let Some(local) = self.branch_head(repo, branch)? else {
            return Err(Error::NoSuchBranch {
                branch: branch.to_owned(),
            });
        };
        self.push_commit(repo, remote, &local, branch)
    }

    /// Moves a branch of the remote forward to `commit`. This is how a
    /// merge reaches the base branch when there is no forge to do it.
    ///
    /// Unlike [`push_branch`](Self::push_branch) this may touch a branch the
    /// engine does not own, so it is kept apart and does one thing only: a
    /// fast-forward. Safe to repeat.
    ///
    /// # Errors
    ///
    /// Returns [`Error::NonFastForward`] when `commit` does not contain what
    /// the remote branch has, and an error when git fails.
    pub fn advance_remote_branch(
        &self,
        repo: &Path,
        remote: &str,
        branch: &str,
        commit: &Oid,
    ) -> Result<Pushed, Error> {
        check_branch(branch)?;
        self.push_commit(repo, remote, commit, branch)
    }

    /// Deletes a local branch the engine owns. Returns whether there was
    /// one. A branch that is checked out in a working tree is not deleted.
    ///
    /// # Errors
    ///
    /// Returns [`Error::NotOwned`] for a branch outside the engine's prefix
    /// and an error when git fails.
    pub fn delete_branch(&self, repo: &Path, branch: &str) -> Result<bool, Error> {
        self.check_owned(branch)?;
        if self.branch_head(repo, branch)?.is_none() {
            return Ok(false);
        }
        self.run_ok(repo, &["branch", "--quiet", "-D", branch], Reach::Local)?;
        Ok(true)
    }

    /// How many objects of the repository are files of their own, outside
    /// any pack.
    ///
    /// # Errors
    ///
    /// Returns an error when git fails or its answer cannot be read.
    pub fn loose_objects(&self, repo: &Path) -> Result<u64, Error> {
        let output = self.run_ok(repo, &["count-objects"], Reach::Local)?;
        // `4153 objects, 16612 kilobytes`
        output
            .text()
            .split_whitespace()
            .next()
            .and_then(|count| count.parse().ok())
            .ok_or_else(|| output.unexpected("a count of objects"))
    }

    /// Puts every object of the repository into one pack. Nothing is
    /// thrown away: an object no branch leads to any more is packed with
    /// the rest (`--keep-unreachable`), since a record of the campaign may
    /// still name it. (Git packs such objects only into a repository that
    /// already has a pack, so the first call leaves them loose and the
    /// next one packs them.) The command runs to its end in the foreground.
    ///
    /// # Errors
    ///
    /// Returns an error when git fails.
    pub fn pack(&self, repo: &Path) -> Result<(), Error> {
        self.run_ok(
            repo,
            &["repack", "-a", "-d", "-l", "--keep-unreachable", "--quiet"],
            Reach::Local,
        )?;
        Ok(())
    }

    /// Deletes a branch the engine owns from the remote. Returns whether
    /// there was one.
    ///
    /// # Errors
    ///
    /// Returns [`Error::NotOwned`] for a branch outside the engine's prefix
    /// and an error when the remote cannot be reached or git fails.
    pub fn delete_remote_branch(
        &self,
        repo: &Path,
        remote: &str,
        branch: &str,
    ) -> Result<bool, Error> {
        self.check_owned(branch)?;
        let existed = self.remote_branch(repo, remote, branch)?.is_some();
        if existed {
            let refspec = format!(":{}", branch_ref(branch));
            self.run_ok(repo, &["push", "--quiet", remote, &refspec], Reach::Network)?;
        }
        let tracking = format!("refs/remotes/{remote}/{branch}");
        let _ = self.run(repo, &["update-ref", "-d", &tracking], Reach::Local)?;
        Ok(existed)
    }

    /// Keeps `commit` from being collected as garbage by pointing the ref
    /// `refs/treadmill/<key>` at it. Safe to repeat.
    ///
    /// # Errors
    ///
    /// Returns an error when the key is unusable or git fails.
    pub fn pin(&self, repo: &Path, key: &str, commit: &Oid) -> Result<(), Error> {
        check_branch(key)?;
        let name = format!("refs/treadmill/{key}");
        self.run_ok(repo, &["update-ref", &name, commit.as_str()], Reach::Local)?;
        Ok(())
    }

    /// The commit pinned under `key`, if any.
    ///
    /// # Errors
    ///
    /// Returns an error when the key is unusable or git fails.
    pub fn pinned(&self, repo: &Path, key: &str) -> Result<Option<Oid>, Error> {
        check_branch(key)?;
        let rev = format!("refs/treadmill/{key}^{{commit}}");
        self.optional_oid(repo, &["rev-parse", "--verify", "--quiet", &rev])
    }

    /// Removes the pin under `key`. Returns whether there was one.
    ///
    /// # Errors
    ///
    /// Returns an error when the key is unusable or git fails.
    pub fn unpin(&self, repo: &Path, key: &str) -> Result<bool, Error> {
        if self.pinned(repo, key)?.is_none() {
            return Ok(false);
        }
        let name = format!("refs/treadmill/{key}");
        self.run_ok(repo, &["update-ref", "-d", &name], Reach::Local)?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_names_are_plain_words() {
        for good in ["origin", "upstream-2", "a_b", "0"] {
            assert!(is_valid_remote_name(good), "{good:?}");
        }
        for bad in [
            "",
            "-origin",
            "a/b",
            "a b",
            "a.b",
            "--upload-pack=x",
            "ext::sh",
        ] {
            assert!(!is_valid_remote_name(bad), "{bad:?}");
        }
        assert!(!is_valid_remote_name(&"a".repeat(65)));
    }

    #[test]
    fn a_path_that_does_not_exist_yet_is_resolved_through_its_parent() {
        let dir = tempfile::tempdir().unwrap();
        let real = fs::canonicalize(dir.path()).unwrap();
        assert_eq!(canonical(dir.path()), real);
        assert_eq!(canonical(&dir.path().join("new")), real.join("new"));
        assert_eq!(
            canonical(&dir.path().join("a").join("b")),
            real.join("a").join("b")
        );
    }
}
