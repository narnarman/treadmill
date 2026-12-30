//! The operations against the real git program.
//!
//! Each test has a directory of its own with three repositories in it:
//! `origin.git`, a bare repository that plays the remote; `repo`, the
//! engine's repository, made and used only through this crate; and, where a
//! test needs somebody else to push, `seed`, an ordinary clone driven with
//! plain git commands.

#![cfg(unix)]
#![allow(clippy::unwrap_used, reason = "test code")]

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;

use tempfile::TempDir;
use treadmill_git::{
    ChangeKind, EntryKind, Error, Git, Ignored, MIN_VERSION, Merged, Oid, Options, Pushed,
    WorktreeOutcome,
};
use treadmill_proc::Cancel;

const BRANCH: &str = "treadmill/i000001-first";

struct Fixture {
    dir: TempDir,
    git: Git,
}

impl Fixture {
    /// An origin with one commit on `main`, and the engine's repository
    /// pointed at it.
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("home")).unwrap();
        let mut options = Options::new(dir.path().join("scratch"));
        // The developer's own git configuration must not leak into tests.
        options.home = Some(dir.path().join("home"));
        let fixture = Self {
            git: Git::new(options, Cancel::new()),
            dir,
        };

        let origin = fixture.origin();
        fixture.raw(
            fixture.dir.path(),
            &[
                "init",
                "--quiet",
                "--bare",
                "--initial-branch=main",
                "origin.git",
            ],
        );
        let seed = fixture.seed();
        fixture.raw(
            fixture.dir.path(),
            &["init", "--quiet", "--initial-branch=main", "seed"],
        );
        fixture.raw(
            &seed,
            &["remote", "add", "origin", origin.to_str().unwrap()],
        );
        fs::write(seed.join("README.md"), "# Demo\n").unwrap();
        fs::write(seed.join(".gitignore"), "/target/\n*.log\n").unwrap();
        fixture.raw(&seed, &["add", "--all"]);
        fixture.raw(&seed, &["commit", "--quiet", "-m", "Start"]);
        fixture.raw(&seed, &["push", "--quiet", "origin", "main"]);

        fixture
            .git
            .ensure_repository(&fixture.repo(), "origin", origin.to_str().unwrap())
            .unwrap();
        fixture
    }

    fn origin(&self) -> PathBuf {
        self.dir.path().join("origin.git")
    }

    fn seed(&self) -> PathBuf {
        self.dir.path().join("seed")
    }

    fn repo(&self) -> PathBuf {
        self.dir.path().join("repo")
    }

    fn tree(&self, name: &str) -> PathBuf {
        self.dir.path().join("worktrees").join(name)
    }

    /// Plain git, for arranging a test and for checking results by another
    /// road than the code under test.
    fn raw(&self, dir: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .args(args)
            .current_dir(dir)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap())
            .env("HOME", self.dir.path().join("home"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "Somebody")
            .env("GIT_AUTHOR_EMAIL", "somebody@example.com")
            .env("GIT_COMMITTER_NAME", "Somebody")
            .env("GIT_COMMITTER_EMAIL", "somebody@example.com")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout)
            .unwrap()
            .trim_end()
            .to_owned()
    }

    /// Fetches `main` and returns where it is.
    fn base(&self) -> Oid {
        self.git
            .fetch_branch(&self.repo(), "origin", "main")
            .unwrap()
            .expect("origin has main")
    }

    /// A working tree of [`BRANCH`] at the current base.
    fn worktree(&self) -> (PathBuf, Oid) {
        let base = self.base();
        let tree = self.tree("i000001");
        let outcome = self
            .git
            .ensure_worktree(&self.repo(), &tree, BRANCH, &base)
            .unwrap();
        assert_eq!(outcome, WorktreeOutcome::Created);
        (tree, base)
    }

    /// Somebody else commits to `main` on the origin. Returns the commit.
    fn others_push(&self, file: &str, content: &str) -> Oid {
        let seed = self.seed();
        self.raw(&seed, &["pull", "--quiet", "--ff-only", "origin", "main"]);
        fs::write(seed.join(file), content).unwrap();
        self.raw(&seed, &["add", "--all"]);
        self.raw(
            &seed,
            &["commit", "--quiet", "-m", &format!("Change {file}")],
        );
        self.raw(&seed, &["push", "--quiet", "origin", "main"]);
        self.raw(&seed, &["rev-parse", "HEAD"]).parse().unwrap()
    }

    fn origin_branch(&self, branch: &str) -> Option<Oid> {
        self.git
            .remote_branch(&self.repo(), "origin", branch)
            .unwrap()
    }
}

