//! Working trees: one directory per iteration, apart from anybody's
//! checkout.

use std::fs;
use std::path::{Path, PathBuf};

use crate::error::Error;
use crate::name::Oid;
use crate::repo::canonical;
use crate::run::{Git, Reach};

/// One working tree as git lists it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Worktree {
    /// Its directory.
    pub path: PathBuf,
    /// The commit checked out, if any.
    pub head: Option<Oid>,
    /// The branch checked out, if it is on a branch.
    pub branch: Option<String>,
    /// True for the entry of a bare repository itself.
    pub bare: bool,
    /// True when it is marked as locked against removal.
    pub locked: bool,
}

/// What [`Git::ensure_worktree`] found or did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorktreeOutcome {
    /// The working tree was created from the start commit or from the
    /// existing branch.
    Created,
    /// The working tree was already there, on the right branch. Its files
    /// were not touched.
    Existing,
}

/// Reads `git worktree list --porcelain`.
fn parse_list(text: &str) -> Vec<Worktree> {
    let mut list = Vec::new();
    let mut current: Option<Worktree> = None;
    for line in text.lines() {
        if let Some(path) = line.strip_prefix("worktree ") {
            list.extend(current.take());
            current = Some(Worktree {
                path: PathBuf::from(path),
                head: None,
                branch: None,
                bare: false,
                locked: false,
            });
            continue;
        }
        let Some(entry) = current.as_mut() else {
            continue;
        };
        if let Some(oid) = line.strip_prefix("HEAD ") {
            entry.head = oid.parse().ok();
        } else if let Some(name) = line.strip_prefix("branch ") {
            entry.branch = Some(name.strip_prefix("refs/heads/").unwrap_or(name).to_owned());
        } else if line == "bare" {
            entry.bare = true;
        } else if line == "locked" || line.starts_with("locked ") {
            entry.locked = true;
        }
    }
    list.extend(current);
    list
}

impl Git {
    /// The working trees of a repository, the repository's own entry first.
    ///
    /// # Errors
    ///
    /// Returns an error when git fails.
    pub fn worktrees(&self, repo: &Path) -> Result<Vec<Worktree>, Error> {
        let output = self.run_ok(repo, &["worktree", "list", "--porcelain"], Reach::Local)?;
        Ok(parse_list(&output.text()))
    }

    /// Forgets working trees whose directories are gone.
    fn prune_worktrees(&self, repo: &Path) -> Result<(), Error> {
        // Git takes a tree without its `.git` file for one that is gone.
        self.mend_links(repo)?;
        self.run_ok(repo, &["worktree", "prune"], Reach::Local)?;
        Ok(())
    }

    /// Makes sure `path` is a working tree of `branch`.
    ///
    /// * If it already is, nothing is touched: the files in it, changed or
    ///   not, stay as they are.
    /// * If the branch exists, it is checked out at `path`.
    /// * Otherwise the branch is created at `start` and checked out.
    ///
    /// The call is safe to repeat, with one thing the caller has to know.
    /// Git registers a working tree before it fills it with files, so a
    /// process that dies in between leaves a working tree that is on the
    /// right branch and half empty. This function cannot tell that from a
    /// tree in which files were deleted on purpose. A caller that has no
    /// record of this call ever having returned should call
    /// [`remove_worktree`](Self::remove_worktree) first.
    ///
    /// # Errors
    ///
    /// Returns [`Error::NotOwned`] for a branch outside the engine's prefix,
    /// [`Error::WorktreeMismatch`] when `path` or the branch is in use for
    /// something else, and an error when git fails.
    pub fn ensure_worktree(
        &self,
        repo: &Path,
        path: &Path,
        branch: &str,
        start: &Oid,
    ) -> Result<WorktreeOutcome, Error> {
        self.check_owned(branch)?;
        self.prune_worktrees(repo)?;

        let wanted = canonical(path);
        let mismatch = |found: String| Error::WorktreeMismatch {
            path: path.to_owned(),
            branch: branch.to_owned(),
            found,
        };
        for entry in self.worktrees(repo)? {
            let here = canonical(&entry.path) == wanted;
            let on_branch = entry.branch.as_deref() == Some(branch);
            match (here, on_branch) {
                (true, true) => return Ok(WorktreeOutcome::Existing),
                (true, false) => {
                    return Err(mismatch(match &entry.branch {
                        Some(other) => format!("a working tree of the branch {other:?}"),
                        None => "a working tree that is on no branch".to_owned(),
                    }));
                }
                (false, true) => {
                    return Err(mismatch(format!(
                        "not its working tree: the branch is checked out at {}",
                        entry.path.display()
                    )));
                }
                (false, false) => {}
            }
        }

        // Git accepts an empty directory and nothing else.
        if let Ok(mut entries) = fs::read_dir(path)
            && entries.next().is_some()
        {
            return Err(mismatch(
                "a directory with files that git does not know as a working tree".to_owned(),
            ));
        }

        let path_arg = path.as_os_str();
        if self.branch_head(repo, branch)?.is_some() {
            self.run_ok(
                repo,
                &[
                    "worktree".as_ref(),
                    "add".as_ref(),
                    "--quiet".as_ref(),
                    path_arg,
                    branch.as_ref(),
                ],
                Reach::Local,
            )?;
        } else {
            self.run_ok(
                repo,
                &[
                    "worktree".as_ref(),
                    "add".as_ref(),
                    "--quiet".as_ref(),
                    "-b".as_ref(),
                    branch.as_ref(),
                    path_arg,
                    start.as_str().as_ref(),
                ],
                Reach::Local,
            )?;
        }
        Ok(WorktreeOutcome::Created)
    }

