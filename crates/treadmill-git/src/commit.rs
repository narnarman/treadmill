//! Staging, committing and merging in a working tree, and building a squash
//! commit without one.

use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::ffi::OsStrExt as _;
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

/// What becomes of the files that `.gitignore` excludes when a working tree
/// is put back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ignored {
    /// They stay where they are, so a build cache survives.
    Keep,
    /// They are removed, as nothing of them is in any commit.
    Remove,
}

/// A repository that lies inside the working tree.
struct Nested {
    path: OsString,
    /// The commit the index had it at.
    commit: String,
}

/// The path in one entry of `git ls-files --stage -z`, which has the mode,
/// the object and the stage in front of it.
fn path_of_entry(entry: &[u8]) -> Option<&[u8]> {
    let tab = entry.iter().position(|byte| *byte == b'\t')?;
    Some(&entry[tab + 1..])
}

impl Git {
    /// Writes `message` to a file of its own in the scratch directory.
    pub(crate) fn message_file(&self, message: &str) -> Result<MessageFile, Error> {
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
    /// So a file that an earlier look recorded, and that `.gitignore`
    /// excludes by now, is not part of it, unless the last commit has it.
    ///
    /// # Errors
    ///
    /// Returns an error when git fails.
    pub fn stage_all(&self, worktree: &Path) -> Result<Oid, Error> {
        self.forget_ignored(worktree)?;
        let nested = self.forget_nested(worktree)?;
        self.run_ok(worktree, &["add", "--all", "--", "."], Reach::Local)?;
        self.recall_nested(worktree, &nested)?;
        let output = self.run_ok(worktree, &["write-tree"], Reach::Local)?;
        output
            .text()
            .parse()
            .map_err(|_| output.unexpected("not an object id"))
    }

    /// Takes files out of the index that `.gitignore` excludes and that the
    /// last commit does not have. Git goes on tracking what is in the index
    /// whatever `.gitignore` says; what is there without being committed
    /// was put there by an earlier look at the tree.
    fn forget_ignored(&self, worktree: &Path) -> Result<(), Error> {
        let listed = self.run_ok(
            worktree,
            &[
                "ls-files",
                "--cached",
                "--ignored",
                "--exclude-standard",
                "-z",
            ],
            Reach::Local,
        )?;
        if listed.stdout.is_empty() {
            return Ok(());
        }
        let committed = self.run_ok(
            worktree,
            &["ls-tree", "-r", "-z", "--name-only", "--full-tree", "HEAD"],
            Reach::Local,
        )?;
        let committed: HashSet<&[u8]> = committed.stdout.split(|byte| *byte == 0).collect();
        let gone: Vec<&[u8]> = listed
            .stdout
            .split(|byte| *byte == 0)
            .filter(|path| !path.is_empty() && !committed.contains(path))
            .collect();
        // So many at a time that the command line stays well below what a
        // system takes.
        for some in gone.chunks(200) {
            let mut args: Vec<&OsStr> = vec![
                "update-index".as_ref(),
                "--force-remove".as_ref(),
                "--".as_ref(),
            ];
            args.extend(some.iter().map(|path| OsStr::from_bytes(path)));
            self.run_ok(worktree, &args, Reach::Local)?;
        }
        Ok(())
    }

    /// Takes repositories that lie inside the working tree out of the index
    /// and returns them, each with the commit it was recorded at. `git add`
    /// puts them in again, as the commit each is on now.
    ///
    /// For one that is in the index already, `git add` would look for
    /// changes by running git inside it. The engine has no business in a
    /// repository it did not make.
    fn forget_nested(&self, worktree: &Path) -> Result<Vec<Nested>, Error> {
        let listed = self.run_ok(worktree, &["ls-files", "--stage", "-z"], Reach::Local)?;
        let mut nested: Vec<Nested> = Vec::new();
        for entry in listed.stdout.split(|byte| *byte == 0) {
            let Some(path) = path_of_entry(entry) else {
                continue;
            };
            let Some(commit) = entry
                .strip_prefix(b"160000 ")
                .and_then(|rest| rest.split(|byte| *byte == b' ').next())
            else {
                continue;
            };
            let path = OsStr::from_bytes(path);
            if fs::symlink_metadata(worktree.join(path).join(".git")).is_err()
                || nested.last().is_some_and(|last| last.path == path)
            {
                continue;
            }
            nested.push(Nested {
                path: path.to_owned(),
                commit: String::from_utf8_lossy(commit).into_owned(),
            });
        }
        // One that the last commit has and the index does not was taken out
        // by a look at the tree that did not get to its end: `git add`
        // failed, or the engine died. It is still there, so it goes back.
        let committed = self.run(
            worktree,
            &["ls-tree", "-r", "-z", "--full-tree", "HEAD"],
            Reach::Local,
        )?;
        let in_index: HashSet<&[u8]> = listed
            .stdout
            .split(|byte| *byte == 0)
            .filter_map(path_of_entry)
            .collect();
        let lost: Vec<Nested> = committed
            .stdout
            .split(|byte| *byte == 0)
            .filter(|_| committed.code == 0)
            .filter_map(|entry| {
                let path = path_of_entry(entry)?;
                let commit = entry
                    .strip_prefix(b"160000 commit ")?
                    .split(|byte| *byte == b'\t')
                    .next()?;
                let path = (!in_index.contains(path)).then(|| OsStr::from_bytes(path))?;
                fs::symlink_metadata(worktree.join(path).join(".git")).ok()?;
                Some(Nested {
                    path: path.to_owned(),
                    commit: String::from_utf8_lossy(commit).into_owned(),
                })
            })
            .collect();
        for one in &nested {
            let args: [&OsStr; 4] = [
                "update-index".as_ref(),
                "--force-remove".as_ref(),
                "--".as_ref(),
                &one.path,
            ];
            self.run_ok(worktree, &args, Reach::Local)?;
        }
        nested.extend(lost);
        Ok(nested)
    }

    /// Puts back what [`forget_nested`](Self::forget_nested) took out and
    /// `git add` did not put in again: it passes over what `.gitignore`
    /// excludes, also when that was tracked before.
    fn recall_nested(&self, worktree: &Path, nested: &[Nested]) -> Result<(), Error> {
        for one in nested {
            // The entry itself, or files below it when it is no longer a
            // repository.
            let args: [&OsStr; 5] = [
                "--literal-pathspecs".as_ref(),
                "ls-files".as_ref(),
                "-z".as_ref(),
                "--".as_ref(),
                &one.path,
            ];
            let listed = self.run_ok(worktree, &args, Reach::Local)?;
            if !listed.stdout.is_empty() {
                continue;
            }
            let args: [&OsStr; 4] = [
                "update-index".as_ref(),
                "--add".as_ref(),
                "--".as_ref(),
                &one.path,
            ];
            if self.run(worktree, &args, Reach::Local)?.code == 0 {
                continue;
            }
            // It is on no commit that can be read: the record stays.
            let mut entry = OsString::from(format!("160000,{},", one.commit));
            entry.push(&one.path);
            let args: [&OsStr; 4] = [
                "update-index".as_ref(),
                "--add".as_ref(),
                "--cacheinfo".as_ref(),
                &entry,
            ];
            self.run_ok(worktree, &args, Reach::Local)?;
        }
        Ok(())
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
    /// returned earlier, on the branch of the working tree, as the one
    /// commit that follows `parent`. Files that were written to the working
    /// tree since then are not part of the commit.
    ///
    /// This is how what was judged becomes what is committed: the gates run
    /// between the look at the tree and the commit, and whatever they leave
    /// lying around stays out. Afterwards the working tree may differ from
    /// its commit; [`restore_worktree`](Self::restore_worktree) makes them
    /// equal.
    ///
    /// Whatever else was committed on the branch after `parent` is left out
    /// of its history. A program that ran in the tree may have made commits
    /// of its own, and what those held in between was looked at by nobody:
    /// only the content that was handed over is what is asked for here.
    ///
    /// Safe to repeat: when the branch already ends in this commit, it is
    /// returned with `created: false`. When `parent` has this content there
    /// is nothing to commit, and `parent` is what the branch ends in.
    ///
    /// # Errors
    ///
    /// Returns an error when the repository does not have the tree or the
    /// parent, the message is empty, or git fails.
    pub fn commit_snapshot(
        &self,
        worktree: &Path,
        tree: &Oid,
        parent: &Oid,
        message: &str,
    ) -> Result<Committed, Error> {
        let head = self.head(worktree)?;
        if *tree == self.tree_of(worktree, &head)?
            && self.parents(worktree, &head)? == [parent.clone()]
            && self.message(worktree, &head)?.trim_end() == message.trim_end()
        {
            return Ok(Committed {
                commit: head,
                created: false,
            });
        }
        if self.merge_in_progress(worktree)? {
            // Forgets the merge and leaves index and files alone.
            self.run_ok(worktree, &["merge", "--quit"], Reach::Local)?;
        }
        if head != *parent {
            self.run_ok(
                worktree,
                &["reset", "--quiet", "--soft", parent.as_str()],
                Reach::Local,
            )?;
        }
        if *tree == self.tree_of(worktree, parent)? {
            return Ok(Committed {
                commit: parent.clone(),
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
    /// changed files are put back, and every file git does not track is
    /// removed, those that `.gitignore` excludes included. Afterwards the
    /// directory is what a fresh checkout of the commit would be.
    ///
    /// This is how a tree is prepared for judging a commit: commands that
    /// ran earlier may have left files behind, and what is judged must be
    /// what is merged. A file that git ignores is not part of the commit,
    /// so a judgement must not lean on one.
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
        self.remove_untracked(worktree, Ignored::Remove)
    }

    /// Removes the files git does not track.
    fn remove_untracked(&self, worktree: &Path, ignored: Ignored) -> Result<(), Error> {
        // Twice --force: a repository somebody made inside the tree goes too.
        let mut args = vec!["clean", "--quiet", "--force", "--force", "-d"];
        if ignored == Ignored::Remove {
            args.push("-x");
        }
        self.run_ok(worktree, &args, Reach::Local)?;
        Ok(())
    }

    /// Makes the working tree hold exactly the content `tree`, an id that
    /// [`stage_all`](Self::stage_all) returned earlier: files changed since
    /// are put back, files that the snapshot lacks are removed. `ignored`
    /// says what becomes of the files that `.gitignore` excludes. The branch
    /// and its commits are not touched.
    ///
    /// This is how the work of an agent is set apart from what a gate did to
    /// the tree afterwards: the look at the tree is taken first, and the
    /// tree is put back to it before and after the gates run. Between the
    /// attempts of a build the ignored files stay, for the build cache among
    /// them; a commit that is not the branch's is judged without them.
    ///
    /// Safe to repeat.
    ///
    /// # Errors
    ///
    /// Returns an error when the repository does not have the tree or git
    /// fails.
    pub fn restore_snapshot(
        &self,
        worktree: &Path,
        tree: &Oid,
        ignored: Ignored,
    ) -> Result<(), Error> {
        // Like `reset --hard`, for a tree and without moving the branch.
        self.run_ok(
            worktree,
            &["read-tree", "--reset", "-u", tree.as_str()],
            Reach::Local,
        )?;
        self.remove_untracked(worktree, ignored)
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
                // From the index alone: a look at the files would run git
                // in repositories that lie among them.
                let unmerged =
                    self.run_ok(worktree, &["ls-files", "--unmerged", "-z"], Reach::Local)?;
                let mut paths: Vec<String> = unmerged
                    .stdout
                    .split(|byte| *byte == 0)
                    .filter_map(path_of_entry)
                    .map(|path| String::from_utf8_lossy(path).into_owned())
                    .collect();
                // One entry for each side that has the file.
                paths.dedup();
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
        self.commit_onto(repo, &tree, base, message)
    }

    /// Makes a commit with the content `tree` on top of `parent`. Nothing
    /// points at it.
    fn commit_onto(
        &self,
        repo: &Path,
        tree: &Oid,
        parent: &Oid,
        message: &str,
    ) -> Result<Oid, Error> {
        let file = self.message_file(message)?;
        let args: [&OsStr; 6] = [
            "commit-tree".as_ref(),
            tree.as_str().as_ref(),
            "-p".as_ref(),
            parent.as_str().as_ref(),
            "-F".as_ref(),
            file.0.as_os_str(),
        ];
        let output = self.run_ok(repo, &args, Reach::Local)?;
        output
            .text()
            .parse()
            .map_err(|_| output.unexpected("not an object id"))
    }

    /// The commits `commit` was made on top of: none for the first commit
    /// of a history, one for an ordinary commit, two or more for a merge.
    ///
    /// # Errors
    ///
    /// Returns an error when the commit is not in the repository or git
    /// fails.
    pub fn parents(&self, repo: &Path, commit: &Oid) -> Result<Vec<Oid>, Error> {
        let rev = format!("{commit}^@");
        // Not `--verify`: that wants exactly one answer, and a commit can
        // have any number of parents.
        let output = self.run_ok(repo, &["rev-parse", &rev], Reach::Local)?;
        output
            .text()
            .lines()
            .map(|line| {
                line.trim()
                    .parse()
                    .map_err(|_| output.unexpected("not an object id"))
            })
            .collect()
    }

    /// The first line of the message of `commit`.
    ///
    /// # Errors
    ///
    /// Returns an error when the commit is not in the repository or git
    /// fails.
    pub fn subject(&self, repo: &Path, commit: &Oid) -> Result<String, Error> {
        let output = self.run_ok(
            repo,
            &["log", "--max-count=1", "--format=%s", commit.as_str()],
            Reach::Local,
        )?;
        Ok(output.text().trim().to_owned())
    }

    /// The whole message of `commit`.
    fn message(&self, repo: &Path, commit: &Oid) -> Result<String, Error> {
        let output = self.run_ok(
            repo,
            &["log", "--max-count=1", "--format=%B", commit.as_str()],
            Reach::Local,
        )?;
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }

    /// Makes the commit that undoes `commit`: it comes right after `commit`
    /// and holds exactly what the commit before `commit` held. This is the
    /// exact inverse of one commit and nothing else, and it cannot
    /// conflict, because nothing is joined: the old content is put back
    /// whole. No branch and no working tree is touched; nothing points at
    /// the new commit yet.
    ///
    /// Returns `None` when `commit` has not exactly one commit before it.
    /// The first commit of a history has no "before", and a merge has more
    /// than one.
    ///
    /// Every call makes a new commit; the caller keeps the one it uses.
    ///
    /// # Errors
    ///
    /// Returns an error when the commit is not in the repository or git
    /// fails.
    pub fn undo(&self, repo: &Path, commit: &Oid, message: &str) -> Result<Option<Oid>, Error> {
        let parents = self.parents(repo, commit)?;
        let [before] = parents.as_slice() else {
            return Ok(None);
        };
        let tree = self.tree_of(repo, before)?;
        self.commit_onto(repo, &tree, commit, message).map(Some)
    }

    /// Whether `candidate` is a commit [`undo`](Self::undo) would make for
    /// `commit`: its only parent is `commit`, and its content is that of
    /// the commit before `commit`. A commit the repository does not have
    /// undoes nothing.
    ///
    /// # Errors
    ///
    /// Returns an error when git fails.
    pub fn undoes(&self, repo: &Path, candidate: &Oid, commit: &Oid) -> Result<bool, Error> {
        if !self.has_object(repo, candidate)? || !self.has_object(repo, commit)? {
            return Ok(false);
        }
        if self.parents(repo, candidate)?.as_slice() != std::slice::from_ref(commit) {
            return Ok(false);
        }
        let parents = self.parents(repo, commit)?;
        let [before] = parents.as_slice() else {
            return Ok(false);
        };
        Ok(self.tree_of(repo, candidate)? == self.tree_of(repo, before)?)
    }
}

/// A message file that is removed when it is no longer needed.
pub(crate) struct MessageFile(pub(crate) PathBuf);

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