fn write(tree: &Path, file: &str, content: &str) {
    let path = tree.join(file);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

// ---------------------------------------------------------------------------
// Preparing a tree for judging, and looking at somebody else's repository.
// ---------------------------------------------------------------------------

#[test]
fn a_restored_tree_is_what_a_fresh_checkout_of_its_commit_would_be() {
    let fixture = Fixture::new();
    let (tree, _) = fixture.worktree();
    write(&tree, "src/lib.rs", "pub fn one() {}\n");
    let commit = fixture.git.commit_all(&tree, "Add one").unwrap().commit;

    // What a gate may leave behind: a changed file, a new file, a deleted
    // file, a repository of its own, and files git is told to ignore.
    write(&tree, "src/lib.rs", "pub fn two() {}\n");
    write(&tree, "coverage.xml", "<coverage/>\n");
    fs::remove_file(tree.join("README.md")).unwrap();
    fixture.raw(&tree, &["init", "--quiet", "nested"]);
    write(&tree, "nested/file.txt", "x\n");
    write(&tree, "target/cache.bin", "in no commit\n");
    write(&tree, "run.log", "in no commit\n");
    write(&tree, "src/deep.log", "in no commit\n");

    fixture.git.restore_worktree(&tree).unwrap();
    assert_eq!(fixture.git.head(&tree).unwrap(), commit);
    assert_eq!(
        fs::read_to_string(tree.join("src/lib.rs")).unwrap(),
        "pub fn one() {}\n"
    );
    assert!(tree.join("README.md").is_file());
    assert!(!tree.join("coverage.xml").exists());
    assert!(!tree.join("nested").exists());
    assert!(!tree.join("target").exists());
    assert!(!tree.join("run.log").exists());
    assert!(!tree.join("src/deep.log").exists());
    assert_eq!(
        fixture.git.stage_all(&tree).unwrap(),
        fixture.git.tree_of(&tree, &commit).unwrap()
    );

    // Nothing to do the second time.
    fixture.git.restore_worktree(&tree).unwrap();
    assert_eq!(fixture.git.head(&tree).unwrap(), commit);
}

#[test]
fn a_tree_is_put_back_to_a_snapshot_without_moving_the_branch() {
    let fixture = Fixture::new();
    let (tree, base) = fixture.worktree();
    write(&tree, ".gitignore", "cache/\n");
    write(&tree, "src/lib.rs", "pub fn one() {}\n");
    write(&tree, "notes.txt", "written by the agent, not committed\n");
    fs::remove_file(tree.join("README.md")).unwrap();
    let snapshot = fixture.git.stage_all(&tree).unwrap();

    // A gate runs: it changes a file, deletes one, brings one back, and
    // leaves files of its own, one of them where git is told not to look.
    write(
        &tree,
        "src/lib.rs",
        "pub fn one() {} // touched by a gate\n",
    );
    fs::remove_file(tree.join("notes.txt")).unwrap();
    write(&tree, "README.md", "back again\n");
    write(&tree, "coverage/report.xml", "<coverage/>\n");
    write(&tree, "cache/objects.bin", "kept between runs\n");

    fixture
        .git
        .restore_snapshot(&tree, &snapshot, Ignored::Keep)
        .unwrap();
    assert_eq!(
        fs::read_to_string(tree.join("src/lib.rs")).unwrap(),
        "pub fn one() {}\n"
    );
    assert_eq!(
        fs::read_to_string(tree.join("notes.txt")).unwrap(),
        "written by the agent, not committed\n"
    );
    assert!(!tree.join("README.md").exists());
    assert!(!tree.join("coverage").exists());
    assert!(tree.join("cache/objects.bin").exists());
    assert_eq!(fixture.git.stage_all(&tree).unwrap(), snapshot);
    // The branch is where it was: nothing was committed.
    assert_eq!(fixture.git.head(&tree).unwrap(), base);

    // Again: nothing to do, and no complaint.
    fixture
        .git
        .restore_snapshot(&tree, &snapshot, Ignored::Keep)
        .unwrap();
    assert_eq!(fixture.git.stage_all(&tree).unwrap(), snapshot);

    // Laid out to be judged, it is the snapshot and nothing else.
    assert!(tree.join("cache/objects.bin").exists());
    fixture
        .git
        .restore_snapshot(&tree, &snapshot, Ignored::Remove)
        .unwrap();
    assert!(!tree.join("cache").exists());
    assert!(tree.join("notes.txt").is_file());
    assert_eq!(fixture.git.stage_all(&tree).unwrap(), snapshot);
}

#[test]
fn a_snapshot_is_committed_without_what_was_written_after_it() {
    let fixture = Fixture::new();
    let (tree, base) = fixture.worktree();
    write(&tree, "src/lib.rs", "pub fn one() {}\n");
    let snapshot = fixture.git.stage_all(&tree).unwrap();

    // A gate runs and leaves files behind, and changes one.
    write(&tree, "coverage.xml", "<coverage/>\n");
    write(
        &tree,
        "src/lib.rs",
        "pub fn one() {} // touched by a gate\n",
    );

    let committed = fixture
        .git
        .commit_snapshot(&tree, &snapshot, &base, "Add one\n")
        .unwrap();
    assert!(committed.created);
    assert_eq!(
        fixture.git.tree_of(&tree, &committed.commit).unwrap(),
        snapshot
    );
    let repo = fixture.repo();
    assert_eq!(
        fixture
            .git
            .read_file(&repo, &committed.commit, "src/lib.rs")
            .unwrap()
            .as_deref(),
        Some(&b"pub fn one() {}\n"[..])
    );
    assert_eq!(
        fixture
            .git
            .read_file(&repo, &committed.commit, "coverage.xml")
            .unwrap(),
        None
    );
    assert!(
        fixture
            .git
            .is_ancestor(&repo, &base, &committed.commit)
            .unwrap()
    );

    // Again: nothing new, the same commit.
    let again = fixture
        .git
        .commit_snapshot(&tree, &snapshot, &base, "Add one\n")
        .unwrap();
    assert_eq!(again.commit, committed.commit);
    assert!(!again.created);

    // The tree is brought in line with the commit on request.
    fixture.git.restore_worktree(&tree).unwrap();
    assert!(!tree.join("coverage.xml").exists());
    assert_eq!(fixture.git.stage_all(&tree).unwrap(), snapshot);
}

#[test]
fn a_snapshot_follows_the_parent_it_was_given_whatever_was_committed_in_between() {
    let fixture = Fixture::new();
    let (tree, base) = fixture.worktree();
    let repo = fixture.repo();
    let commit = |snapshot: &Oid, message: &str| {
        fixture
            .git
            .commit_snapshot(&tree, snapshot, &base, message)
            .unwrap()
    };

    // Somebody commits a file, and takes it out again in a second commit.
    write(&tree, "passing.txt", "for a moment\n");
    fixture.git.commit_all(&tree, "In\n").unwrap();
    fs::remove_file(tree.join("passing.txt")).unwrap();
    write(&tree, "a.txt", "one\n");
    fixture.git.commit_all(&tree, "Out\n").unwrap();
    let snapshot = fixture.git.stage_all(&tree).unwrap();

    // The branch ends in this content already, and by another way.
    let done = commit(&snapshot, "Add a\n");
    assert!(done.created);
    assert_eq!(
        fixture.git.parents(&repo, &done.commit).unwrap(),
        std::slice::from_ref(&base)
    );
    assert_eq!(fixture.git.tree_of(&repo, &done.commit).unwrap(), snapshot);
    assert_eq!(fixture.git.head(&tree).unwrap(), done.commit);
    let again = commit(&snapshot, "Add a\n");
    assert_eq!((&again.commit, again.created), (&done.commit, false));

    // One commit of somebody's with the same content is not the one that
    // was asked for: its message is somebody's.
    let renamed = commit(&snapshot, "Add another\n");
    assert!(renamed.created);
    assert_eq!(
        fixture.git.subject(&repo, &renamed.commit).unwrap(),
        "Add another"
    );

    // With nothing changed since the parent, the parent it is.
    let before = fixture.git.tree_of(&repo, &base).unwrap();
    let nothing = commit(&before, "Nothing\n");
    assert_eq!((&nothing.commit, nothing.created), (&base, false));
    assert_eq!(fixture.git.head(&tree).unwrap(), base);
}

#[test]
fn the_size_of_a_file_is_told_without_its_content() {
    let fixture = Fixture::new();
    let (tree, _) = fixture.worktree();
    let repo = fixture.repo();
    write(&tree, "dir/a.txt", "four");
    let commit = fixture.git.commit_all(&tree, "Add a\n").unwrap().commit;
    let size = |path: &str| fixture.git.file_size(&repo, &commit, path).unwrap();
    assert_eq!(size("dir/a.txt"), Some(4));
    assert_eq!(size("dir"), None);
    assert_eq!(size("nowhere"), None);
}

#[test]
fn a_remote_directory_is_described_without_being_touched() {
    let fixture = Fixture::new();

    let bare = fixture
        .git
        .inspect_remote_directory(&fixture.origin())
        .unwrap()
        .unwrap();
    assert!(bare.bare);
    assert_eq!(bare.checked_out, None);
    assert!(!bare.refuses_push_to("main"));

    // An ordinary clone has `main` checked out: git refuses a push to it.
    let seed = fixture
        .git
        .inspect_remote_directory(&fixture.seed())
        .unwrap()
        .unwrap();
    assert!(!seed.bare);
    assert_eq!(seed.checked_out.as_deref(), Some("main"));
    assert_eq!(seed.deny_current_branch, None);
    assert!(seed.refuses_push_to("main"));
    assert!(!seed.refuses_push_to("other"));

    fixture.raw(
        &fixture.seed(),
        &["config", "receive.denyCurrentBranch", "updateInstead"],
    );
    let seed = fixture
        .git
        .inspect_remote_directory(&fixture.seed())
        .unwrap()
        .unwrap();
    assert_eq!(seed.deny_current_branch.as_deref(), Some("updateInstead"));
    assert!(!seed.refuses_push_to("main"));

    // Not a repository, and not there at all.
    assert_eq!(
        fixture
            .git
            .inspect_remote_directory(&fixture.dir.path().join("home"))
            .unwrap(),
        None
    );
    assert_eq!(
        fixture
            .git
            .inspect_remote_directory(&fixture.dir.path().join("missing"))
            .unwrap(),
        None
    );
}

// ---------------------------------------------------------------------------
// The program itself.
// ---------------------------------------------------------------------------

#[test]
fn the_installed_git_is_new_enough() {
    let fixture = Fixture::new();
    let version = fixture.git.check_version().unwrap();
    assert!(version >= MIN_VERSION, "{version}");
}

#[test]
fn a_missing_git_program_is_an_error_that_names_the_command() {
    let dir = tempfile::tempdir().unwrap();
    let mut options = Options::new(dir.path().join("scratch"));
    options.program = dir.path().join("no-such-git").into_os_string();
    let git = Git::new(options, Cancel::new());
    let error = git.version().unwrap_err();
    assert!(matches!(error, Error::Run { .. }), "{error}");
    assert!(error.to_string().contains("git version"), "{error}");
    assert!(!error.is_interruption());
}

#[test]
fn a_cancelled_engine_runs_no_git_command() {
    let fixture = Fixture::new();
    let cancel = Cancel::new();
    cancel.cancel();
    let git = Git::new(fixture.git.options().clone(), cancel);
    let error = git
        .fetch_branch(&fixture.repo(), "origin", "main")
        .unwrap_err();
    assert!(matches!(error, Error::Cancelled { .. }), "{error}");
    assert!(error.is_interruption());
}

#[test]
fn nothing_is_left_in_the_scratch_directory() {
    let fixture = Fixture::new();
    let (tree, _) = fixture.worktree();
    write(&tree, "a.txt", "a\n");
    fixture.git.commit_all(&tree, "Add a\n").unwrap();
    let left: Vec<_> = fs::read_dir(&fixture.git.options().scratch)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert!(left.is_empty(), "{left:?}");
}

#[test]
fn packing_leaves_no_loose_object_and_loses_none() {
    let fixture = Fixture::new();
    let (tree, base) = fixture.worktree();
    write(&tree, "a.txt", "a\n");
    let kept = fixture.git.commit_all(&tree, "Add a\n").unwrap().commit;
    // A snapshot no branch leads to: only a record of the campaign names it.
    write(&tree, "b.txt", "b\n");
    let adrift = fixture.git.stage_all(&tree).unwrap();
    fixture.git.restore_worktree(&tree).unwrap();

    let repo = fixture.repo();
    let before = fixture.git.loose_objects(&repo).unwrap();
    assert!(before >= 4, "{before}");
    fixture.git.pack(&repo).unwrap();
    // Git packs what drifts only into a repository that has a pack, so
    // the first time the snapshot's own two objects stay as they are.
    assert!(fixture.git.loose_objects(&repo).unwrap() <= 2);

    assert_eq!(fixture.git.head(&tree).unwrap(), kept);
    assert!(fixture.git.is_ancestor(&repo, &base, &kept).unwrap());
    // The tree that drifts is still there, and the tree can be put back to it.
    fixture
        .git
        .restore_snapshot(&tree, &adrift, Ignored::Keep)
        .unwrap();
    assert_eq!(fs::read_to_string(tree.join("b.txt")).unwrap(), "b\n");
    // The second time they are packed too, and still there.
    fixture.git.pack(&repo).unwrap();
    assert_eq!(fixture.git.loose_objects(&repo).unwrap(), 0);
    fixture.git.restore_worktree(&tree).unwrap();
    fixture
        .git
        .restore_snapshot(&tree, &adrift, Ignored::Keep)
        .unwrap();
    assert_eq!(fs::read_to_string(tree.join("b.txt")).unwrap(), "b\n");
}

// ---------------------------------------------------------------------------
// The engine's repository.
// ---------------------------------------------------------------------------

#[test]
fn the_repository_is_made_once_and_kept() {
    let fixture = Fixture::new();
    let repo = fixture.repo();
    assert_eq!(
        fixture.raw(&repo, &["rev-parse", "--is-bare-repository"]),
        "true"
    );
    let base = fixture.base();

    // Again, with the same address: nothing changes, nothing is lost.
    let origin = fixture.origin();
    fixture
        .git
        .ensure_repository(&repo, "origin", origin.to_str().unwrap())
        .unwrap();
    assert_eq!(
        fixture.git.tracking_head(&repo, "origin", "main").unwrap(),
        Some(base)
    );

    // The address changed: it is corrected.
    fixture
        .git
        .ensure_repository(&repo, "origin", "https://example.com/moved.git")
        .unwrap();
    assert_eq!(
        fixture.raw(&repo, &["config", "--get", "remote.origin.url"]),
        "https://example.com/moved.git"
    );
}

#[test]
fn a_directory_that_is_something_else_is_not_taken_over() {
    let fixture = Fixture::new();

    // Files, no repository.
    let plain = fixture.dir.path().join("plain");
    write(&plain, "notes.txt", "mine\n");
    let error = fixture
        .git
        .ensure_repository(&plain, "origin", "https://example.com/x.git")
        .unwrap_err();
    assert!(matches!(error, Error::NotARepository { .. }), "{error}");
    assert_eq!(
        fs::read_to_string(plain.join("notes.txt")).unwrap(),
        "mine\n"
    );

    // A directory with files inside somebody's checkout: git would answer
    // with the checkout's repository there.
    let inside = fixture.seed().join("sub");
    write(&inside, "notes.txt", "theirs\n");
    let error = fixture
        .git
        .ensure_repository(&inside, "origin", "https://example.com/x.git")
        .unwrap_err();
    assert!(matches!(error, Error::NotARepository { .. }), "{error}");
    assert_eq!(
        fixture.raw(&fixture.seed(), &["config", "--get", "remote.origin.url"]),
        fixture.origin().to_str().unwrap()
    );
}

#[test]
fn names_that_could_be_read_as_options_never_reach_git() {
    let fixture = Fixture::new();
    let repo = fixture.repo();
    let base = fixture.base();

    let error = fixture
        .git
        .ensure_repository(&repo, "--upload-pack=touch /tmp/x", "url")
        .unwrap_err();
    assert!(matches!(error, Error::InvalidRemote(_)), "{error}");
    for bad in ["-D", "--force", "a..b", "a b", "HEAD", ""] {
        let error = fixture.git.branch_head(&repo, bad).unwrap_err();
        assert!(matches!(error, Error::InvalidBranch(_)), "{bad:?}: {error}");
        let error = fixture.git.fetch_branch(&repo, "origin", bad).unwrap_err();
        assert!(matches!(error, Error::InvalidBranch(_)), "{bad:?}: {error}");
        let error = fixture
            .git
            .advance_remote_branch(&repo, "origin", bad, &base)
            .unwrap_err();
        assert!(matches!(error, Error::InvalidBranch(_)), "{bad:?}: {error}");
    }
}

// ---------------------------------------------------------------------------
// Fetching.
// ---------------------------------------------------------------------------

#[test]
fn fetching_follows_the_remote_branch() {
    let fixture = Fixture::new();
    let repo = fixture.repo();
    let first = fixture.base();
    assert_eq!(
        fixture.raw(&fixture.seed(), &["rev-parse", "HEAD"]),
        first.as_str()
    );

    let second = fixture.others_push("more.txt", "more\n");
    // Not fetched yet: the repository still remembers the old place.
    assert_eq!(
        fixture.git.tracking_head(&repo, "origin", "main").unwrap(),
        Some(first.clone())
    );
    assert_eq!(fixture.base(), second);
    assert!(fixture.git.is_ancestor(&repo, &first, &second).unwrap());
    assert!(!fixture.git.is_ancestor(&repo, &second, &first).unwrap());
    assert_eq!(
        fixture.git.merge_base(&repo, &first, &second).unwrap(),
        Some(first)
    );
}

#[test]
fn a_branch_the_remote_does_not_have_is_none_not_an_error() {
    let fixture = Fixture::new();
    let repo = fixture.repo();
    assert_eq!(
        fixture.git.fetch_branch(&repo, "origin", "nope").unwrap(),
        None
    );
    assert_eq!(
        fixture.git.remote_branch(&repo, "origin", "nope").unwrap(),
        None
    );
    assert_eq!(
        fixture.git.tracking_head(&repo, "origin", "nope").unwrap(),
        None
    );
    assert_eq!(fixture.git.branch_head(&repo, "nope").unwrap(), None);

    // A branch that was there and is gone is forgotten on the next fetch.
    let seed = fixture.seed();
    fixture.raw(
        &seed,
        &["push", "--quiet", "origin", "main:refs/heads/side"],
    );
    assert!(
        fixture
            .git
            .fetch_branch(&repo, "origin", "side")
            .unwrap()
            .is_some()
    );
    fixture.raw(&seed, &["push", "--quiet", "origin", ":refs/heads/side"]);
    assert_eq!(
        fixture.git.fetch_branch(&repo, "origin", "side").unwrap(),
        None
    );
    assert_eq!(
        fixture.git.tracking_head(&repo, "origin", "side").unwrap(),
        None
    );
}

#[test]
fn a_remote_that_cannot_be_reached_is_an_error() {
    let fixture = Fixture::new();
    let repo = fixture.repo();
    let gone = fixture.dir.path().join("gone.git");
    fixture
        .git
        .ensure_repository(&repo, "origin", gone.to_str().unwrap())
        .unwrap();
    let error = fixture
        .git
        .fetch_branch(&repo, "origin", "main")
        .unwrap_err();
    assert!(matches!(error, Error::Failed { .. }), "{error}");
    assert!(error.to_string().contains("ls-remote"), "{error}");
}

// ---------------------------------------------------------------------------
// Working trees.
// ---------------------------------------------------------------------------

#[test]
fn a_working_tree_is_created_once_and_then_left_alone() {
    let fixture = Fixture::new();
    let (tree, base) = fixture.worktree();
    assert_eq!(
        fs::read_to_string(tree.join("README.md")).unwrap(),
        "# Demo\n"
    );
    assert_eq!(fixture.git.head(&tree).unwrap(), base);
    assert_eq!(
        fixture.git.branch_head(&fixture.repo(), BRANCH).unwrap(),
        Some(base.clone())
    );

    // An agent has been at work.
    write(&tree, "README.md", "# Changed\n");
    write(&tree, "src/new.rs", "fn new() {}\n");
    fs::remove_file(tree.join(".gitignore")).unwrap();

    // Asking again touches none of it, even though the base has moved on.
    let later = fixture.others_push("more.txt", "more\n");
    let outcome = fixture
        .git
        .ensure_worktree(&fixture.repo(), &tree, BRANCH, &later)
        .unwrap();
    assert_eq!(outcome, WorktreeOutcome::Existing);
    assert_eq!(
        fs::read_to_string(tree.join("README.md")).unwrap(),
        "# Changed\n"
    );
    assert!(tree.join("src/new.rs").exists());
    assert!(!tree.join(".gitignore").exists());
    assert!(!tree.join("more.txt").exists());
    assert_eq!(fixture.git.head(&tree).unwrap(), base);

    let list = fixture.git.worktrees(&fixture.repo()).unwrap();
    assert!(list[0].bare);
    assert_eq!(list.len(), 2);
    assert_eq!(list[1].branch.as_deref(), Some(BRANCH));
    assert_eq!(list[1].head.as_ref(), Some(&base));
}

#[test]
fn a_removed_working_tree_comes_back_from_its_branch() {
    let fixture = Fixture::new();
    let repo = fixture.repo();
    let (tree, base) = fixture.worktree();
    write(&tree, "kept.txt", "committed\n");
    let committed = fixture.git.commit_all(&tree, "Keep this\n").unwrap().commit;
    write(&tree, "lost.txt", "not committed\n");

    assert!(fixture.git.remove_worktree(&repo, &tree).unwrap());
    assert!(!tree.exists());
    assert_eq!(fixture.git.worktrees(&repo).unwrap().len(), 1);
    // Nothing to remove the second time.
    assert!(!fixture.git.remove_worktree(&repo, &tree).unwrap());

    // The branch is still there, and the tree is rebuilt from it, not from
    // the start commit.
    let outcome = fixture
        .git
        .ensure_worktree(&repo, &tree, BRANCH, &base)
        .unwrap();
    assert_eq!(outcome, WorktreeOutcome::Created);
    assert_eq!(fixture.git.head(&tree).unwrap(), committed);
    assert!(tree.join("kept.txt").exists());
    assert!(!tree.join("lost.txt").exists());
}

#[test]
fn a_half_made_working_tree_is_cleared_away_and_made_again() {
    let fixture = Fixture::new();
    let repo = fixture.repo();
    let (tree, base) = fixture.worktree();

    // What a process leaves that died while git was filling the tree: the
    // tree is registered, on the branch, and files are missing.
    fs::remove_file(tree.join("README.md")).unwrap();
    assert_eq!(
        fixture
            .git
            .ensure_worktree(&repo, &tree, BRANCH, &base)
            .unwrap(),
        WorktreeOutcome::Existing
    );
    assert!(!tree.join("README.md").exists());

    // The caller that has no record of the tree being complete removes it
    // first.
    assert!(fixture.git.remove_worktree(&repo, &tree).unwrap());
    assert_eq!(
        fixture
            .git
            .ensure_worktree(&repo, &tree, BRANCH, &base)
            .unwrap(),
        WorktreeOutcome::Created
    );
    assert!(tree.join("README.md").exists());

    // What is left when the registration is gone too but the directory is
    // not: the mark inside it still says whose it was.
    fs::remove_dir_all(repo.join("worktrees")).unwrap();
    assert!(tree.join(".git").is_file());
    assert!(fixture.git.remove_worktree(&repo, &tree).unwrap());
    assert!(!tree.exists());
    assert_eq!(
        fixture
            .git
            .ensure_worktree(&repo, &tree, BRANCH, &base)
            .unwrap(),
        WorktreeOutcome::Created
    );
}

#[test]
fn directories_and_branches_in_other_use_are_refused() {
    let fixture = Fixture::new();
    let repo = fixture.repo();
    let (tree, base) = fixture.worktree();
    let other_branch = "treadmill/i000002-second";

    // The directory is the working tree of another branch.
    let error = fixture
        .git
        .ensure_worktree(&repo, &tree, other_branch, &base)
        .unwrap_err();
    assert!(matches!(error, Error::WorktreeMismatch { .. }), "{error}");
    assert!(error.to_string().contains(BRANCH), "{error}");

    // The branch is checked out somewhere else.
    let elsewhere = fixture.tree("elsewhere");
    let error = fixture
        .git
        .ensure_worktree(&repo, &elsewhere, BRANCH, &base)
        .unwrap_err();
    assert!(matches!(error, Error::WorktreeMismatch { .. }), "{error}");
    assert!(!elsewhere.exists());

    // The directory holds files of unknown origin.
    let foreign = fixture.tree("foreign");
    write(&foreign, "notes.txt", "mine\n");
    let error = fixture
        .git
        .ensure_worktree(&repo, &foreign, other_branch, &base)
        .unwrap_err();
    assert!(matches!(error, Error::WorktreeMismatch { .. }), "{error}");
    let error = fixture.git.remove_worktree(&repo, &foreign).unwrap_err();
    assert!(matches!(error, Error::NotAWorktree { .. }), "{error}");
    assert_eq!(
        fs::read_to_string(foreign.join("notes.txt")).unwrap(),
        "mine\n"
    );
    assert_eq!(fixture.git.branch_head(&repo, other_branch).unwrap(), None);

    // An empty directory is fine.
    let empty = fixture.tree("empty");
    fs::create_dir_all(&empty).unwrap();
    assert_eq!(
        fixture
            .git
            .ensure_worktree(&repo, &empty, other_branch, &base)
            .unwrap(),
        WorktreeOutcome::Created
    );
}

#[test]
fn only_the_engines_own_branches_are_created_pushed_and_deleted() {
    let fixture = Fixture::new();
    let repo = fixture.repo();
    let base = fixture.base();
    let not_owned = |error: Error| {
        assert!(matches!(error, Error::NotOwned { .. }), "{error}");
    };

    for branch in ["main", "feature/x", "treadmill/"] {
        if branch.ends_with('/') {
            // Not even a branch name.
            assert!(
                fixture
                    .git
                    .ensure_worktree(&repo, &fixture.tree("x"), branch, &base)
                    .is_err()
            );
            continue;
        }
        not_owned(
            fixture
                .git
                .ensure_worktree(&repo, &fixture.tree("x"), branch, &base)
                .unwrap_err(),
        );
        not_owned(
            fixture
                .git
                .push_branch(&repo, "origin", branch)
                .unwrap_err(),
        );
        not_owned(fixture.git.delete_branch(&repo, branch).unwrap_err());
        not_owned(
            fixture
                .git
                .delete_remote_branch(&repo, "origin", branch)
                .unwrap_err(),
        );
    }
    assert!(!fixture.tree("x").exists());
    assert_eq!(fixture.origin_branch("main"), Some(base));
}

// ---------------------------------------------------------------------------
// Staging and committing.
// ---------------------------------------------------------------------------

#[test]
fn the_tree_id_is_a_fingerprint_of_the_content() {
    let fixture = Fixture::new();
    let (tree, base) = fixture.worktree();
    let clean = fixture.git.stage_all(&tree).unwrap();
    assert_eq!(clean, fixture.git.tree_of(&tree, &base).unwrap());

    // A to B.
    write(&tree, "README.md", "# B\n");
    let changed = fixture.git.stage_all(&tree).unwrap();
    assert_ne!(changed, clean);
    assert_eq!(fixture.git.stage_all(&tree).unwrap(), changed);

    // New files and deleted files count.
    write(&tree, "new.txt", "new\n");
    let with_new = fixture.git.stage_all(&tree).unwrap();
    assert_ne!(with_new, changed);
    fs::remove_file(tree.join("new.txt")).unwrap();
    assert_eq!(fixture.git.stage_all(&tree).unwrap(), changed);

    // Ignored files do not.
    write(&tree, "target/debug/big", "build output\n");
    write(&tree, "run.log", "noise\n");
    assert_eq!(fixture.git.stage_all(&tree).unwrap(), changed);

    // And back to A: the same id as at the start, whatever came between.
    write(&tree, "README.md", "# Demo\n");
    assert_eq!(fixture.git.stage_all(&tree).unwrap(), clean);
}

#[test]
fn a_commit_is_made_once_with_the_message_as_given() {
    let fixture = Fixture::new();
    let (tree, base) = fixture.worktree();

    // Nothing changed: nothing is committed.
    let nothing = fixture.git.commit_all(&tree, "Nothing\n").unwrap();
    assert!(!nothing.created);
    assert_eq!(nothing.commit, base);

    write(&tree, "dice.rs", "fn roll() {}\n");
    fs::remove_file(tree.join(".gitignore")).unwrap();
    let message = "Add a dice roller\n\n# not a comment\n  indented\n\nTreadmill-Iteration: 1\n";
    let first = fixture.git.commit_all(&tree, message).unwrap();
    assert!(first.created);
    assert_ne!(first.commit, base);
    assert_eq!(fixture.git.head(&tree).unwrap(), first.commit);

    assert_eq!(
        fixture.raw(&tree, &["log", "-1", "--format=%B"]),
        message.trim_end()
    );
    assert_eq!(
        fixture.raw(&tree, &["log", "-1", "--format=%an <%ae> / %cn <%ce> / %P"]),
        format!("Treadmill <treadmill@localhost> / Treadmill <treadmill@localhost> / {base}")
    );
    assert_eq!(
        fixture.raw(&tree, &["show", "--format=", "--name-status", "HEAD"]),
        "D\t.gitignore\nA\tdice.rs"
    );

    // The same call again, as after a crash between commit and record.
    let again = fixture.git.commit_all(&tree, message).unwrap();
    assert!(!again.created);
    assert_eq!(again.commit, first.commit);
    assert_eq!(fixture.raw(&tree, &["rev-list", "--count", "HEAD"]), "2");
}

#[test]
fn an_empty_message_is_refused_by_git_and_nothing_is_committed() {
    let fixture = Fixture::new();
    let (tree, base) = fixture.worktree();
    write(&tree, "a.txt", "a\n");
    let error = fixture.git.commit_all(&tree, "").unwrap_err();
    assert!(matches!(error, Error::Failed { .. }), "{error}");
    assert_eq!(fixture.git.head(&tree).unwrap(), base);
}

/// Writes a script that leaves a mark when it is run.
fn tripwire(path: &Path, mark: &Path) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(
        path,
        format!("#!/bin/sh\ntouch '{}'\nexit 1\n", mark.display()),
    )
    .unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn programs_named_by_the_repository_are_not_run() {
    let fixture = Fixture::new();
    let repo = fixture.repo();
    let (tree, base) = fixture.worktree();
    let mark = fixture.dir.path().join("tripped");
    let script = fixture.dir.path().join("bin").join("tripwire");
    tripwire(&script, &mark);
    let script_text = script.to_str().unwrap();

    // Everything an agent with write access to the repository directory
    // could set up to have its own program run inside the engine's git.
    for hook in [
        "pre-commit",
        "commit-msg",
        "post-commit",
        "pre-push",
        "pre-merge-commit",
        "post-merge",
        "reference-transaction",
        "post-checkout",
    ] {
        tripwire(&repo.join("hooks").join(hook), &mark);
    }
    let alternative_hooks = fixture.dir.path().join("more-hooks");
    tripwire(&alternative_hooks.join("pre-commit"), &mark);
    for (key, value) in [
        ("core.hooksPath", alternative_hooks.to_str().unwrap()),
        ("core.fsmonitor", script_text),
        ("core.editor", script_text),
        ("core.pager", script_text),
        ("sequence.editor", script_text),
        ("diff.external", script_text),
        ("commit.gpgSign", "true"),
        ("gpg.program", script_text),
        ("diff.trip.textconv", script_text),
        ("diff.trip.command", script_text),
    ] {
        fixture.raw(&repo, &["config", key, value]);
    }
    write(&tree, ".gitattributes", "*.txt diff=trip\n");

    write(&tree, "a.txt", "a\n");
    let done = fixture.git.commit_all(&tree, "Add a\n").unwrap();
    assert!(done.created);
    fixture.git.push_branch(&repo, "origin", BRANCH).unwrap();
    let summary = fixture.git.diff(&repo, &base, &done.commit).unwrap();
    assert_eq!(summary.added_lines(), 2);

    let moved = fixture.others_push("b.txt", "b\n");
    let moved = {
        assert_eq!(fixture.base(), moved);
        moved
    };
    let merged = fixture
        .git
        .merge_into_worktree(&tree, &moved, "Catch up\n")
        .unwrap();
    assert!(matches!(merged, Merged::Merged { .. }), "{merged:?}");
    let head = fixture.git.head(&tree).unwrap();
    let squashed = fixture
        .git
        .squash(&repo, &moved, &head, "Squashed\n")
        .unwrap();
    fixture
        .git
        .advance_remote_branch(&repo, "origin", "main", &squashed)
        .unwrap();
    fixture.git.remove_worktree(&repo, &tree).unwrap();
    fixture.git.delete_branch(&repo, BRANCH).unwrap();
    fixture
        .git
        .delete_remote_branch(&repo, "origin", BRANCH)
        .unwrap();

    assert!(!mark.exists(), "a program named by the repository was run");
}

/// A repository of somebody else's in `dir`, with one commit of its own.
fn strangers_repository(fixture: &Fixture, dir: &Path) -> String {
    fs::create_dir_all(dir).unwrap();
    fixture.raw(dir, &["init", "--quiet", "--initial-branch=main"]);
    fs::write(dir.join("theirs.txt"), "theirs\n").unwrap();
    fixture.raw(dir, &["add", "--all"]);
    fixture.raw(dir, &["commit", "--quiet", "-m", "Theirs"]);
    fixture.raw(dir, &["rev-parse", "HEAD"])
}

#[test]
fn a_working_tree_cannot_say_that_it_belongs_to_another_repository() {
    type Change = fn(&Path, &Path);
    let changes: [(&str, Change); 5] = [
        ("a link to another", |link, other| {
            fs::remove_file(link).unwrap();
            fs::write(link, format!("gitdir: {}\n", other.display())).unwrap();
        }),
        ("another in its place", |link, other| {
            fs::remove_file(link).unwrap();
            fs::rename(other, link).unwrap();
        }),
        ("a symbolic link", |link, other| {
            fs::remove_file(link).unwrap();
            symlink(other, link).unwrap();
        }),
        ("nothing", |link, _| fs::remove_file(link).unwrap()),
        ("no link at all", |link, _| {
            fs::write(link, "x".repeat(100_000)).unwrap();
        }),
    ];
    for (name, change) in changes {
        let fixture = Fixture::new();
        fixture
            .git
            .own_trees(&fixture.repo(), &fixture.dir.path().join("worktrees"));
        let (tree, base) = fixture.worktree();
        let link = tree.join(".git");
        let as_made = fs::read_to_string(&link).unwrap();
        let stranger = fixture.dir.path().join("stranger");
        let theirs = strangers_repository(&fixture, &stranger);

        // Right before a look, a commit, and git's own bookkeeping.
        change(&link, &stranger.join(".git"));
        assert_eq!(fixture.git.head(&tree).unwrap(), base, "{name}");
        assert_eq!(fs::read_to_string(&link).unwrap(), as_made, "{name}");

        let again = fixture.dir.path().join("again");
        strangers_repository(&fixture, &again);
        change(&link, &again.join(".git"));
        write(&tree, "ours.txt", "ours\n");
        let done = fixture.git.commit_all(&tree, "Ours\n").unwrap();
        assert!(done.created, "{name}");
        assert_eq!(
            fixture.git.branch_head(&fixture.repo(), BRANCH).unwrap(),
            Some(done.commit),
            "{name}"
        );

        let last = fixture.dir.path().join("last");
        strangers_repository(&fixture, &last);
        change(&link, &last.join(".git"));
        let outcome = fixture
            .git
            .ensure_worktree(&fixture.repo(), &tree, BRANCH, &base)
            .unwrap();
        assert_eq!(outcome, WorktreeOutcome::Existing, "{name}");
        assert_eq!(fs::read_to_string(&link).unwrap(), as_made, "{name}");

        if stranger.join(".git").exists() {
            assert_eq!(fixture.raw(&stranger, &["rev-parse", "HEAD"]), theirs);
        }
        assert!(fixture.git.remove_worktree(&fixture.repo(), &tree).unwrap());
    }
}

#[test]
fn what_an_earlier_look_recorded_is_let_go_when_it_is_ignored_since() {
    let fixture = Fixture::new();
    let (tree, _) = fixture.worktree();
    // In a commit, and ignored: it stays, as git has it.
    write(&tree, "kept.log", "one\n");
    fixture.raw(&tree, &["add", "--force", "kept.log"]);
    fixture.raw(&tree, &["commit", "--quiet", "-m", "Keep a log"]);

    write(&tree, "src.txt", "work\n");
    for number in 0..450 {
        write(&tree, &format!("out dir/{number}.o"), "output\n");
    }
    let everything = fixture.git.stage_all(&tree).unwrap();
    let ignore = fs::read_to_string(tree.join(".gitignore")).unwrap() + "/out dir/\n";
    write(&tree, ".gitignore", &ignore);
    write(&tree, "kept.log", "two\n");
    let work = fixture.git.stage_all(&tree).unwrap();
    assert_ne!(everything, work);
    assert_eq!(
        fixture.raw(&tree, &["ls-tree", "-r", "--name-only", work.as_str()]),
        ".gitignore\nREADME.md\nkept.log\nsrc.txt"
    );
    assert_eq!(
        fixture.raw(&tree, &["show", &format!("{work}:kept.log")]),
        "two"
    );
    // The files themselves are not touched.
    assert!(tree.join("out dir/449.o").is_file());
}

#[test]
fn a_tracked_repository_stays_tracked_when_it_is_ignored_too() {
    let fixture = Fixture::new();
    let (tree, _) = fixture.worktree();
    let inner = tree.join("target").join("lib [1]");
    let first = strangers_repository(&fixture, &inner);
    let path = "target/lib [1]";
    fixture.raw(&tree, &["update-index", "--add", "--", path]);
    fixture.raw(&tree, &["commit", "--quiet", "-m", "Track it"]);
    let recorded = || {
        fixture.git.stage_all(&tree).unwrap();
        let listed = fixture.raw(&tree, &["ls-files", "--stage"]);
        listed
            .lines()
            .find(|line| line.ends_with(path))
            .and_then(|line| line.split(' ').nth(1))
            .map(str::to_owned)
    };
    assert_eq!(recorded(), Some(first.clone()));

    // It moved on: the commit it is on now is what is recorded.
    fs::write(inner.join("theirs.txt"), "more\n").unwrap();
    fixture.raw(&inner, &["commit", "--quiet", "--all", "-m", "More"]);
    let second = fixture.raw(&inner, &["rev-parse", "HEAD"]);
    assert_ne!(first, second);
    assert_eq!(recorded(), Some(second.clone()));

    // It can no longer be read: the record stays as it was.
    fs::remove_dir_all(inner.join(".git")).unwrap();
    fs::write(inner.join(".git"), "nothing\n").unwrap();
    assert_eq!(recorded(), Some(second));
}

#[test]
fn git_is_told_where_the_repository_of_a_working_tree_is() {
    let fixture = Fixture::new();
    // Stands in for git and says what it was told.
    let program = fixture.dir.path().join("bin").join("says");
    fs::create_dir_all(program.parent().unwrap()).unwrap();
    fs::write(
        &program,
        "#!/bin/sh\necho \"dir=$GIT_DIR tree=$GIT_WORK_TREE\" >&2\nexit 9\n",
    )
    .unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
    let mut options = Options::new(fixture.dir.path().join("scratch"));
    options.program = program.into();
    let git = Git::new(options, Cancel::new());
    git.own_trees(&fixture.repo(), &fixture.dir.path().join("worktrees"));

    let (tree, _) = fixture.worktree();
    let said = git.stage_all(&tree).unwrap_err().to_string();
    let expected = format!(
        "dir={} tree={}",
        fixture.repo().join("worktrees/i000001").display(),
        tree.display()
    );
    assert!(said.contains(&expected), "{said}");
    // The repository itself is found by being where the command runs.
    let said = git.worktrees(&fixture.repo()).unwrap_err().to_string();
    assert!(said.contains("dir= tree="), "{said}");
}

#[test]
fn a_directory_among_the_working_trees_that_is_none_is_refused() {
    let fixture = Fixture::new();
    fixture
        .git
        .own_trees(&fixture.repo(), &fixture.dir.path().join("worktrees"));
    let (tree, _) = fixture.worktree();
    let stranger = fixture.tree("i000002");
    strangers_repository(&fixture, &stranger);
    for dir in [&stranger, &tree.join("below"), &fixture.tree("nowhere")] {
        let error = fixture.git.head(dir).unwrap_err();
        assert!(matches!(error, Error::NotAWorktree { .. }), "{error}");
    }
    // What is not among them is as before.
    let elsewhere = fixture.dir.path().join("elsewhere");
    let theirs = strangers_repository(&fixture, &elsewhere);
    assert_eq!(fixture.git.head(&elsewhere).unwrap().as_str(), theirs);
}

#[test]
fn git_is_not_run_inside_a_repository_that_lies_in_the_working_tree() {
    let fixture = Fixture::new();
    // Git as the engine runs it, writing down every program it starts.
    let trace = fixture.dir.path().join("trace");
    let program = fixture.dir.path().join("bin").join("traced-git");
    fs::create_dir_all(program.parent().unwrap()).unwrap();
    fs::write(
        &program,
        format!(
            "#!/bin/sh\nGIT_TRACE='{}' exec git \"$@\"\n",
            trace.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
    let mut options = Options::new(fixture.dir.path().join("scratch"));
    options.home = Some(fixture.dir.path().join("home"));
    options.program = program.into();
    let git = Git::new(options, Cancel::new());

    let (tree, _) = fixture.worktree();
    let inner = tree.join("vendor").join("a library");
    strangers_repository(&fixture, &inner);
    let first = git.stage_all(&tree).unwrap();
    // The second look finds the inner repository in the index.
    write(&inner, "theirs.txt", "changed\n");
    assert_eq!(git.stage_all(&tree).unwrap(), first);
    let done = git.commit_all(&tree, "Vendor a library\n").unwrap();
    assert!(done.created);
    assert_eq!(git.stage_all(&tree).unwrap(), first);

    // A conflict elsewhere: git looks at the files to say where it is.
    write(&tree, "README.md", "# Ours\n");
    git.commit_all(&tree, "Ours\n").unwrap();
    let moved = fixture.others_push("README.md", "# Theirs\n");
    fixture.base();
    write(&inner, "theirs.txt", "changed again\n");
    let merged = git
        .merge_into_worktree(&tree, &moved, "Catch up\n")
        .unwrap();
    assert_eq!(
        merged,
        Merged::Conflict {
            paths: vec!["README.md".to_owned()]
        }
    );

    let trace = fs::read_to_string(&trace).unwrap();
    assert!(trace.contains("built-in: git add"), "{trace}");
    assert!(!trace.contains("git status"), "{trace}");
}

// ---------------------------------------------------------------------------
// Pushing.
// ---------------------------------------------------------------------------

#[test]
fn a_push_sends_what_is_missing_and_nothing_twice() {
    let fixture = Fixture::new();
    let repo = fixture.repo();
    let (tree, _) = fixture.worktree();
    assert_eq!(fixture.origin_branch(BRANCH), None);

    write(&tree, "a.txt", "a\n");
    let first = fixture.git.commit_all(&tree, "Add a\n").unwrap().commit;
    assert_eq!(
        fixture.git.push_branch(&repo, "origin", BRANCH).unwrap(),
        Pushed::Updated
    );
    assert_eq!(fixture.origin_branch(BRANCH), Some(first));
    // As after a crash between push and record.
    assert_eq!(
        fixture.git.push_branch(&repo, "origin", BRANCH).unwrap(),
        Pushed::UpToDate
    );

    write(&tree, "b.txt", "b\n");
    let second = fixture.git.commit_all(&tree, "Add b\n").unwrap().commit;
    assert_eq!(
        fixture.git.push_branch(&repo, "origin", BRANCH).unwrap(),
        Pushed::Updated
    );
    assert_eq!(fixture.origin_branch(BRANCH), Some(second));
}

#[test]
fn a_push_never_discards_what_somebody_else_pushed() {
    let fixture = Fixture::new();
    let repo = fixture.repo();
    let (tree, _) = fixture.worktree();
    write(&tree, "a.txt", "a\n");
    fixture.git.commit_all(&tree, "Add a\n").unwrap();
    fixture.git.push_branch(&repo, "origin", BRANCH).unwrap();

    // A person pushes to the engine's branch.
    let seed = fixture.seed();
    fixture.raw(&seed, &["fetch", "--quiet", "origin", BRANCH]);
    fixture.raw(
        &seed,
        &["checkout", "--quiet", "-b", "theirs", "FETCH_HEAD"],
    );
    fs::write(seed.join("theirs.txt"), "theirs\n").unwrap();
    fixture.raw(&seed, &["add", "--all"]);
    fixture.raw(&seed, &["commit", "--quiet", "-m", "A person's fix"]);
    fixture.raw(
        &seed,
        &[
            "push",
            "--quiet",
            "origin",
            &format!("theirs:refs/heads/{BRANCH}"),
        ],
    );
    let theirs: Oid = fixture.raw(&seed, &["rev-parse", "HEAD"]).parse().unwrap();

    // The engine has a commit of its own on top of the old state.
    write(&tree, "b.txt", "b\n");
    fixture.git.commit_all(&tree, "Add b\n").unwrap();
    let error = fixture
        .git
        .push_branch(&repo, "origin", BRANCH)
        .unwrap_err();
    assert!(matches!(error, Error::NonFastForward { .. }), "{error}");
    assert_eq!(fixture.origin_branch(BRANCH), Some(theirs));
}

#[test]
fn a_branch_that_does_not_exist_cannot_be_pushed() {
    let fixture = Fixture::new();
    let error = fixture
        .git
        .push_branch(&fixture.repo(), "origin", "treadmill/i000009-none")
        .unwrap_err();
    assert!(matches!(error, Error::NoSuchBranch { .. }), "{error}");
}

#[test]
fn branches_are_deleted_once_and_not_from_under_a_working_tree() {
    let fixture = Fixture::new();
    let repo = fixture.repo();
    let (tree, _) = fixture.worktree();
    write(&tree, "a.txt", "a\n");
    fixture.git.commit_all(&tree, "Add a\n").unwrap();
    fixture.git.push_branch(&repo, "origin", BRANCH).unwrap();
    fixture.git.fetch_branch(&repo, "origin", BRANCH).unwrap();

    // Checked out: git refuses, and the branch stays.
    let error = fixture.git.delete_branch(&repo, BRANCH).unwrap_err();
    assert!(matches!(error, Error::Failed { .. }), "{error}");
    assert!(fixture.git.branch_head(&repo, BRANCH).unwrap().is_some());

    fixture.git.remove_worktree(&repo, &tree).unwrap();
    assert!(fixture.git.delete_branch(&repo, BRANCH).unwrap());
    assert!(!fixture.git.delete_branch(&repo, BRANCH).unwrap());
    assert_eq!(fixture.git.branch_head(&repo, BRANCH).unwrap(), None);

    assert!(
        fixture
            .git
            .delete_remote_branch(&repo, "origin", BRANCH)
            .unwrap()
    );
    assert!(
        !fixture
            .git
            .delete_remote_branch(&repo, "origin", BRANCH)
            .unwrap()
    );
    assert_eq!(fixture.origin_branch(BRANCH), None);
    assert_eq!(
        fixture.git.tracking_head(&repo, "origin", BRANCH).unwrap(),
        None
    );
}

// ---------------------------------------------------------------------------
// Comparing.
// ---------------------------------------------------------------------------

#[test]
fn a_change_is_summed_up_by_path_kind_and_size() {
    let fixture = Fixture::new();
    let repo = fixture.repo();
    let (tree, base) = fixture.worktree();

    // A first commit to change from.
    write(&tree, "src/keep.rs", "one\ntwo\nthree\n");
    write(&tree, "src/old name.rs", "moved\ncontent\n");
    write(&tree, "tool.sh", "#!/bin/sh\n");
    write(&tree, "doomed.txt", "bye\n");
    let from = fixture.git.commit_all(&tree, "Before\n").unwrap().commit;

    write(&tree, "src/keep.rs", "one\n2\nthree\nfour\n");
    fs::rename(tree.join("src/old name.rs"), tree.join("src/new name.rs")).unwrap();
    fs::set_permissions(tree.join("tool.sh"), fs::Permissions::from_mode(0o755)).unwrap();
    fs::remove_file(tree.join("doomed.txt")).unwrap();
    fs::write(tree.join("image.bin"), [0_u8, 159, 146, 150, 0, 1, 2, 3]).unwrap();
    symlink("src/keep.rs", tree.join("link")).unwrap();
    write(&tree, "한글 파일.md", "내용\n");
    let to = fixture.git.commit_all(&tree, "After\n").unwrap().commit;

    let summary = fixture.git.diff(&repo, &from, &to).unwrap();
    let seen: Vec<_> = summary
        .files
        .iter()
        .map(|file| (file.path.as_str(), file.kind, file.lines))
        .collect();
    assert_eq!(
        seen,
        [
            ("doomed.txt", ChangeKind::Deleted, Some((0, 1))),
            ("image.bin", ChangeKind::Added, None),
            ("link", ChangeKind::Added, Some((1, 0))),
            ("src/keep.rs", ChangeKind::Modified, Some((2, 1))),
            // A rename is a deletion and an addition, so that both paths
            // are seen.
            ("src/new name.rs", ChangeKind::Added, Some((2, 0))),
            ("src/old name.rs", ChangeKind::Deleted, Some((0, 2))),
            ("tool.sh", ChangeKind::Modified, Some((0, 0))),
            ("한글 파일.md", ChangeKind::Added, Some((1, 0))),
        ]
    );
    assert_eq!(summary.added_lines(), 6);
    assert_eq!(summary.deleted_lines(), 4);

    let by_path = |path: &str| summary.files.iter().find(|file| file.path == path).unwrap();
    assert_eq!(by_path("link").after, EntryKind::Symlink);
    assert!(by_path("tool.sh").mode_changed);
    assert!(!by_path("src/keep.rs").mode_changed);
    assert_eq!(by_path("doomed.txt").after, EntryKind::Absent);
    let uncounted: Vec<&str> = summary.uncounted().map(|file| file.path.as_str()).collect();
    assert_eq!(uncounted, ["image.bin"]);

    // The same commit twice, and the whole branch against its base.
    assert!(fixture.git.diff(&repo, &to, &to).unwrap().is_empty());
    assert_eq!(fixture.git.diff(&repo, &base, &to).unwrap().files.len(), 6);
}

#[test]
fn a_repository_inside_the_working_tree_shows_up_as_what_it_is() {
    let fixture = Fixture::new();
    let (tree, base) = fixture.worktree();

    // An agent cloned or created a repository inside the tree. Git records
    // a pointer to a commit instead of the files.
    let inner = tree.join("vendor").join("lib");
    fs::create_dir_all(&inner).unwrap();
    fixture.raw(&inner, &["init", "--quiet", "--initial-branch=main"]);
    fs::write(inner.join("code.rs"), "fn hidden() {}\n").unwrap();
    fixture.raw(&inner, &["add", "--all"]);
    fixture.raw(&inner, &["commit", "--quiet", "-m", "Inner"]);

    let done = fixture.git.commit_all(&tree, "Vendor a library\n").unwrap();
    let summary = fixture
        .git
        .diff(&fixture.repo(), &base, &done.commit)
        .unwrap();
    assert_eq!(summary.files.len(), 1);
    assert_eq!(summary.files[0].path, "vendor/lib");
    assert_eq!(summary.files[0].after, EntryKind::Gitlink);
    // Git counts the pointer as one line of text. It is not a line of code.
    assert_eq!(summary.files[0].lines, None);
    assert_eq!(summary.uncounted().count(), 1);
    assert_eq!(summary.added_lines(), 0);
}

#[test]
fn a_file_is_read_from_a_commit_not_from_a_working_tree() {
    let fixture = Fixture::new();
    let repo = fixture.repo();
    let (tree, base) = fixture.worktree();

    // The agent rewrites the file in its tree and even commits it.
    write(&tree, "README.md", "# Rewritten by the agent\n");
    fixture.git.commit_all(&tree, "Rewrite\n").unwrap();

    // The base still says what it said.
    assert_eq!(
        fixture
            .git
            .read_file(&repo, &base, "README.md")
            .unwrap()
            .as_deref(),
        Some(&b"# Demo\n"[..])
    );
    assert_eq!(
        fixture.git.read_file(&repo, &base, "missing.toml").unwrap(),
        None
    );
    assert_eq!(fixture.git.read_file(&repo, &base, "-x").unwrap(), None);
    // A directory is not a file.
    write(&tree, "dir/file", "x\n");
    let with_dir = fixture.git.commit_all(&tree, "Dir\n").unwrap().commit;
    assert_eq!(
        fixture.git.read_file(&repo, &with_dir, "dir").unwrap(),
        None
    );
    // A tree can be asked as well as a commit.
    let tree_id = fixture.git.tree_of(&repo, &with_dir).unwrap();
    assert_eq!(
        fixture
            .git
            .read_file(&repo, &tree_id, "dir/file")
            .unwrap()
            .as_deref(),
        Some(&b"x\n"[..])
    );
    assert_eq!(
        fixture
            .git
            .read_file(&repo, &with_dir, "dir/file")
            .unwrap()
            .as_deref(),
        Some(&b"x\n"[..])
    );
}

// ---------------------------------------------------------------------------
// Catching up with the base, and squashing.
// ---------------------------------------------------------------------------

#[test]
fn a_branch_catches_up_with_a_base_that_moved() {
    let fixture = Fixture::new();
    let (tree, base) = fixture.worktree();
    write(&tree, "ours.txt", "ours\n");
    let ours = fixture.git.commit_all(&tree, "Ours\n").unwrap().commit;

    // Nothing to catch up with.
    assert_eq!(
        fixture
            .git
            .merge_into_worktree(&tree, &base, "Sync\n")
            .unwrap(),
        Merged::UpToDate
    );

    let theirs = fixture.others_push("theirs.txt", "theirs\n");
    assert_eq!(fixture.base(), theirs);
    let merged = fixture
        .git
        .merge_into_worktree(&tree, &theirs, "Merge main into the branch\n")
        .unwrap();
    let Merged::Merged { commit } = merged else {
        panic!("{merged:?}");
    };
    assert_eq!(fixture.git.head(&tree).unwrap(), commit);
    assert!(tree.join("ours.txt").exists() && tree.join("theirs.txt").exists());
    assert_eq!(
        fixture.raw(&tree, &["log", "-1", "--format=%P"]),
        format!("{ours} {theirs}")
    );
    assert_eq!(
        fixture.raw(&tree, &["log", "-1", "--format=%B"]),
        "Merge main into the branch"
    );

    // Again: it is in.
    assert_eq!(
        fixture
            .git
            .merge_into_worktree(&tree, &theirs, "Sync\n")
            .unwrap(),
        Merged::UpToDate
    );
}

#[test]
fn a_conflict_is_reported_and_the_working_tree_is_as_before() {
    let fixture = Fixture::new();
    let (tree, _) = fixture.worktree();
    write(&tree, "README.md", "# Ours\n");
    write(&tree, "ours.txt", "ours\n");
    let ours = fixture.git.commit_all(&tree, "Ours\n").unwrap().commit;
    let before = fixture.git.stage_all(&tree).unwrap();

    let theirs = fixture.others_push("README.md", "# Theirs\n");
    fixture.base();
    let merged = fixture
        .git
        .merge_into_worktree(&tree, &theirs, "Sync\n")
        .unwrap();
    assert_eq!(
        merged,
        Merged::Conflict {
            paths: vec!["README.md".to_owned()]
        }
    );
    assert_eq!(fixture.git.head(&tree).unwrap(), ours);
    assert_eq!(fixture.git.stage_all(&tree).unwrap(), before);
    assert_eq!(
        fs::read_to_string(tree.join("README.md")).unwrap(),
        "# Ours\n"
    );

    // And the same answer when asked again.
    let again = fixture
        .git
        .merge_into_worktree(&tree, &theirs, "Sync\n")
        .unwrap();
    assert!(matches!(again, Merged::Conflict { .. }), "{again:?}");
}

#[test]
fn a_merge_that_was_interrupted_is_undone_before_the_next() {
    let fixture = Fixture::new();
    let (tree, _) = fixture.worktree();
    write(&tree, "README.md", "# Ours\n");
    let ours = fixture.git.commit_all(&tree, "Ours\n").unwrap().commit;
    let conflicting = fixture.others_push("README.md", "# Theirs\n");
    fixture.base();

    // The engine died in the middle of a merge: conflict markers in the
    // file, a merge under way.
    let status = Command::new("git")
        .args(["merge", "--no-edit", conflicting.as_str()])
        .current_dir(&tree)
        .env("HOME", fixture.dir.path().join("home"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "x")
        .env("GIT_AUTHOR_EMAIL", "x@example.com")
        .env("GIT_COMMITTER_NAME", "x")
        .env("GIT_COMMITTER_EMAIL", "x@example.com")
        .output()
        .unwrap();
    assert!(!status.status.success());
    assert!(
        fs::read_to_string(tree.join("README.md"))
            .unwrap()
            .contains("<<<<<<<")
    );

    let merged = fixture
        .git
        .merge_into_worktree(&tree, &conflicting, "Sync\n")
        .unwrap();
    assert!(matches!(merged, Merged::Conflict { .. }), "{merged:?}");
    assert_eq!(fixture.git.head(&tree).unwrap(), ours);
    assert_eq!(
        fs::read_to_string(tree.join("README.md")).unwrap(),
        "# Ours\n"
    );
}

#[test]
fn uncommitted_changes_stop_a_merge_before_it_starts() {
    let fixture = Fixture::new();
    let (tree, _) = fixture.worktree();
    let theirs = fixture.others_push("theirs.txt", "theirs\n");
    fixture.base();
    write(&tree, "wip.txt", "not committed\n");
    let error = fixture
        .git
        .merge_into_worktree(&tree, &theirs, "Sync\n")
        .unwrap_err();
    assert!(matches!(error, Error::DirtyWorktree { .. }), "{error}");
    assert!(tree.join("wip.txt").exists());
    assert!(!tree.join("theirs.txt").exists());
}

#[test]
fn undoing_a_commit_puts_back_exactly_what_was_there_before_it() {
    let fixture = Fixture::new();
    let repo = fixture.repo();
    let (tree, _) = fixture.worktree();
    write(&tree, "a.txt", "a\n");
    let first = fixture.git.commit_all(&tree, "Add a\n").unwrap().commit;
    write(&tree, "a.txt", "changed\n");
    write(&tree, "b.txt", "b\n");
    fs::remove_file(tree.join("README.md")).unwrap();
    let second = fixture
        .git
        .commit_all(&tree, "Change much\n")
        .unwrap()
        .commit;

    assert_eq!(
        fixture.git.parents(&repo, &second).unwrap(),
        std::slice::from_ref(&first)
    );
    assert_eq!(fixture.git.subject(&repo, &second).unwrap(), "Change much");

    let message = "Revert \"Change much\"\n\nIt broke the gates.\n";
    let undone = fixture
        .git
        .undo(&repo, &second, message)
        .unwrap()
        .expect("an ordinary commit can be undone");
    // It comes after the commit it undoes, so it can be pushed on top of
    // it, and it holds what the commit before held: nothing more or less.
    assert_eq!(
        fixture.git.parents(&repo, &undone).unwrap(),
        std::slice::from_ref(&second)
    );
    assert_eq!(
        fixture.git.tree_of(&repo, &undone).unwrap(),
        fixture.git.tree_of(&repo, &first).unwrap()
    );
    assert_eq!(
        fixture.raw(&repo, &["log", "-1", "--format=%B", undone.as_str()]),
        message.trim_end()
    );
    assert_eq!(
        fixture.git.subject(&repo, &undone).unwrap(),
        "Revert \"Change much\""
    );
    assert!(
        fixture
            .git
            .diff(&repo, &first, &undone)
            .unwrap()
            .files
            .is_empty()
    );
    // Nothing moved: the commit is there and nothing points at it.
    assert_eq!(
        fixture.git.branch_head(&repo, BRANCH).unwrap(),
        Some(second.clone())
    );

    // The engine recognises such a commit when it finds one, and takes
    // nothing else for one.
    assert!(fixture.git.undoes(&repo, &undone, &second).unwrap());
    assert!(!fixture.git.undoes(&repo, &undone, &first).unwrap());
    assert!(!fixture.git.undoes(&repo, &second, &first).unwrap());
    assert!(!fixture.git.undoes(&repo, &first, &second).unwrap());
    let unknown: Oid = "0123456789abcdef0123456789abcdef01234567".parse().unwrap();
    assert!(!fixture.git.undoes(&repo, &unknown, &second).unwrap());
    assert!(!fixture.git.undoes(&repo, &undone, &unknown).unwrap());
    // A commit on top of it with other content is not its undoing.
    let other = fixture
        .git
        .squash(&repo, &second, &second, "Same\n")
        .unwrap();
    assert!(!fixture.git.undoes(&repo, &other, &second).unwrap());

    // Undoing the undoing brings the content back.
    let redone = fixture
        .git
        .undo(&repo, &undone, "Again\n")
        .unwrap()
        .unwrap();
    assert_eq!(
        fixture.git.tree_of(&repo, &redone).unwrap(),
        fixture.git.tree_of(&repo, &second).unwrap()
    );
}

#[test]
fn a_commit_without_exactly_one_commit_before_it_is_not_undone() {
    let fixture = Fixture::new();
    let repo = fixture.repo();
    let (tree, base) = fixture.worktree();

    // The first commit of a history has nothing before it.
    let root: Oid = fixture
        .raw(&repo, &["rev-list", "--max-parents=0", base.as_str()])
        .lines()
        .next()
        .unwrap()
        .parse()
        .unwrap();
    assert!(fixture.git.parents(&repo, &root).unwrap().is_empty());
    assert_eq!(fixture.git.undo(&repo, &root, "Undo\n").unwrap(), None);

    // A merge has two commits before it, and "before" means neither.
    write(&tree, "ours.txt", "ours\n");
    fixture.git.commit_all(&tree, "Ours\n").unwrap();
    let theirs = fixture.others_push("theirs.txt", "theirs\n");
    fixture.base();
    let Merged::Merged { commit: merge } = fixture
        .git
        .merge_into_worktree(&tree, &theirs, "Sync\n")
        .unwrap()
    else {
        panic!("the merge did not happen");
    };
    assert_eq!(fixture.git.parents(&repo, &merge).unwrap().len(), 2);
    assert_eq!(fixture.git.undo(&repo, &merge, "Undo\n").unwrap(), None);

    // A commit the repository does not have is an error, not "no".
    let unknown: Oid = "0123456789abcdef0123456789abcdef01234567".parse().unwrap();
    assert!(fixture.git.parents(&repo, &unknown).is_err());
    assert!(fixture.git.undo(&repo, &unknown, "Undo\n").is_err());
}

#[test]
fn a_squash_is_one_commit_on_the_base_with_the_content_of_the_head() {
    let fixture = Fixture::new();
    let repo = fixture.repo();
    let (tree, base) = fixture.worktree();
    write(&tree, "a.txt", "a\n");
    fixture.git.commit_all(&tree, "Add a\n").unwrap();
    write(&tree, "b.txt", "b\n");
    let head = fixture.git.commit_all(&tree, "Add b\n").unwrap().commit;

    let message = "[treadmill #1] Add a and b\n\nTreadmill-Iteration: 1\n";
    let squashed = fixture.git.squash(&repo, &base, &head, message).unwrap();
    assert_eq!(
        fixture.raw(&repo, &["log", "-1", "--format=%P", squashed.as_str()]),
        base.as_str()
    );
    assert_eq!(
        fixture.git.tree_of(&repo, &squashed).unwrap(),
        fixture.git.tree_of(&repo, &head).unwrap()
    );
    assert_eq!(
        fixture.raw(&repo, &["log", "-1", "--format=%B", squashed.as_str()]),
        message.trim_end()
    );
    // Nothing points at it yet, and nothing else moved.
    assert_eq!(
        fixture.git.branch_head(&repo, BRANCH).unwrap(),
        Some(head.clone())
    );
    assert_eq!(fixture.origin_branch("main"), Some(base.clone()));

    // It can be kept and found again.
    assert_eq!(fixture.git.pinned(&repo, "merge/i000001").unwrap(), None);
    fixture.git.pin(&repo, "merge/i000001", &squashed).unwrap();
    fixture.git.pin(&repo, "merge/i000001", &squashed).unwrap();
    assert_eq!(
        fixture.git.pinned(&repo, "merge/i000001").unwrap(),
        Some(squashed.clone())
    );

    // The base moves forward to it, once.
    assert_eq!(
        fixture
            .git
            .advance_remote_branch(&repo, "origin", "main", &squashed)
            .unwrap(),
        Pushed::Updated
    );
    assert_eq!(
        fixture
            .git
            .advance_remote_branch(&repo, "origin", "main", &squashed)
            .unwrap(),
        Pushed::UpToDate
    );
    assert_eq!(fixture.origin_branch("main"), Some(squashed.clone()));
    assert_eq!(fixture.base(), squashed);

    assert!(fixture.git.unpin(&repo, "merge/i000001").unwrap());
    assert!(!fixture.git.unpin(&repo, "merge/i000001").unwrap());
}

#[test]
fn a_branch_that_is_behind_its_base_cannot_be_squashed_or_pushed_over_it() {
    let fixture = Fixture::new();
    let repo = fixture.repo();
    let (tree, base) = fixture.worktree();
    write(&tree, "a.txt", "a\n");
    let head = fixture.git.commit_all(&tree, "Add a\n").unwrap().commit;
    let moved = fixture.others_push("theirs.txt", "theirs\n");
    assert_eq!(fixture.base(), moved);

    // Squashing onto the new base would silently drop what the base gained.
    let error = fixture
        .git
        .squash(&repo, &moved, &head, "Squash\n")
        .unwrap_err();
    assert!(matches!(error, Error::NotDescendant { .. }), "{error}");

    // A squash made on the old base does not fit on the new one.
    let stale = fixture.git.squash(&repo, &base, &head, "Squash\n").unwrap();
    let error = fixture
        .git
        .advance_remote_branch(&repo, "origin", "main", &stale)
        .unwrap_err();
    assert!(matches!(error, Error::NonFastForward { .. }), "{error}");
    assert_eq!(fixture.origin_branch("main"), Some(moved));
}

/// Installs a hook in the origin. The engine's git runs no hooks of its own
/// repository, but what the remote does on its side is the remote's business.
fn origin_hook(fixture: &Fixture, name: &str, script: &str) {
    let hook = fixture.origin().join("hooks").join(name);
    fs::create_dir_all(hook.parent().unwrap()).unwrap();
    fs::write(&hook, script).unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn a_push_that_loses_a_race_is_told_apart_from_other_refusals() {
    let fixture = Fixture::new();
    let repo = fixture.repo();
    let (tree, base) = fixture.worktree();
    write(&tree, "a.txt", "a\n");
    let head = fixture.git.commit_all(&tree, "Add a\n").unwrap().commit;
    let squashed = fixture.git.squash(&repo, &base, &head, "Squash\n").unwrap();

    // Somebody else's commit is already in the origin, on a side branch.
    let seed = fixture.seed();
    fs::write(seed.join("theirs.txt"), "theirs\n").unwrap();
    fixture.raw(&seed, &["add", "--all"]);
    fixture.raw(&seed, &["commit", "--quiet", "-m", "Theirs"]);
    fixture.raw(&seed, &["push", "--quiet", "origin", "main:side"]);
    let theirs: Oid = fixture.raw(&seed, &["rev-parse", "HEAD"]).parse().unwrap();

    // It reaches `main` after this crate has looked at the origin and
    // before the origin updates the branch: the narrowest window there is.
    origin_hook(
        &fixture,
        "update",
        "#!/bin/sh\nexec git update-ref refs/heads/main refs/heads/side\n",
    );
    let error = fixture
        .git
        .advance_remote_branch(&repo, "origin", "main", &squashed)
        .unwrap_err();
    assert!(matches!(error, Error::NonFastForward { .. }), "{error}");
    assert_eq!(fixture.origin_branch("main"), Some(theirs));

    // A refusal that has nothing to do with a race keeps its own reason.
    fs::remove_file(fixture.origin().join("hooks/update")).unwrap();
    origin_hook(
        &fixture,
        "pre-receive",
        "#!/bin/sh\necho 'closed for maintenance' >&2\nexit 1\n",
    );
    let error = fixture
        .git
        .push_branch(&repo, "origin", BRANCH)
        .unwrap_err();
    match error {
        Error::Failed { stderr, .. } => {
            assert!(stderr.contains("closed for maintenance"), "{stderr}")
        }
        other => panic!("unexpected error: {other}"),
    }
    assert_eq!(fixture.origin_branch(BRANCH), None);
}

// ---------------------------------------------------------------------------
// Files kept on a branch without a working tree.
// ---------------------------------------------------------------------------

const KEPT: &str = "treadmill/ledger";

/// Writes `content` to a file outside every repository and stores it.
fn stored(fixture: &Fixture, name: &str, content: &[u8]) -> (String, Oid) {
    let dir = fixture.dir.path().join("files");
    fs::create_dir_all(&dir).unwrap();
    let file = dir.join(name);
    fs::write(&file, content).unwrap();
    let blob = fixture.git.store_file(&fixture.repo(), &file).unwrap();
    (name.to_owned(), blob)
}

#[test]
fn files_are_kept_on_a_branch_without_a_working_tree() {
    let fixture = Fixture::new();
    let repo = fixture.repo();
    fixture.base();

    // Bytes that a conversion of line ends or of encoding would change.
    let first = b"{\"seq\":1}\r\n{\"seq\":2}\n\xff\x00 no end of line";
    let one = stored(&fixture, "journal-1.jsonl", first);
    let two = stored(&fixture, "journal-2.jsonl", b"");
    // The same content is the same object, whatever the file is called.
    assert_eq!(stored(&fixture, "copy", first).1, one.1);

    let files = [two.clone(), one.clone()];
    let start = fixture
        .git
        .commit_files(&repo, &files, None, "Mirror the journal\n")
        .unwrap();
    let kept = fixture.git.stored_files(&repo, &start).unwrap();
    assert_eq!(
        kept.iter()
            .map(|file| (file.name.as_str(), &file.blob, file.size))
            .collect::<Vec<_>>(),
        [
            ("journal-1.jsonl", &one.1, first.len() as u64),
            ("journal-2.jsonl", &two.1, 0),
        ]
    );
    assert_eq!(fixture.git.stored_content(&repo, &one.1).unwrap(), first);

    // The commit starts a history of its own, apart from the code.
    assert_eq!(fixture.git.parents(&repo, &start).unwrap(), []);
    assert_eq!(
        fixture.raw(&repo, &["log", "-1", "--format=%s", start.as_str()]),
        "Mirror the journal"
    );

    // Nothing has moved yet. The branch of the remote is made, and a second
    // push of the same commit sends nothing.
    assert_eq!(fixture.origin_branch(KEPT), None);
    let push = |commit: &Oid| {
        fixture
            .git
            .advance_remote_branch(&repo, "origin", KEPT, commit)
    };
    assert_eq!(push(&start).unwrap(), Pushed::Updated);
    assert_eq!(push(&start).unwrap(), Pushed::UpToDate);
    assert_eq!(fixture.origin_branch(KEPT), Some(start.clone()));
    // No local branch was needed for it.
    assert_eq!(fixture.git.branch_head(&repo, KEPT).unwrap(), None);

    // The first file grows and a third appears; the commit follows the
    // first one.
    let mut longer = first.to_vec();
    longer.extend_from_slice(b"\n{\"seq\":3}\n");
    let grown = stored(&fixture, "journal-1.jsonl", &longer);
    let three = stored(&fixture, "journal-3.jsonl", b"{\"seq\":4}\n");
    let next = fixture
        .git
        .commit_files(
            &repo,
            &[grown.clone(), two.clone(), three],
            Some(&start),
            "Mirror the journal\n",
        )
        .unwrap();
    assert_eq!(
        fixture.git.parents(&repo, &next).unwrap(),
        std::slice::from_ref(&start)
    );
    assert_eq!(push(&next).unwrap(), Pushed::Updated);

    // Another repository gets all of it from the remote, byte for byte.
    let other = fixture.dir.path().join("other-repo");
    fixture
        .git
        .ensure_repository(&other, "origin", fixture.origin().to_str().unwrap())
        .unwrap();
    let there = fixture
        .git
        .fetch_branch(&other, "origin", KEPT)
        .unwrap()
        .unwrap();
    assert_eq!(there, next);
    let files = fixture.git.stored_files(&other, &there).unwrap();
    assert_eq!(files.len(), 3);
    assert_eq!(files[0].blob, grown.1);
    assert_eq!(
        fixture.git.stored_content(&other, &files[0].blob).unwrap(),
        longer
    );
    // No working tree was involved on the way.
    assert!(!fixture.dir.path().join("worktrees").exists());
}

#[test]
fn a_branch_of_kept_files_moves_forward_or_not_at_all() {
    let fixture = Fixture::new();
    let repo = fixture.repo();
    fixture.base();
    let commit = |content: &[u8], parent: Option<&Oid>| {
        fixture
            .git
            .commit_files(
                &repo,
                &[stored(&fixture, "journal-1.jsonl", content)],
                parent,
                "Mirror\n",
            )
            .unwrap()
    };

    let ours = commit(b"ours\n", None);
    fixture
        .git
        .advance_remote_branch(&repo, "origin", KEPT, &ours)
        .unwrap();

    // A commit that does not contain the one the branch is at: what is at
    // the remote is not dropped for it.
    let theirs = commit(b"theirs\n", None);
    let error = fixture
        .git
        .advance_remote_branch(&repo, "origin", KEPT, &theirs)
        .unwrap_err();
    assert!(matches!(error, Error::NonFastForward { .. }), "{error}");
    assert_eq!(fixture.origin_branch(KEPT), Some(ours.clone()));

    // One that follows it goes through.
    let more = commit(b"ours\nand more\n", Some(&ours));
    assert_eq!(
        fixture
            .git
            .advance_remote_branch(&repo, "origin", KEPT, &more)
            .unwrap(),
        Pushed::Updated
    );
    assert_eq!(fixture.origin_branch(KEPT), Some(more));
}

#[test]
fn a_commit_that_holds_more_than_plain_files_is_not_read_as_kept_files() {
    let fixture = Fixture::new();
    let repo = fixture.repo();

    // The code: it has a file whose name starts with a dot.
    let base = fixture.base();
    let error = fixture.git.stored_files(&repo, &base).unwrap_err();
    assert!(matches!(error, Error::Unexpected { .. }), "{error}");

    // A directory, in a commit that has nothing else wrong with it.
    let seed = fixture.seed();
    fixture.raw(&seed, &["checkout", "--quiet", "--orphan", "odd"]);
    fixture.raw(&seed, &["rm", "--quiet", "-rf", "."]);
    write(&seed, "plain.txt", "plain\n");
    write(&seed, "dir/inner.txt", "inner\n");
    fixture.raw(&seed, &["add", "--all"]);
    fixture.raw(&seed, &["commit", "--quiet", "-m", "Odd"]);
    fixture.raw(&seed, &["push", "--quiet", "origin", "odd:treadmill/odd"]);
    let odd = fixture
        .git
        .fetch_branch(&repo, "origin", "treadmill/odd")
        .unwrap()
        .unwrap();
    let error = fixture.git.stored_files(&repo, &odd).unwrap_err();
    assert!(matches!(error, Error::Unexpected { .. }), "{error}");

    // Names that are not plain never get into a commit made here.
    let (_, blob) = stored(&fixture, "plain", b"x\n");
    for names in [
        vec!["a/b"],
        vec![".git"],
        vec!["-x"],
        vec!["a\tb"],
        vec!["twice", "twice"],
    ] {
        let files: Vec<(String, Oid)> = names
            .iter()
            .map(|name| ((*name).to_owned(), blob.clone()))
            .collect();
        let error = fixture
            .git
            .commit_files(&repo, &files, None, "Mirror\n")
            .unwrap_err();
        assert!(
            matches!(error, Error::Unexpected { .. }),
            "{names:?}: {error}"
        );
    }
}

#[test]
fn a_look_that_failed_does_not_lose_a_tracked_repository() {
    let fixture = Fixture::new();
    let (tree, _) = fixture.worktree();
    let commit = strangers_repository(&fixture, &tree.join("target/lib"));
    fixture.raw(&tree, &["update-index", "--add", "--", "target/lib"]);
    fixture.raw(&tree, &["commit", "--quiet", "-m", "Track it"]);
    let whole = fixture.git.stage_all(&tree).unwrap();

    // A repository without a commit cannot be added, and the look fails.
    fixture.raw(&tree, &["init", "--quiet", "empty"]);
    fixture.git.stage_all(&tree).unwrap_err();
    fs::remove_dir_all(tree.join("empty")).unwrap();
    assert_eq!(fixture.git.stage_all(&tree).unwrap(), whole);
    let listed = fixture.raw(&tree, &["ls-files", "--stage", "target/lib"]);
    assert!(listed.contains(&commit), "{listed}");

    // One that was really removed is gone.
    fs::remove_dir_all(tree.join("target/lib")).unwrap();
    assert_ne!(fixture.git.stage_all(&tree).unwrap(), whole);
    assert_eq!(fixture.raw(&tree, &["ls-files", "target"]), "");
}
