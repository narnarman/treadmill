//! The local forge against the real git program.
//!
//! Each test has a directory of its own with `origin.git`, a bare repository
//! that plays the remote; `repo`, the engine's repository; `seed`, an
//! ordinary clone in which a person works with plain git; and `forge`, where
//! the forge keeps its records.

#![cfg(unix)]
#![allow(clippy::unwrap_used, reason = "test code")]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use tempfile::TempDir;
use treadmill_forge::{
    Change, ChangeId, ChangeSpec, ChangeState, CheckState, ControlSignals, Forge, ForgeError,
    LocalForge, MergeRequest, MergeResult, Oid,
};
use treadmill_git::{Git, Options};
use treadmill_proc::Cancel;

const HEAD: &str = "treadmill/i000001-first";
/// Where a merge of [`HEAD`] is pinned while it is under way. The name is
/// part of what is on disk, so a test spells it out.
const PIN: &str = "merge/treadmill/i000001-first";

struct Fixture {
    dir: TempDir,
    git: Arc<Git>,
    forge: LocalForge,
}

impl Fixture {
    /// An origin with one commit on `main`, the engine's repository pointed
    /// at it, and a forge with no changes.
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("home")).unwrap();
        let mut options = Options::new(dir.path().join("scratch"));
        // The developer's own git configuration must not leak into tests.
        options.home = Some(dir.path().join("home"));
        let git = Arc::new(Git::new(options, Cancel::new()));
        let forge = LocalForge::new(
            Arc::clone(&git),
            dir.path().join("repo"),
            "origin",
            dir.path().join("forge"),
        );
        let fixture = Self { dir, git, forge };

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

    fn records(&self) -> PathBuf {
        self.dir.path().join("forge").join("changes")
    }

    /// Plain git, for what a person does and for checking results by another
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

    fn origin_branch(&self, branch: &str) -> Option<Oid> {
        self.git
            .remote_branch(&self.repo(), "origin", branch)
            .unwrap()
    }

    fn base(&self) -> Oid {
        self.origin_branch("main").expect("origin has main")
    }

    /// The engine's part before a change is opened: a working tree of
    /// `branch` at the current base, one more file in it, committed and
    /// pushed. Returns the commit. Repeating it for a branch adds a commit.
    fn work(&self, branch: &str, file: &str) -> Oid {
        let repo = self.repo();
        let base = self
            .git
            .fetch_branch(&repo, "origin", "main")
            .unwrap()
            .unwrap();
        let tree = self
            .dir
            .path()
            .join("worktrees")
            .join(branch.replace('/', "-"));
        self.git
            .ensure_worktree(&repo, &tree, branch, &base)
            .unwrap();
        fs::write(tree.join(file), format!("content of {file}\n")).unwrap();
        let commit = self
            .git
            .commit_all(&tree, &format!("Add {file}\n"))
            .unwrap()
            .commit;
        self.git.push_branch(&repo, "origin", branch).unwrap();
        commit
    }

    /// The working tree that [`work`](Self::work) made for `branch`.
    fn tree(&self, branch: &str) -> PathBuf {
        self.dir
            .path()
            .join("worktrees")
            .join(branch.replace('/', "-"))
    }

    /// Somebody else commits to `main` at the origin. Returns the commit.
    fn others_push(&self, file: &str) -> Oid {
        let seed = self.seed();
        self.raw(&seed, &["pull", "--quiet", "--ff-only", "origin", "main"]);
        fs::write(seed.join(file), "theirs\n").unwrap();
        self.raw(&seed, &["add", "--all"]);
        self.raw(
            &seed,
            &["commit", "--quiet", "-m", &format!("Change {file}")],
        );
        self.raw(&seed, &["push", "--quiet", "origin", "main"]);
        self.raw(&seed, &["rev-parse", "HEAD"]).parse().unwrap()
    }

    /// A hook at the origin. The engine's git runs no hooks of its own
    /// repository; what the remote does on its side is the remote's business.
    fn origin_hook(&self, name: &str, script: &str) {
        let hook = self.origin().join("hooks").join(name);
        fs::create_dir_all(hook.parent().unwrap()).unwrap();
        fs::write(&hook, script).unwrap();
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// The refs a merge in progress leaves in the engine's repository.
    fn pins(&self) -> String {
        self.raw(
            &self.repo(),
            &["for-each-ref", "--format=%(refname)", "refs/treadmill"],
        )
    }

    /// The commits on the origin's `main` after `since`, newest first.
    fn landed_since(&self, since: &Oid) -> Vec<String> {
        self.raw(
            &self.origin(),
            &["rev-list", &format!("{since}..refs/heads/main")],
        )
        .lines()
        .map(ToOwned::to_owned)
        .collect()
    }

    fn open(&self, head: &str, draft: bool) -> Change {
        self.forge.open_change(&spec(head, draft)).unwrap()
    }

    fn find(&self, head: &str) -> Change {
        self.forge
            .find_change(head)
            .unwrap()
            .expect("the change exists")
    }
}

fn spec(head: &str, draft: bool) -> ChangeSpec {
    ChangeSpec {
        head: head.to_owned(),
        base: "main".to_owned(),
        title: "[treadmill #1] Add a file".to_owned(),
        body: "What was planned and what was found.\n".to_owned(),
        draft,
    }
}

fn request(expected_head: &Oid) -> MergeRequest {
    MergeRequest {
        expected_head: expected_head.clone(),
        message: "[treadmill #1] Add a file\n\nTreadmill-Iteration: 1\n".to_owned(),
    }
}

fn id(head: &str) -> ChangeId {
    ChangeId::new(head)
}

