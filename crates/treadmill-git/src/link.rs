//! Which repository a working tree belongs to, as the repository says it.
//!
//! Git finds the repository of a working tree through the `.git` file in it,
//! and takes settings from there that name programs to run. That file lies
//! in the directory that agents and gates write in. The engine therefore
//! does not ask it: for the working trees it was told about with
//! [`Git::own_trees`], the repository's own record of its working trees says
//! where the repository is, and git is given that place.

use std::ffi::OsStr;
use std::fs;
use std::io::Write as _;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::sync::PoisonError;

use crate::error::Error;
use crate::repo::canonical;
use crate::run::Git;

/// The entry in a working tree that names its repository.
const LINK: &str = ".git";
/// Longer than any path; a link file above it was not written by git.
const MAX_LINK_BYTES: u64 = 16 * 1024;

/// A directory in which the working trees of one repository are kept.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Place {
    repo: PathBuf,
    trees: PathBuf,
}

/// A working tree with the directory its repository keeps for it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Linked {
    /// The directory below the repository's `worktrees`.
    pub(crate) git_dir: PathBuf,
    /// The working tree itself.
    pub(crate) tree: PathBuf,
}

/// The path in a file that git wrote: its content without the line break,
/// with a relative path starting at `from`.
fn path_in(content: &[u8], from: &Path) -> PathBuf {
    let end = content
        .iter()
        .rposition(|byte| !matches!(byte, b'\n' | b'\r'))
        .map_or(0, |last| last + 1);
    from.join(OsStr::from_bytes(&content[..end]))
}

/// The working trees that the repository in `repo` has on record.
fn on_record(repo: &Path) -> Vec<Linked> {
    let Ok(entries) = fs::read_dir(repo.join("worktrees")) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let git_dir = entry.path();
            let content = fs::read(git_dir.join("gitdir")).ok()?;
            let link = path_in(&content, &git_dir);
            Some(Linked {
                tree: link.parent()?.to_owned(),
                git_dir,
            })
        })
        .collect()
}

impl Linked {
    /// Whether the working tree names its own repository.
    fn is_whole(&self) -> bool {
        let link = self.tree.join(LINK);
        let Ok(meta) = fs::symlink_metadata(&link) else {
            return false;
        };
        if !meta.is_file() || meta.len() > MAX_LINK_BYTES {
            return false;
        }
        fs::read(&link).is_ok_and(|content| {
            content.strip_prefix(b"gitdir: ").is_some_and(|target| {
                canonical(&path_in(target, &self.tree)) == canonical(&self.git_dir)
            })
        })
    }

    /// Puts the `.git` file back when it is gone or is not what git wrote.
    /// The engine's own commands do not need it, but git's bookkeeping does:
    /// it forgets a working tree that has none.
    fn mend(&self) -> Result<(), Error> {
        if self.is_whole() {
            return Ok(());
        }
        let link = self.tree.join(LINK);
        let io = |source| Error::Io {
            what: "cannot put back the link to the repository",
            path: link.clone(),
            source,
        };
        match fs::symlink_metadata(&link) {
            Ok(meta) if meta.is_dir() => fs::remove_dir_all(&link).map_err(io)?,
            Ok(_) => fs::remove_file(&link).map_err(io)?,
            Err(_) => {}
        }
        let mut content = b"gitdir: ".to_vec();
        content.extend_from_slice(canonical(&self.git_dir).as_os_str().as_bytes());
        content.push(b'\n');
        // Only a new file: nothing that appears here meanwhile is followed.
        fs::File::create_new(&link)
            .and_then(|mut file| file.write_all(&content))
            .map_err(io)
    }
}

impl Git {
    /// Says that the directories below `trees` are working trees of the
    /// repository in `repo`, and of no other.
    ///
    /// From then on every command in one of them is told where its
    /// repository is, from the repository's own record. What the `.git`
    /// entry in the working tree says is not used, and one that was changed
    /// is put back. A directory below `trees` that the repository has no
    /// record of is refused.
    ///
    /// Safe to repeat.
    pub fn own_trees(&self, repo: &Path, trees: &Path) {
        let place = Place {
            repo: repo.to_owned(),
            trees: trees.to_owned(),
        };
        let mut places = self.places.write().unwrap_or_else(PoisonError::into_inner);
        if !places.contains(&place) {
            places.push(place);
        }
    }

    fn places(&self) -> Vec<Place> {
        self.places
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Where the repository of the working tree `dir` is, when `dir` is
    /// below a directory given to [`own_trees`](Self::own_trees). `None` for
    /// any other directory.
    pub(crate) fn linked(&self, dir: &Path) -> Result<Option<Linked>, Error> {
        let wanted = canonical(dir);
        for place in self.places() {
            let trees = canonical(&place.trees);
            if wanted == trees || !wanted.starts_with(&trees) {
                continue;
            }
            let Some(linked) = on_record(&place.repo)
                .into_iter()
                .find(|linked| canonical(&linked.tree) == wanted)
            else {
                return Err(Error::NotAWorktree {
                    path: dir.to_owned(),
                });
            };
            linked.mend()?;
            return Ok(Some(linked));
        }
        Ok(None)
    }

    /// Puts back the `.git` file of every working tree of `repo` that is
    /// still there, before git is asked to forget those that are not.
    pub(crate) fn mend_links(&self, repo: &Path) -> Result<(), Error> {
        let repo = canonical(repo);
        for place in self.places() {
            if canonical(&place.repo) != repo {
                continue;
            }
            let trees = canonical(&place.trees);
            for linked in on_record(&repo) {
                if linked.tree.is_dir() && canonical(&linked.tree).starts_with(&trees) {
                    linked.mend()?;
                }
            }
        }
        Ok(())
    }
}