    /// Removes the working tree at `path` with everything in it, committed
    /// or not. The branch stays. Returns whether anything was removed.
    ///
    /// Also clears away what an interrupted creation left behind: a
    /// directory that points into this repository but is no longer, or not
    /// yet, registered. A directory that has nothing to do with this
    /// repository is refused.
    ///
    /// # Errors
    ///
    /// Returns [`Error::NotAWorktree`] when `path` holds files and is not a
    /// working tree of this repository, and an error when git or the file
    /// system fails.
    pub fn remove_worktree(&self, repo: &Path, path: &Path) -> Result<bool, Error> {
        self.prune_worktrees(repo)?;
        let wanted = canonical(path);
        let registered = self
            .worktrees(repo)?
            .into_iter()
            .any(|entry| !entry.bare && canonical(&entry.path) == wanted);

        if registered {
            // Twice: a single --force does not remove a locked tree.
            self.run_ok(
                repo,
                &[
                    "worktree".as_ref(),
                    "remove".as_ref(),
                    "--force".as_ref(),
                    "--force".as_ref(),
                    path.as_os_str(),
                ],
                Reach::Local,
            )?;
        }

        let Ok(mut entries) = fs::read_dir(path) else {
            return Ok(registered);
        };
        let holds_files = entries.next().is_some();
        if holds_files && !registered && !self.points_into(repo, path) {
            return Err(Error::NotAWorktree {
                path: path.to_owned(),
            });
        }
        fs::remove_dir_all(path).map_err(|source| Error::Io {
            what: "cannot remove the working tree directory",
            path: path.to_owned(),
            source,
        })?;
        self.prune_worktrees(repo)?;
        Ok(true)
    }

    /// Whether the directory carries the mark of a working tree of `repo`: a
    /// `.git` file that names a directory under the repository's
    /// `worktrees`.
    fn points_into(&self, repo: &Path, path: &Path) -> bool {
        let Ok(mark) = fs::read_to_string(path.join(".git")) else {
            return false;
        };
        let Some(target) = mark.trim().strip_prefix("gitdir: ") else {
            return false;
        };
        let Ok(output) = self.run(repo, &["rev-parse", "--absolute-git-dir"], Reach::Local) else {
            return false;
        };
        output.code == 0
            && canonical(Path::new(target))
                .starts_with(canonical(Path::new(&output.text())).join("worktrees"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_porcelain_list_is_read_entry_by_entry() {
        let text = "\
worktree /srv/state/repo
bare

worktree /srv/state/worktrees/i000007
HEAD 0123456789abcdef0123456789abcdef01234567
branch refs/heads/treadmill/i000007-dice roller

worktree /srv/state/worktrees/detached
HEAD 89abcdef0123456789abcdef0123456789abcdef
detached
locked being inspected
";
        let list = parse_list(text);
        assert_eq!(list.len(), 3);

        assert_eq!(list[0].path, PathBuf::from("/srv/state/repo"));
        assert!(list[0].bare);
        assert_eq!(list[0].head, None);
        assert_eq!(list[0].branch, None);

        assert_eq!(list[1].path, PathBuf::from("/srv/state/worktrees/i000007"));
        assert_eq!(
            list[1].head.as_ref().map(Oid::as_str),
            Some("0123456789abcdef0123456789abcdef01234567")
        );
        assert_eq!(
            list[1].branch.as_deref(),
            Some("treadmill/i000007-dice roller")
        );
        assert!(!list[1].bare && !list[1].locked);

        assert_eq!(list[2].branch, None);
        assert!(list[2].locked);
    }

    #[test]
    fn an_empty_or_odd_list_does_not_confuse_the_reader() {
        assert!(parse_list("").is_empty());
        assert!(parse_list("HEAD 0123\nbare\n").is_empty());
        let list = parse_list("worktree /a\nsomething new\n");
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].path, PathBuf::from("/a"));
    }
}