fn merged_commit(result: &MergeResult) -> Oid {
    match result {
        MergeResult::Merged {
            commit: Some(commit),
        } => commit.clone(),
        other => panic!("not merged with a known commit: {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// Opening and finding.
// ---------------------------------------------------------------------------

#[test]
fn a_change_is_opened_once_and_found_by_its_head_branch() {
    let fixture = Fixture::new();
    assert_eq!(fixture.forge.find_change(HEAD).unwrap(), None);

    let head = fixture.work(HEAD, "a.txt");
    let change = fixture.open(HEAD, true);
    assert_eq!(change.head, HEAD);
    assert_eq!(change.base, "main");
    assert_eq!(change.title, "[treadmill #1] Add a file");
    assert!(change.draft);
    assert_eq!(change.state, ChangeState::Open);
    assert_eq!(change.head_commit, Some(head));
    assert!(!change.held);
    assert_eq!(change.url, None);

    // Finding it gives the same answer, and so does opening it again, even
    // with other words: the change that is there is kept as it is.
    assert_eq!(fixture.find(HEAD), change);
    let mut other = spec(HEAD, false);
    other.title = "Another title".to_owned();
    assert_eq!(fixture.forge.open_change(&other).unwrap(), change);
    assert_eq!(fs::read_dir(fixture.records()).unwrap().count(), 1);

    // Another branch is another change.
    assert_eq!(
        fixture
            .forge
            .find_change("treadmill/i000002-second")
            .unwrap(),
        None
    );
    fixture.work("treadmill/i000002-second", "b.txt");
    let second = fixture.open("treadmill/i000002-second", false);
    assert_ne!(second.id, change.id);
    assert_eq!(fixture.find(HEAD), change);
}

#[test]
fn a_change_needs_both_branches_and_something_to_merge() {
    let fixture = Fixture::new();

    // The head branch was never pushed.
    let error = fixture.forge.open_change(&spec(HEAD, false)).unwrap_err();
    assert!(
        matches!(&error, ForgeError::NoSuchBranch { branch } if branch == HEAD),
        "{error}"
    );

    fixture.work(HEAD, "a.txt");
    let mut nowhere = spec(HEAD, false);
    nowhere.base = "release".to_owned();
    let error = fixture.forge.open_change(&nowhere).unwrap_err();
    assert!(
        matches!(&error, ForgeError::NoSuchBranch { branch } if branch == "release"),
        "{error}"
    );

    // A branch that has nothing of its own.
    fixture.raw(
        &fixture.seed(),
        &[
            "push",
            "--quiet",
            "origin",
            "main:refs/heads/treadmill/i000003-empty",
        ],
    );
    let error = fixture
        .forge
        .open_change(&spec("treadmill/i000003-empty", false))
        .unwrap_err();
    assert!(
        matches!(error, ForgeError::NothingToMerge { .. }),
        "{error}"
    );

    // Requests that make no sense anywhere.
    let mut itself = spec("main", false);
    itself.base = "main".to_owned();
    for bad in [
        itself,
        ChangeSpec {
            title: "  ".to_owned(),
            ..spec(HEAD, false)
        },
        ChangeSpec {
            title: "two\nlines".to_owned(),
            ..spec(HEAD, false)
        },
    ] {
        let error = fixture.forge.open_change(&bad).unwrap_err();
        assert!(matches!(error, ForgeError::InvalidRequest(_)), "{error}");
    }
    for bad in ["-x", "a..b", "../../outside", "a b"] {
        let error = fixture.forge.open_change(&spec(bad, false)).unwrap_err();
        assert!(matches!(error, ForgeError::InvalidName(_)), "{error}");
        let error = fixture.forge.find_change(bad).unwrap_err();
        assert!(matches!(error, ForgeError::InvalidName(_)), "{error}");
    }

    // None of this left a record behind.
    assert!(!fixture.records().exists());
}

// ---------------------------------------------------------------------------
// Merging.
// ---------------------------------------------------------------------------

#[test]
fn a_merge_puts_the_tested_tree_on_the_base_as_one_commit() {
    let fixture = Fixture::new();
    let repo = fixture.repo();
    let base = fixture.base();
    fixture.work(HEAD, "a.txt");
    let head = fixture.work(HEAD, "b.txt");
    fixture.open(HEAD, false);

    let result = fixture.forge.merge(&id(HEAD), &request(&head)).unwrap();
    let commit = merged_commit(&result);

    // One commit on top of the old base, with the content of the head.
    assert_eq!(fixture.base(), commit);
    assert_eq!(fixture.landed_since(&base), [commit.to_string()]);
    assert_eq!(
        fixture.raw(
            &fixture.origin(),
            &["log", "-1", "--format=%P", commit.as_str()]
        ),
        base.as_str()
    );
    fixture.git.fetch_branch(&repo, "origin", "main").unwrap();
    assert_eq!(
        fixture.git.tree_of(&repo, &commit).unwrap(),
        fixture.git.tree_of(&repo, &head).unwrap()
    );
    assert_eq!(
        fixture.raw(
            &fixture.origin(),
            &["log", "-1", "--format=%B", commit.as_str()]
        ),
        "[treadmill #1] Add a file\n\nTreadmill-Iteration: 1"
    );

    // The change says so, and nothing is left pinned.
    assert_eq!(
        fixture.find(HEAD).state,
        ChangeState::Merged {
            commit: Some(commit)
        }
    );
    assert_eq!(fixture.pins(), "");
    // The head branch is still there: removing it is the engine's step.
    assert_eq!(fixture.origin_branch(HEAD), Some(head));
}

#[test]
fn a_merge_asked_twice_happens_once() {
    let fixture = Fixture::new();
    let base = fixture.base();
    let head = fixture.work(HEAD, "a.txt");
    fixture.open(HEAD, false);

    let first = fixture.forge.merge(&id(HEAD), &request(&head)).unwrap();
    let second = fixture.forge.merge(&id(HEAD), &request(&head)).unwrap();
    assert_eq!(first, second);
    assert_eq!(fixture.landed_since(&base).len(), 1);

    // Also after the engine removed the head branch, and whatever commit the
    // caller expects by now.
    fixture
        .git
        .delete_remote_branch(&fixture.repo(), "origin", HEAD)
        .unwrap();
    let third = fixture.forge.merge(&id(HEAD), &request(&base)).unwrap();
    assert_eq!(first, third);
    assert_eq!(fixture.landed_since(&base).len(), 1);
    assert_eq!(fixture.find(HEAD).head_commit, None);
}

#[test]
fn a_draft_is_not_merged_until_it_is_made_ready() {
    let fixture = Fixture::new();
    let base = fixture.base();
    let head = fixture.work(HEAD, "a.txt");
    fixture.open(HEAD, true);

    let result = fixture.forge.merge(&id(HEAD), &request(&head)).unwrap();
    assert!(
        matches!(&result, MergeResult::NotMergeable { reason } if reason.contains("draft")),
        "{result:?}"
    );
    assert_eq!(fixture.base(), base);

    fixture.forge.set_draft(&id(HEAD), false).unwrap();
    fixture.forge.set_draft(&id(HEAD), false).unwrap();
    assert!(!fixture.find(HEAD).draft);
    // And back, as a person changing their mind would.
    fixture.forge.set_draft(&id(HEAD), true).unwrap();
    assert!(fixture.find(HEAD).draft);
    fixture.forge.set_draft(&id(HEAD), false).unwrap();

    let result = fixture.forge.merge(&id(HEAD), &request(&head)).unwrap();
    assert_eq!(fixture.base(), merged_commit(&result));
}

#[test]
fn a_head_that_moved_is_not_merged() {
    let fixture = Fixture::new();
    let base = fixture.base();
    let tested = fixture.work(HEAD, "a.txt");
    fixture.open(HEAD, false);

    // Somebody pushes to the branch after the gates ran.
    let seed = fixture.seed();
    fixture.raw(&seed, &["fetch", "--quiet", "origin", HEAD]);
    fixture.raw(
        &seed,
        &["checkout", "--quiet", "-b", "theirs", "FETCH_HEAD"],
    );
    fs::write(seed.join("untested.txt"), "untested\n").unwrap();
    fixture.raw(&seed, &["add", "--all"]);
    fixture.raw(&seed, &["commit", "--quiet", "-m", "Untested"]);
    fixture.raw(
        &seed,
        &["push", "--quiet", "origin", &format!("theirs:{HEAD}")],
    );
    let moved: Oid = fixture.raw(&seed, &["rev-parse", "HEAD"]).parse().unwrap();

    assert_eq!(fixture.find(HEAD).head_commit, Some(moved.clone()));
    let result = fixture.forge.merge(&id(HEAD), &request(&tested)).unwrap();
    assert_eq!(
        result,
        MergeResult::HeadMoved {
            actual: Some(moved.clone())
        }
    );
    assert_eq!(fixture.base(), base);
    assert_eq!(fixture.find(HEAD).state, ChangeState::Open);
    assert_eq!(fixture.pins(), "");

    // Once the new head is the one that was tested, it is merged.
    let result = fixture.forge.merge(&id(HEAD), &request(&moved)).unwrap();
    assert_eq!(fixture.base(), merged_commit(&result));
}

#[test]
fn a_change_behind_its_base_is_merged_after_it_caught_up() {
    let fixture = Fixture::new();
    let repo = fixture.repo();
    let head = fixture.work(HEAD, "a.txt");
    fixture.open(HEAD, false);
    let theirs = fixture.others_push("theirs.txt");

    let result = fixture.forge.merge(&id(HEAD), &request(&head)).unwrap();
    assert_eq!(
        result,
        MergeResult::Behind {
            base: theirs.clone()
        }
    );
    assert_eq!(fixture.base(), theirs);
    assert_eq!(fixture.find(HEAD).state, ChangeState::Open);
    assert_eq!(fixture.pins(), "");

    // The engine's part: take the base into the branch, test, push.
    let tree = fixture.tree(HEAD);
    fixture
        .git
        .merge_into_worktree(&tree, &theirs, "Merge main\n")
        .unwrap();
    fixture.git.push_branch(&repo, "origin", HEAD).unwrap();
    let synced = fixture.git.head(&tree).unwrap();

    let result = fixture.forge.merge(&id(HEAD), &request(&synced)).unwrap();
    let commit = merged_commit(&result);
    assert_eq!(fixture.landed_since(&theirs), [commit.to_string()]);
    // Both sides are in the result.
    let files = fixture.raw(
        &fixture.origin(),
        &["ls-tree", "--name-only", "refs/heads/main"],
    );
    assert_eq!(files, "README.md\na.txt\ntheirs.txt");
}

#[test]
fn ten_changes_in_a_row_make_ten_commits_and_leave_nothing_behind() {
    let fixture = Fixture::new();
    let repo = fixture.repo();
    let start = fixture.base();
    for number in 1..=10 {
        let branch = format!("treadmill/i{number:06}-step");
        let head = fixture.work(&branch, &format!("file-{number}.txt"));
        fixture.open(&branch, true);
        fixture.forge.set_draft(&id(&branch), false).unwrap();
        let result = fixture.forge.merge(&id(&branch), &request(&head)).unwrap();
        assert_eq!(fixture.base(), merged_commit(&result));

        // What the engine does when an iteration is over.
        fixture
            .git
            .remove_worktree(&repo, &fixture.tree(&branch))
            .unwrap();
        fixture
            .git
            .delete_remote_branch(&repo, "origin", &branch)
            .unwrap();
        fixture.git.delete_branch(&repo, &branch).unwrap();
    }

    assert_eq!(fixture.landed_since(&start).len(), 10);
    // A straight line: every commit has one parent.
    let parents = fixture.raw(
        &fixture.origin(),
        &[
            "rev-list",
            "--min-parents=2",
            &format!("{start}..refs/heads/main"),
        ],
    );
    assert_eq!(parents, "");
    assert_eq!(fixture.pins(), "");
    assert_eq!(
        fixture.raw(&fixture.origin(), &["for-each-ref", "--format=%(refname)"]),
        "refs/heads/main"
    );
    assert_eq!(fs::read_dir(fixture.records()).unwrap().count(), 10);
}

// ---------------------------------------------------------------------------
// Interrupted merges. The states are made by hand with the same operations
// the forge uses, stopped where a crash would stop them.
// ---------------------------------------------------------------------------

#[test]
fn a_merge_interrupted_before_its_push_is_done_from_the_start() {
    let fixture = Fixture::new();
    let repo = fixture.repo();
    let base = fixture.base();
    let head = fixture.work(HEAD, "a.txt");
    fixture.open(HEAD, false);

    // Died after pinning the commit and before pushing it.
    fixture.git.fetch_branch(&repo, "origin", "main").unwrap();
    let unused = fixture
        .git
        .squash(&repo, &base, &head, "Earlier try\n")
        .unwrap();
    fixture.git.pin(&repo, PIN, &unused).unwrap();

    // Nothing reached the base, so the change is open.
    assert_eq!(fixture.find(HEAD).state, ChangeState::Open);
    assert_eq!(fixture.base(), base);

    let result = fixture.forge.merge(&id(HEAD), &request(&head)).unwrap();
    let commit = merged_commit(&result);
    assert_eq!(fixture.landed_since(&base), [commit.to_string()]);
    assert_eq!(fixture.pins(), "");
}

#[test]
fn a_merge_interrupted_after_its_push_is_only_written_down() {
    let fixture = Fixture::new();
    let repo = fixture.repo();
    let base = fixture.base();
    let head = fixture.work(HEAD, "a.txt");
    fixture.open(HEAD, false);

    // Died after the push and before writing the record.
    fixture.git.fetch_branch(&repo, "origin", "main").unwrap();
    let pushed = fixture
        .git
        .squash(&repo, &base, &head, "Earlier try\n")
        .unwrap();
    fixture.git.pin(&repo, PIN, &pushed).unwrap();
    fixture
        .git
        .advance_remote_branch(&repo, "origin", "main", &pushed)
        .unwrap();
    let record =
        fs::read_to_string(fixture.records().join("treadmill~i000001-first.json")).unwrap();
    assert!(record.contains(r#""state": "open""#), "{record}");

    // The merge is asked for again. It finds its own work and adds nothing.
    let result = fixture.forge.merge(&id(HEAD), &request(&head)).unwrap();
    assert_eq!(merged_commit(&result), pushed);
    assert_eq!(fixture.landed_since(&base), [pushed.to_string()]);
    assert_eq!(
        fixture.find(HEAD).state,
        ChangeState::Merged {
            commit: Some(pushed.clone())
        }
    );
    assert_eq!(fixture.pins(), "");

    // Died after writing the record and before dropping the pin: the next
    // look drops it.
    fixture.git.pin(&repo, PIN, &pushed).unwrap();
    assert_eq!(
        fixture.find(HEAD).state,
        ChangeState::Merged {
            commit: Some(pushed)
        }
    );
    assert_eq!(fixture.pins(), "");
}

#[test]
fn a_look_alone_completes_a_merge_whose_push_arrived() {
    let fixture = Fixture::new();
    let repo = fixture.repo();
    let base = fixture.base();
    let head = fixture.work(HEAD, "a.txt");
    fixture.open(HEAD, false);

    fixture.git.fetch_branch(&repo, "origin", "main").unwrap();
    let pushed = fixture
        .git
        .squash(&repo, &base, &head, "Earlier try\n")
        .unwrap();
    fixture.git.pin(&repo, PIN, &pushed).unwrap();
    fixture
        .git
        .advance_remote_branch(&repo, "origin", "main", &pushed)
        .unwrap();
    // Others have built on it since.
    let later = fixture.others_push("later.txt");

    // The engine's probe, before it decides whether to merge at all.
    assert_eq!(
        fixture.find(HEAD).state,
        ChangeState::Merged {
            commit: Some(pushed)
        }
    );
    assert_eq!(fixture.base(), later);
    assert_eq!(fixture.pins(), "");
}

#[test]
fn a_base_that_moves_during_the_merge_is_reported_as_behind() {
    let fixture = Fixture::new();
    let head = fixture.work(HEAD, "a.txt");
    fixture.open(HEAD, false);

    // Somebody else's commit is at the origin on a side branch, and reaches
    // `main` after the forge has looked and before the origin moves the
    // branch: the narrowest window there is.
    let seed = fixture.seed();
    fs::write(seed.join("theirs.txt"), "theirs\n").unwrap();
    fixture.raw(&seed, &["add", "--all"]);
    fixture.raw(&seed, &["commit", "--quiet", "-m", "Theirs"]);
    fixture.raw(&seed, &["push", "--quiet", "origin", "main:side"]);
    let theirs: Oid = fixture.raw(&seed, &["rev-parse", "HEAD"]).parse().unwrap();
    fixture.origin_hook(
        "update",
        "#!/bin/sh\nexec git update-ref refs/heads/main refs/heads/side\n",
    );

    let result = fixture.forge.merge(&id(HEAD), &request(&head)).unwrap();
    assert_eq!(
        result,
        MergeResult::Behind {
            base: theirs.clone()
        }
    );
    // Their commit stands, ours did not land, and the change is as it was.
    assert_eq!(fixture.base(), theirs);
    assert_eq!(fixture.find(HEAD).state, ChangeState::Open);
    assert_eq!(fixture.pins(), "");
}

#[test]
fn a_push_that_fails_leaves_the_change_open_and_can_be_tried_again() {
    let fixture = Fixture::new();
    let base = fixture.base();
    let head = fixture.work(HEAD, "a.txt");
    fixture.open(HEAD, false);

    fixture.origin_hook(
        "pre-receive",
        "#!/bin/sh\necho 'closed for maintenance' >&2\nexit 1\n",
    );
    let error = fixture.forge.merge(&id(HEAD), &request(&head)).unwrap_err();
    assert!(
        error.to_string().contains("closed for maintenance"),
        "{error}"
    );
    assert!(!error.is_interruption());
    assert_eq!(fixture.base(), base);
    assert_eq!(fixture.find(HEAD).state, ChangeState::Open);

    fs::remove_file(fixture.origin().join("hooks/pre-receive")).unwrap();
    let result = fixture.forge.merge(&id(HEAD), &request(&head)).unwrap();
    let commit = merged_commit(&result);
    assert_eq!(fixture.landed_since(&base), [commit.to_string()]);
    assert_eq!(fixture.pins(), "");
}

#[test]
fn a_remote_with_the_base_checked_out_takes_the_merge_only_when_set_up_for_it() {
    // The remote is somebody's ordinary clone with `main` checked out,
    // which is what a first try on one's own machine looks like.
    let fixture = Fixture::new();
    let project = fixture.seed();
    let repo = fixture.dir.path().join("repo-of-project");
    let forge = LocalForge::new(
        Arc::clone(&fixture.git),
        &repo,
        "origin",
        fixture.dir.path().join("forge-of-project"),
    );
    let git = &fixture.git;
    git.ensure_repository(&repo, "origin", project.to_str().unwrap())
        .unwrap();
    let base = git.fetch_branch(&repo, "origin", "main").unwrap().unwrap();
    let tree = fixture.dir.path().join("worktrees/project");
    git.ensure_worktree(&repo, &tree, HEAD, &base).unwrap();
    fs::write(tree.join("a.txt"), "a\n").unwrap();
    let head = git.commit_all(&tree, "Add a\n").unwrap().commit;
    git.push_branch(&repo, "origin", HEAD).unwrap();
    forge.open_change(&spec(HEAD, false)).unwrap();

    // Git does not move a branch under somebody's working tree. The error
    // carries git's own explanation, which names the setting.
    let error = forge.merge(&id(HEAD), &request(&head)).unwrap_err();
    assert!(error.to_string().contains("denyCurrentBranch"), "{error}");
    assert_eq!(fixture.raw(&project, &["rev-parse", "main"]), base.as_str());
    assert_eq!(
        forge.find_change(HEAD).unwrap().unwrap().state,
        ChangeState::Open
    );

    // With the setting, the push moves the branch and the files with it.
    fixture.raw(
        &project,
        &["config", "receive.denyCurrentBranch", "updateInstead"],
    );
    let result = forge.merge(&id(HEAD), &request(&head)).unwrap();
    let commit = merged_commit(&result);
    assert_eq!(
        fixture.raw(&project, &["rev-parse", "main"]),
        commit.as_str()
    );
    assert_eq!(fs::read_to_string(project.join("a.txt")).unwrap(), "a\n");
    assert_eq!(fixture.raw(&project, &["status", "--porcelain"]), "");
}

// ---------------------------------------------------------------------------
// What a person does with plain git.
// ---------------------------------------------------------------------------

#[test]
fn a_person_who_merges_by_hand_is_noticed() {
    let fixture = Fixture::new();
    let head = fixture.work(HEAD, "a.txt");
    fixture.open(HEAD, false);

    let seed = fixture.seed();
    fixture.raw(&seed, &["fetch", "--quiet", "origin", HEAD]);
    fixture.raw(
        &seed,
        &["merge", "--quiet", "--no-ff", "-m", "By hand", "FETCH_HEAD"],
    );
    fixture.raw(&seed, &["push", "--quiet", "origin", "main"]);
    let by_hand = fixture.base();

    // The forge did not make the commit, so it names none.
    assert_eq!(
        fixture.find(HEAD).state,
        ChangeState::Merged { commit: None }
    );
    let result = fixture.forge.merge(&id(HEAD), &request(&head)).unwrap();
    assert_eq!(result, MergeResult::Merged { commit: None });
    assert_eq!(fixture.base(), by_hand);

    let error = fixture.forge.close(&id(HEAD), "too late").unwrap_err();
    assert!(
        matches!(
            error,
            ForgeError::NotOpen {
                state: "merged",
                ..
            }
        ),
        "{error}"
    );
}

/// Somebody takes the content of the head branch into `main` as one commit
/// and pushes it.
fn squash_by_hand(fixture: &Fixture) {
    let seed = fixture.seed();
    fixture.raw(&seed, &["pull", "--quiet", "--ff-only", "origin", "main"]);
    fixture.raw(&seed, &["fetch", "--quiet", "origin", HEAD]);
    fixture.raw(&seed, &["merge", "--quiet", "--squash", "FETCH_HEAD"]);
    fixture.raw(&seed, &["commit", "--quiet", "-m", "All in one"]);
    fixture.raw(&seed, &["push", "--quiet", "origin", "main"]);
}

#[test]
fn a_person_who_squashes_a_change_left_to_them_is_noticed() {
    let fixture = Fixture::new();
    fixture.work(HEAD, "a.txt");
    fixture.work(HEAD, "b.txt");
    fixture.open(HEAD, false);
    fixture.forge.flag(&id(HEAD)).unwrap();

    // Work of others is not the change, also when the base has moved.
    fixture.others_push("theirs.txt");
    assert_eq!(fixture.find(HEAD).state, ChangeState::Open);

    squash_by_hand(&fixture);
    // What comes on top does not hide it.
    fixture.others_push("a.txt");
    assert_eq!(
        fixture.find(HEAD).state,
        ChangeState::Merged { commit: None }
    );
}

#[test]
fn a_squash_is_noticed_when_the_branch_was_deleted_after_it() {
    let fixture = Fixture::new();
    fixture.work(HEAD, "a.txt");
    fixture.open(HEAD, false);
    fixture.forge.flag(&id(HEAD)).unwrap();
    squash_by_hand(&fixture);
    let seed = fixture.seed();
    fixture.raw(&seed, &["push", "--quiet", "origin", &format!(":{HEAD}")]);

    let change = fixture.find(HEAD);
    assert_eq!(change.state, ChangeState::Merged { commit: None });
    assert_eq!(change.head_commit, None);
}

#[test]
fn a_squash_of_what_a_person_pushed_to_the_branch_is_noticed() {
    let fixture = Fixture::new();
    fixture.work(HEAD, "a.txt");
    fixture.open(HEAD, false);
    fixture.forge.flag(&id(HEAD)).unwrap();

    let seed = fixture.seed();
    fixture.raw(&seed, &["fetch", "--quiet", "origin", HEAD]);
    fixture.raw(&seed, &["checkout", "--quiet", "-b", "mine", "FETCH_HEAD"]);
    fs::write(seed.join("mine.txt"), "one more\n").unwrap();
    fixture.raw(&seed, &["add", "--all"]);
    fixture.raw(&seed, &["commit", "--quiet", "-m", "One more"]);
    fixture.raw(
        &seed,
        &["push", "--quiet", "origin", &format!("mine:{HEAD}")],
    );
    fixture.raw(&seed, &["checkout", "--quiet", "main"]);
    squash_by_hand(&fixture);

    assert_eq!(
        fixture.find(HEAD).state,
        ChangeState::Merged { commit: None }
    );
}

#[test]
fn half_of_a_change_and_equal_work_of_others_are_not_a_merge() {
    // One of its two files is in the base branch: the change is open.
    let fixture = Fixture::new();
    fixture.work(HEAD, "a.txt");
    let first = fixture.git.head(&fixture.tree(HEAD)).unwrap();
    fixture.work(HEAD, "b.txt");
    fixture.open(HEAD, false);
    fixture.forge.flag(&id(HEAD)).unwrap();
    let seed = fixture.seed();
    fixture.raw(&seed, &["fetch", "--quiet", "origin", HEAD]);
    fixture.raw(&seed, &["cherry-pick", first.as_str()]);
    fs::write(seed.join("c.txt"), "theirs\n").unwrap();
    fixture.raw(&seed, &["add", "--all"]);
    fixture.raw(&seed, &["commit", "--quiet", "--amend", "-m", "Half"]);
    fixture.raw(&seed, &["push", "--quiet", "origin", "main"]);
    assert_eq!(fixture.find(HEAD).state, ChangeState::Open);

    // Nobody was asked about this one, so the same content came from
    // somewhere else, and the engine finds that out by itself.
    let fixture = Fixture::new();
    fixture.work(HEAD, "a.txt");
    fixture.open(HEAD, false);
    squash_by_hand(&fixture);
    assert_eq!(fixture.find(HEAD).state, ChangeState::Open);
}

#[test]
fn a_branch_that_was_merged_and_deleted_shows_as_merged() {
    let fixture = Fixture::new();
    fixture.work(HEAD, "a.txt");
    fixture.open(HEAD, false);
    let seed = fixture.seed();
    fixture.raw(&seed, &["fetch", "--quiet", "origin", HEAD]);
    fixture.raw(
        &seed,
        &["merge", "--quiet", "--no-ff", "-m", "By hand", "FETCH_HEAD"],
    );
    fixture.raw(&seed, &["push", "--quiet", "origin", "main"]);
    fixture.raw(&seed, &["push", "--quiet", "origin", &format!(":{HEAD}")]);
    assert_eq!(
        fixture.find(HEAD).state,
        ChangeState::Merged { commit: None }
    );
}

#[test]
fn a_deleted_head_branch_closes_the_change() {
    let fixture = Fixture::new();
    let base = fixture.base();
    let head = fixture.work(HEAD, "a.txt");
    fixture.open(HEAD, false);

    fixture.raw(
        &fixture.seed(),
        &["push", "--quiet", "origin", &format!(":{HEAD}")],
    );

    let change = fixture.find(HEAD);
    assert!(
        matches!(&change.state, ChangeState::Closed { reason: Some(reason) } if reason.contains("gone")),
        "{:?}",
        change.state
    );
    assert_eq!(change.head_commit, None);
    let result = fixture.forge.merge(&id(HEAD), &request(&head)).unwrap();
    assert!(
        matches!(result, MergeResult::NotMergeable { .. }),
        "{result:?}"
    );
    assert_eq!(fixture.base(), base);
}

#[test]
fn a_head_branch_set_back_to_the_base_closes_the_change_instead_of_merging_it() {
    let fixture = Fixture::new();
    let base = fixture.base();
    fixture.work(HEAD, "a.txt");
    fixture.open(HEAD, false);

    // The work is thrown away: the branch points at the base again. The base
    // now "contains" the branch, and nothing of the change is in it.
    fixture.raw(
        &fixture.seed(),
        &[
            "push",
            "--quiet",
            "--force",
            "origin",
            &format!("main:refs/heads/{HEAD}"),
        ],
    );

    let change = fixture.find(HEAD);
    assert!(
        matches!(&change.state, ChangeState::Closed { reason: Some(reason) } if reason.contains("no longer")),
        "{:?}",
        change.state
    );
    assert_eq!(fixture.base(), base);
}

#[test]
fn a_held_change_says_so_until_it_is_let_go() {
    let fixture = Fixture::new();
    fixture.work(HEAD, "a.txt");
    fixture.open(HEAD, false);

    fixture.forge.set_hold(&id(HEAD), true).unwrap();
    fixture.forge.set_hold(&id(HEAD), true).unwrap();
    assert!(fixture.find(HEAD).held);
    // Holding is not a state of the change: it stays open.
    assert_eq!(fixture.find(HEAD).state, ChangeState::Open);

    fixture.forge.set_hold(&id(HEAD), false).unwrap();
    fixture.forge.set_hold(&id(HEAD), false).unwrap();
    assert!(!fixture.find(HEAD).held);

    let error = fixture
        .forge
        .set_hold(&id("treadmill/i000009-typo"), true)
        .unwrap_err();
    assert!(matches!(error, ForgeError::NoSuchChange(_)), "{error}");
}

// ---------------------------------------------------------------------------
// Comments, closing, records.
// ---------------------------------------------------------------------------

#[test]
fn a_comment_is_replaced_by_its_marker_not_added_again() {
    let fixture = Fixture::new();
    fixture.work(HEAD, "a.txt");
    fixture.open(HEAD, false);
    let change = id(HEAD);

    assert_eq!(fixture.forge.comment(&change, "report").unwrap(), None);
    fixture
        .forge
        .upsert_comment(&change, "report", "gates: running")
        .unwrap();
    fixture
        .forge
        .upsert_comment(&change, "report", "gates: running")
        .unwrap();
    fixture
        .forge
        .upsert_comment(&change, "report", "gates: 4 of 4 passed\n")
        .unwrap();
    fixture
        .forge
        .upsert_comment(&change, "policy", "merge: allowed")
        .unwrap();
    assert_eq!(
        fixture.forge.comment(&change, "report").unwrap().as_deref(),
        Some("gates: 4 of 4 passed\n")
    );
    assert_eq!(
        fixture.forge.comment(&change, "policy").unwrap().as_deref(),
        Some("merge: allowed")
    );
    let record =
        fs::read_to_string(fixture.records().join("treadmill~i000001-first.json")).unwrap();
    assert_eq!(record.matches("gates:").count(), 1, "{record}");

    // A change that has ended can still be commented on.
    fixture.forge.close(&change, "not good enough").unwrap();
    fixture
        .forge
        .upsert_comment(&change, "report", "closed")
        .unwrap();
    assert_eq!(
        fixture.forge.comment(&change, "report").unwrap().as_deref(),
        Some("closed")
    );

    for bad in ["", "two\nlines", &"m".repeat(201)] {
        let error = fixture.forge.upsert_comment(&change, bad, "x").unwrap_err();
        assert!(matches!(error, ForgeError::InvalidName(_)), "{error}");
    }
}

#[test]
fn closing_ends_the_change_and_not_the_branch() {
    let fixture = Fixture::new();
    let base = fixture.base();
    let head = fixture.work(HEAD, "a.txt");
    fixture.open(HEAD, false);
    let change = id(HEAD);

    fixture
        .forge
        .close(&change, "the gates did not pass")
        .unwrap();
    // Closing again is fine and keeps the first reason.
    fixture.forge.close(&change, "another reason").unwrap();
    assert_eq!(
        fixture.find(HEAD).state,
        ChangeState::Closed {
            reason: Some("the gates did not pass".to_owned())
        }
    );

    let result = fixture.forge.merge(&change, &request(&head)).unwrap();
    assert!(
        matches!(&result, MergeResult::NotMergeable { reason } if reason.contains("closed")),
        "{result:?}"
    );
    let error = fixture.forge.set_draft(&change, true).unwrap_err();
    assert!(
        matches!(
            error,
            ForgeError::NotOpen {
                state: "closed",
                ..
            }
        ),
        "{error}"
    );
    assert_eq!(fixture.base(), base);
    // The branch is not the forge's to remove.
    assert_eq!(fixture.origin_branch(HEAD), Some(head.clone()));

    // The same branch can be proposed anew, and that change starts clean.
    fixture
        .forge
        .upsert_comment(&change, "report", "old")
        .unwrap();
    let again = fixture.open(HEAD, false);
    assert_eq!(again.state, ChangeState::Open);
    assert_eq!(fixture.forge.comment(&change, "report").unwrap(), None);
    let result = fixture.forge.merge(&change, &request(&head)).unwrap();
    assert_eq!(fixture.base(), merged_commit(&result));

    // A merged change cannot be made a draft either.
    let error = fixture.forge.set_draft(&change, true).unwrap_err();
    assert!(
        matches!(
            error,
            ForgeError::NotOpen {
                state: "merged",
                ..
            }
        ),
        "{error}"
    );
}

#[test]
fn records_outlive_the_process_that_wrote_them() {
    let fixture = Fixture::new();
    let head = fixture.work(HEAD, "a.txt");
    let opened = fixture.open(HEAD, true);
    fixture
        .forge
        .upsert_comment(&id(HEAD), "report", "kept")
        .unwrap();
    fixture.forge.set_hold(&id(HEAD), true).unwrap();

    // Another engine process, later.
    let later = LocalForge::new(
        Arc::clone(&fixture.git),
        fixture.repo(),
        "origin",
        fixture.dir.path().join("forge"),
    );
    let found = later.find_change(HEAD).unwrap().unwrap();
    assert_eq!(
        found,
        Change {
            held: true,
            ..opened
        }
    );
    assert_eq!(found.head_commit, Some(head));
    assert_eq!(
        later.comment(&id(HEAD), "report").unwrap().as_deref(),
        Some("kept")
    );
}

#[test]
fn a_damaged_record_is_an_error_and_not_a_missing_change() {
    let fixture = Fixture::new();
    let head = fixture.work(HEAD, "a.txt");
    fixture.open(HEAD, false);
    let path = fixture.records().join("treadmill~i000001-first.json");
    let good = fs::read_to_string(&path).unwrap();

    let other_branch = good.replace(HEAD, "treadmill/i000002-other");
    let future = good.replace(r#""version": 1"#, r#""version": 2"#);
    let bad_commit = good.replacen(r#""opened_base": ""#, r#""opened_base": "zz"#, 1);
    let bad_base = good.replace(r#""base": "main""#, r#""base": "--upload-pack=x""#);
    for damaged in [
        "",
        "{",
        "[]",
        &good[..good.len() / 2],
        &other_branch,
        &future,
        &bad_commit,
        &bad_base,
    ] {
        fs::write(&path, damaged).unwrap();
        let error = fixture.forge.find_change(HEAD).unwrap_err();
        assert!(
            matches!(error, ForgeError::Corrupt { .. }),
            "{damaged:?}: {error}"
        );
        // Opening does not paper over it with a fresh record, and a merge
        // does not go ahead without one.
        let error = fixture.forge.open_change(&spec(HEAD, false)).unwrap_err();
        assert!(
            matches!(error, ForgeError::Corrupt { .. }),
            "{damaged:?}: {error}"
        );
        let error = fixture.forge.merge(&id(HEAD), &request(&head)).unwrap_err();
        assert!(
            matches!(error, ForgeError::Corrupt { .. }),
            "{damaged:?}: {error}"
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), damaged);
    }

    fs::write(&path, &good).unwrap();
    assert_eq!(fixture.find(HEAD).state, ChangeState::Open);
}

#[test]
fn an_unknown_change_is_refused_by_every_operation() {
    let fixture = Fixture::new();
    let head = fixture.work(HEAD, "a.txt");
    let nobody = id("treadmill/i000404-nobody");

    let results = [
        fixture.forge.set_draft(&nobody, false).map(|()| "draft"),
        fixture.forge.checks(&nobody).map(|_| "checks"),
        fixture
            .forge
            .merge(&nobody, &request(&head))
            .map(|_| "merge"),
        fixture.forge.close(&nobody, "why").map(|()| "close"),
        fixture
            .forge
            .upsert_comment(&nobody, "report", "x")
            .map(|()| "comment"),
        fixture
            .forge
            .comment(&nobody, "report")
            .map(|_| "read comment"),
    ];
    for result in results {
        let error = result.unwrap_err();
        assert!(matches!(error, ForgeError::NoSuchChange(_)), "{error}");
    }

    // An empty message is refused before anything is looked up or touched.
    fixture.open(HEAD, false);
    let mut silent = request(&head);
    silent.message = " \n".to_owned();
    let error = fixture.forge.merge(&id(HEAD), &silent).unwrap_err();
    assert!(matches!(error, ForgeError::InvalidRequest(_)), "{error}");
    assert_eq!(fixture.find(HEAD).state, ChangeState::Open);
}

#[test]
fn this_forge_has_no_checks_and_no_stop_signal() {
    let fixture = Fixture::new();
    fixture.work(HEAD, "a.txt");
    fixture.open(HEAD, false);

    assert_eq!(fixture.forge.kind(), "local");
    assert_eq!(
        fixture.forge.checks(&id(HEAD)).unwrap().state(),
        CheckState::None
    );
    assert_eq!(
        fixture.forge.control_signals().unwrap(),
        ControlSignals::default()
    );
    // There is no place to answer a signal at either, and no error in
    // being asked to.
    fixture
        .forge
        .note_control("treadmill:control:demo", "resting")
        .unwrap();
    // The engine holds a forge without knowing which one it is.
    let forge: &dyn Forge = &fixture.forge;
    assert_eq!(
        forge.find_change(HEAD).unwrap().unwrap().state,
        ChangeState::Open
    );
}

#[test]
fn a_change_left_to_a_person_is_marked_in_its_record() {
    let fixture = Fixture::new();
    fixture.work(HEAD, "a.txt");
    fixture.open(HEAD, false);
    assert!(!fixture.find(HEAD).flagged);

    fixture.forge.flag(&id(HEAD)).unwrap();
    fixture.forge.flag(&id(HEAD)).unwrap();
    let change = fixture.find(HEAD);
    assert!(change.flagged && !change.held);
    assert_eq!(change.state, ChangeState::Open);

    // The mark stays with the change when it ends, and a change that is
    // opened anew from the same branch starts without it.
    fixture.forge.close(&id(HEAD), "not this way").unwrap();
    assert!(fixture.find(HEAD).flagged);
    fixture.work(HEAD, "b.txt");
    fixture.open(HEAD, false);
    assert!(!fixture.find(HEAD).flagged);

    let error = fixture
        .forge
        .flag(&id("treadmill/i000009-typo"))
        .unwrap_err();
    assert!(matches!(error, ForgeError::NoSuchChange(_)), "{error}");
}

#[test]
fn a_shutdown_during_an_operation_is_told_apart_from_a_failure() {
    let dir = tempfile::tempdir().unwrap();
    let cancel = Cancel::new();
    let git = Arc::new(Git::new(
        Options::new(dir.path().join("scratch")),
        cancel.clone(),
    ));
    let forge = LocalForge::new(
        git,
        dir.path().join("repo"),
        "origin",
        dir.path().join("forge"),
    );
    // A record, so that the forge has a reason to ask git.
    fs::create_dir_all(dir.path().join("forge/changes")).unwrap();
    fs::create_dir_all(dir.path().join("repo")).unwrap();
    fs::write(
        dir.path().join("forge/changes/treadmill~i000001-first.json"),
        format!(
            r#"{{"version":1,"head":"{HEAD}","base":"main","title":"t","body":"","draft":false,"state":"open","opened_base":"{}"}}"#,
            "1".repeat(40)
        ),
    )
    .unwrap();

    cancel.cancel();
    let error = forge.find_change(HEAD).unwrap_err();
    assert!(error.is_interruption(), "{error}");
}
