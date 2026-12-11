//! Staging, committing and merging in a working tree, and building a squash
//! commit without one.

use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};

use crate::error::Error;
use crate::name::Oid;
use crate::run::{Git, Reach};

/// What [`Git::commit_all`] did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Committed {
    /// The commit the working tree is on now.
    pub commit: Oid,
    /// False when there was nothing to commit and `commit` is the one that
    /// was already there.
    pub created: bool,
}

/// What [`Git::merge_into_worktree`] did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Merged {
    /// The working tree already contained the other commit.
    UpToDate,
    /// A merge commit was made.
    Merged {
        /// The merge commit.
        commit: Oid,
    },
    /// The two sides changed the same places. Nothing was changed: the
    /// attempt was undone.
    Conflict {
        /// The files with conflicts.
        paths: Vec<String>,
    },
}

impl Git {
    /// Writes `message` to a file of its own in the scratch directory.
    fn message_file(&self, message: &str) -> Result<MessageFile, Error> {
        let scratch = &self.options().scratch;
        let io = |what: &'static str, path: &Path| {
            let path = path.to_owned();
            move |source| Error::Io { what, path, source }
        };
        fs::create_dir_all(scratch).map_err(io("cannot create the scratch directory", scratch))?;
        let file = tempfile_in(scratch);
        fs::write(&file, message).map_err(io("cannot write the commit message to", &file))?;
        Ok(MessageFile(file))
    }

    /// Records everything in the working tree (new, changed and deleted
    /// files, minus what `.gitignore` excludes) in the index and returns the
    /// id of the resulting tree.
    ///
    /// The id is a fingerprint of the state of the code: two working trees
    /// with the same content give the same id, whatever happened in between.
    ///
    /// # Errors
    ///
    /// Returns an error when git fails.
    pub fn stage_all(&self, worktree: &Path) -> Result<Oid, Error> {
        self.run_ok(worktree, &["add", "--all", "--", "."], Reach::Local)?;
        let output = self.run_ok(worktree, &["write-tree"], Reach::Local)?;
        output
            .text()
            .parse()
            .map_err(|_| output.unexpected("not an object id"))
    }

    /// Commits everything in the working tree, if anything has changed.
    ///
    /// Safe to repeat: a second call finds nothing to commit and returns the
    /// commit of the first with `created: false`. The message is stored as
    /// given.
    ///
    /// # Errors
    ///
    /// Returns an error when the working tree has no commit yet, the message
    /// is empty, or git fails.
    pub fn commit_all(&self, worktree: &Path, message: &str) -> Result<Committed, Error> {
        let staged = self.stage_all(worktree)?;
        let head = self.head(worktree)?;
        if staged == self.tree_of(worktree, &head)? {
            return Ok(Committed {
                commit: head,
                created: false,
            });
        }
        let file = self.message_file(message)?;
        let args: [&OsStr; 6] = [
            "commit".as_ref(),
            "--quiet".as_ref(),
            "--no-verify".as_ref(),
            "--cleanup=verbatim".as_ref(),
            "-F".as_ref(),
            file.0.as_os_str(),
        ];
        self.run_ok(worktree, &args, Reach::Local)?;
        Ok(Committed {
            commit: self.head(worktree)?,
            created: true,
        })
    }

    /// Commits the content `tree`, an id that [`stage_all`](Self::stage_all)
    /// returned earlier, on the branch of the working tree. Files that were
    /// written to the working tree since then are not part of the commit.
    ///
    /// This is how what was judged becomes what is committed: the gates run
    /// between the look at the tree and the commit, and whatever they leave
    /// lying around stays out. Afterwards the working tree may differ from
    /// its commit; [`restore_worktree`](Self::restore_worktree) makes them
    /// equal.
    ///
    /// Safe to repeat: when the branch already ends in a commit with this
    /// content, that commit is returned with `created: false`.
    ///
    /// # Errors
    ///
    /// Returns an error when the repository does not have the tree, the
    /// message is empty, or git fails.
    pub fn commit_snapshot(
        &self,
        worktree: &Path,
        tree: &Oid,
        message: &str,
    ) -> Result<Committed, Error> {
        let head = self.head(worktree)?;
        if *tree == self.tree_of(worktree, &head)? {
            return Ok(Committed {
                commit: head,
                created: false,
            });
        }
        // The index becomes exactly the tree; the files are left alone.
        self.run_ok(worktree, &["read-tree", tree.as_str()], Reach::Local)?;
        let file = self.message_file(message)?;
        let args: [&OsStr; 6] = [
            "commit".as_ref(),
            "--quiet".as_ref(),
            "--no-verify".as_ref(),
            "--cleanup=verbatim".as_ref(),
            "-F".as_ref(),
            file.0.as_os_str(),
        ];
        self.run_ok(worktree, &args, Reach::Local)?;
        Ok(Committed {
            commit: self.head(worktree)?,
            created: true,
        })
    }

    /// Makes the working tree hold exactly what its last commit holds:
    /// changed files are put back, and files git does not track are removed.
    /// Files that `.gitignore` excludes stay, so build caches survive.
    ///
    /// This is how a tree is prepared for judging a commit: commands that
    /// ran earlier may have left files behind, and what is judged must be
    /// what is merged.
    ///
    /// Safe to repeat.
    ///
    /// # Errors
    ///
    /// Returns an error when the working tree has no commit yet or git
    /// fails.
    pub fn restore_worktree(&self, worktree: &Path) -> Result<(), Error> {
        if self.merge_in_progress(worktree)? {
            self.run_ok(worktree, &["merge", "--abort"], Reach::Local)?;
        }
        self.run_ok(
            worktree,
            &["reset", "--quiet", "--hard", "HEAD"],
            Reach::Local,
        )?;
        // Twice --force: a repository somebody made inside the tree goes too.
        self.run_ok(
            worktree,
            &["clean", "--quiet", "--force", "--force", "-d"],
            Reach::Local,
        )?;
        Ok(())
    }

    /// Makes the working tree hold exactly the content `tree`, an id that
    /// [`stage_all`](Self::stage_all) returned earlier: files changed since
    /// are put back, files that the snapshot lacks are removed. Files that
    /// `.gitignore` excludes stay. The branch and its commits are not
    /// touched.
    ///
    /// This is how the work of an agent is set apart from what a gate did to
    /// the tree afterwards: the look at the tree is taken first, and the
    /// tree is put back to it before and after the gates run.
    ///
    /// Safe to repeat.
    ///
    /// # Errors
    ///
    /// Returns an error when the repository does not have the tree or git
    /// fails.
    pub fn restore_snapshot(&self, worktree: &Path, tree: &Oid) -> Result<(), Error> {
        // Like `reset --hard`, for a tree and without moving the branch.
        self.run_ok(
            worktree,
            &["read-tree", "--reset", "-u", tree.as_str()],
            Reach::Local,
        )?;
        self.run_ok(
            worktree,
            &["clean", "--quiet", "--force", "--force", "-d"],
            Reach::Local,
        )?;
        Ok(())
    }

    /// Whether a merge was started in the working tree and not finished.
    fn merge_in_progress(&self, worktree: &Path) -> Result<bool, Error> {
        let output = self.run(
            worktree,
            &["rev-parse", "--verify", "--quiet", "MERGE_HEAD"],
            Reach::Local,
        )?;
        Ok(output.code == 0)
    }

    /// Merges the commit `other` into the branch checked out in `worktree`.
    ///
    /// This is how a branch catches up with a base branch that has moved.
    /// The working tree must have nothing uncommitted. On a conflict the
    /// merge is undone and the files in conflict are reported; the working
    /// tree is then exactly as it was.
    ///
    /// Safe to repeat: a merge left half done by an earlier, interrupted
    /// call is undone first, and a merge that is already there is reported
    /// as [`Merged::UpToDate`].
    ///
    /// # Errors
    ///
    /// Returns [`Error::DirtyWorktree`] when there are uncommitted changes
    /// and an error when git fails.
    pub fn merge_into_worktree(
        &self,
        worktree: &Path,
        other: &Oid,
        message: &str,
    ) -> Result<Merged, Error> {
        if self.merge_in_progress(worktree)? {
            self.run_ok(worktree, &["merge", "--abort"], Reach::Local)?;
        }
        let head = self.head(worktree)?;
        if self.stage_all(worktree)? != self.tree_of(worktree, &head)? {
            return Err(Error::DirtyWorktree {
                path: worktree.to_owned(),
            });
        }
        if self.is_ancestor(worktree, other, &head)? {
            return Ok(Merged::UpToDate);
        }

        let file = self.message_file(message)?;
        let args: [&OsStr; 9] = [
            "merge".as_ref(),
            "--quiet".as_ref(),
            "--no-ff".as_ref(),
            "--no-edit".as_ref(),
            "--no-verify".as_ref(),
            "--cleanup=verbatim".as_ref(),
            "-F".as_ref(),
            file.0.as_os_str(),
            other.as_str().as_ref(),
        ];
        let output = self.run(worktree, &args, Reach::Local)?;
        match output.code {
            0 => Ok(Merged::Merged {
                commit: self.head(worktree)?,
            }),
            // Exit code 1 with a merge under way is a conflict. Anything
            // else is git refusing to start.
            1 if self.merge_in_progress(worktree)? => {
                let unmerged = self.run_ok(
                    worktree,
                    &["diff", "--name-only", "--diff-filter=U", "-z"],
                    Reach::Local,
                )?;
                let paths = unmerged
                    .stdout
                    .split(|byte| *byte == 0)
                    .filter(|path| !path.is_empty())
                    .map(|path| String::from_utf8_lossy(path).into_owned())
                    .collect();
                self.run_ok(worktree, &["merge", "--abort"], Reach::Local)?;
                Ok(Merged::Conflict { paths })
            }
            _ => Err(output.failed()),
        }
    }

    /// Makes one commit that carries all of `head`'s changes on top of
    /// `base`, and returns its id. No branch and no working tree is touched;
    /// the commit exists in the repository and nothing points at it yet.
    ///
    /// `head` must contain `base`: the commit's content is simply `head`'s
    /// tree. A branch that is behind its base has to be brought up to date
    /// first, which is also when conflicts show.
    ///
    /// # Errors
    ///
    /// Returns [`Error::NotDescendant`] when `head` does not contain `base`
    /// and an error when git fails.
    pub fn squash(&self, repo: &Path, base: &Oid, head: &Oid, message: &str) -> Result<Oid, Error> {
        if !self.is_ancestor(repo, base, head)? {
            return Err(Error::NotDescendant {
                base: base.clone(),
                head: head.clone(),
            });
        }
        let tree = self.tree_of(repo, head)?;
        let file = self.message_file(message)?;
        let args: [&OsStr; 6] = [
            "commit-tree".as_ref(),
            tree.as_str().as_ref(),
            "-p".as_ref(),
            base.as_str().as_ref(),
            "-F".as_ref(),
            file.0.as_os_str(),
        ];
        let output = self.run_ok(repo, &args, Reach::Local)?;
        output
            .text()
            .parse()
            .map_err(|_| output.unexpected("not an object id"))
    }
}

/// A message file that is removed when it is no longer needed.
struct MessageFile(PathBuf);

impl Drop for MessageFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// A file name in `dir` that no other call in this process is using.
fn tempfile_in(dir: &Path) -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SERIAL: AtomicU64 = AtomicU64::new(0);
    dir.join(format!(
        "message-{}-{}",
        std::process::id(),
        SERIAL.fetch_add(1, Ordering::Relaxed)
    ))
}
