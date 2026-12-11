//! Files kept on a branch that has no working tree.
//!
//! This is how the engine keeps a copy of its journal at the remote: the
//! files are written into the object database as they are, a commit is made
//! of them, and a branch of the remote is moved to it. No working tree, no
//! index and no local branch is involved, so nothing here can collide with
//! the tree of an iteration.
//!
//! The commits made here hold a flat list of ordinary files and nothing
//! else. A commit that holds anything more (a directory, a link, a
//! submodule, a file that can be executed) was not made here, and
//! [`Git::stored_files`] says so instead of returning a part of it.

use std::ffi::OsStr;
use std::path::Path;

use treadmill_proc::Stdin;

use crate::error::Error;
use crate::name::Oid;
use crate::run::{Git, Reach};

/// Most bytes a file name on such a branch may have.
const MAX_STORED_NAME_LEN: usize = 100;

/// A file of a commit made by [`Git::commit_files`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredFile {
    /// Its name. There are no directories.
    pub name: String,
    /// The object that holds its content. Two files with the same content
    /// have the same object.
    pub blob: Oid,
    /// The length of its content in bytes.
    pub size: u64,
}

/// Whether `name` can be the name of a file kept by [`Git::commit_files`]:
/// letters, digits, `.`, `-` and `_`, starting with a letter or a digit.
#[must_use]
pub fn is_valid_stored_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_STORED_NAME_LEN
        && name.starts_with(|c: char| c.is_ascii_alphanumeric())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
}

impl Git {
    /// Writes the content of `file` into the repository's object database,
    /// byte for byte, and returns the object. The file can be anywhere.
    ///
    /// Safe to repeat: the same content is the same object.
    ///
    /// # Errors
    ///
    /// Returns an error when the file cannot be read or git fails.
    pub fn store_file(&self, repo: &Path, file: &Path) -> Result<Oid, Error> {
        // The path is resolved here: git runs in the repository, and a
        // relative path would be looked for there.
        let file = std::path::absolute(file).map_err(|source| Error::Io {
            what: "cannot resolve the path of",
            path: file.to_owned(),
            source,
        })?;
        let args: [&OsStr; 5] = [
            "hash-object".as_ref(),
            "-w".as_ref(),
            // No end-of-line conversion and no filter program.
            "--no-filters".as_ref(),
            "--".as_ref(),
            file.as_os_str(),
        ];
        let output = self.run_ok(repo, &args, Reach::Local)?;
        output
            .text()
            .parse()
            .map_err(|_| output.unexpected("not an object id"))
    }

    /// The files of `commit`, in name order.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Unexpected`] when the commit holds anything but
    /// ordinary files with plain names at its top level, which is to say
    /// when it was not made by [`commit_files`](Self::commit_files), and an
    /// error when git fails.
    pub fn stored_files(&self, repo: &Path, commit: &Oid) -> Result<Vec<StoredFile>, Error> {
        let tree = format!("{commit}^{{tree}}");
        let output = self.run_ok(repo, &["ls-tree", "-l", "-z", &tree], Reach::Local)?;
        let listing = String::from_utf8_lossy(&output.stdout).into_owned();
        let mut files = Vec::new();
        for entry in listing.split('\0').filter(|entry| !entry.is_empty()) {
            // `<mode> <type> <object> <size>\t<name>`, the size padded.
            let parsed = entry.split_once('\t').and_then(|(meta, name)| {
                let mut words = meta.split_ascii_whitespace();
                let (mode, kind) = (words.next()?, words.next()?);
                let blob: Oid = words.next()?.parse().ok()?;
                let size: u64 = words.next()?.parse().ok()?;
                (mode == "100644" && kind == "blob" && is_valid_stored_name(name)).then(|| {
                    StoredFile {
                        name: name.to_owned(),
                        blob,
                        size,
                    }
                })
            });
            match parsed {
                Some(file) => files.push(file),
                None => {
                    return Err(output.unexpected(
                        "the commit holds something other than plain files at its top level",
                    ));
                }
            }
        }
        files.sort_by(|one, other| one.name.cmp(&other.name));
        Ok(files)
    }

    /// The content of an object that [`store_file`](Self::store_file) or
    /// [`stored_files`](Self::stored_files) named.
    ///
    /// # Errors
    ///
    /// Returns an error when the repository has no such object or git
    /// fails.
    pub fn stored_content(&self, repo: &Path, blob: &Oid) -> Result<Vec<u8>, Error> {
        let output = self.run_ok(repo, &["cat-file", "blob", blob.as_str()], Reach::Local)?;
        Ok(output.stdout)
    }

    /// Makes a commit that holds exactly `files`, each a name and an object
    /// that [`store_file`](Self::store_file) returned, and that follows
    /// `parent`. Without a parent the commit starts a history of its own.
    ///
    /// No branch is moved. [`advance_remote_branch`](Self::advance_remote_branch)
    /// puts the commit on a branch of the remote; a commit that is made and
    /// then not used is harmless.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Unexpected`] for a name that is not a plain file
    /// name or is given twice, and an error when the message is empty or
    /// git fails.
    pub fn commit_files(
        &self,
        repo: &Path,
        files: &[(String, Oid)],
        parent: Option<&Oid>,
        message: &str,
    ) -> Result<Oid, Error> {
        let mut listing = String::new();
        let mut names: Vec<&str> = Vec::with_capacity(files.len());
        for (name, blob) in files {
            if !is_valid_stored_name(name) || names.contains(&name.as_str()) {
                return Err(Error::Unexpected {
                    command: "git mktree".to_owned(),
                    what: format!(
                        "{name:?} cannot be the name of a file to keep, or is there twice"
                    ),
                });
            }
            names.push(name);
            listing.push_str(&format!("100644 blob {blob}\t{name}\n"));
        }
        // The listing can be long, so it is handed over as a file.
        let list = self.message_file(&listing)?;
        let output = self.run_fed(repo, &["mktree"], Reach::Local, Stdin::File(list.0.clone()))?;
        if output.code != 0 {
            return Err(output.failed());
        }
        let tree: Oid = output
            .text()
            .parse()
            .map_err(|_| output.unexpected("not an object id"))?;

        let text = self.message_file(message)?;
        let mut args: Vec<&OsStr> = vec!["commit-tree".as_ref(), tree.as_str().as_ref()];
        if let Some(parent) = parent {
            args.push("-p".as_ref());
            args.push(parent.as_str().as_ref());
        }
        args.push("-F".as_ref());
        args.push(text.0.as_os_str());
        let output = self.run_ok(repo, &args, Reach::Local)?;
        output
            .text()
            .parse()
            .map_err(|_| output.unexpected("not an object id"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stored_name_is_one_plain_word() {
        for good in ["journal-00000000000000000001.jsonl", "a", "0", "A_b.c-d"] {
            assert!(is_valid_stored_name(good), "{good:?}");
        }
        for bad in [
            "", ".hidden", "-rf", "a/b", "a b", "a\tb", "a\nb", "..", "naïve",
        ] {
            assert!(!is_valid_stored_name(bad), "{bad:?}");
        }
        assert!(!is_valid_stored_name(&"a".repeat(101)));
    }
}
