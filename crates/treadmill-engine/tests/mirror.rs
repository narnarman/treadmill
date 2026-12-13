//! The mirror of the journal against the real git program and real
//! journals.
//!
//! Each test has a bare repository that plays the remote, and one or two
//! state directories, each with a journal and a repository of its own, as
//! two machines would have them. What is at the remote is read back by
//! another road than the code under test: plain git commands, and the
//! journal's own verification of the files they return.

#![cfg(unix)]
#![allow(clippy::unwrap_used, reason = "test code")]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::json;
use tempfile::TempDir;
use treadmill_engine::mirror::{Mirror, MirrorError, Mirrored, Standing};
use treadmill_git::{Git, Oid, Options as GitOptions};
use treadmill_ledger::{
    Durability, Head, Journal, Options, segment_file_name, segment_files, verify,
};
use treadmill_proc::Cancel;

const BRANCH: &str = "treadmill/ledger";
/// Small enough that a few records fill a segment.
const SEGMENT_MAX: u64 = 2000;

struct Fixture {
    dir: TempDir,
    git: Git,
}

/// One machine: a state directory with a journal and a repository.
struct Machine<'a> {
    fixture: &'a Fixture,
    root: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("home")).unwrap();
        let mut options = GitOptions::new(dir.path().join("scratch"));
        // The developer's own git configuration must not leak into tests.
        options.home = Some(dir.path().join("home"));
        let fixture = Self {
            git: Git::new(options, Cancel::new()),
            dir,
        };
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
        fixture
    }

    fn origin(&self) -> PathBuf {
        self.dir.path().join("origin.git")
    }

    fn machine(&self, name: &str) -> Machine<'_> {
        let root = self.dir.path().join(name);
        self.git
            .ensure_repository(
                &root.join("repo"),
                "origin",
                self.origin().to_str().unwrap(),
            )
            .unwrap();
        Machine {
            fixture: self,
            root,
        }
    }

    fn raw_bytes(&self, dir: &Path, args: &[&str]) -> Vec<u8> {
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
        output.stdout
    }

    fn raw(&self, dir: &Path, args: &[&str]) -> String {
        String::from_utf8(self.raw_bytes(dir, args))
            .unwrap()
            .trim_end()
            .to_owned()
    }

    /// Where a branch of the origin is, asked of the origin itself.
    fn at_origin(&self, branch: &str) -> Option<String> {
        let found = self.raw(
            &self.origin(),
            &[
                "for-each-ref",
                "--format=%(objectname)",
                &format!("refs/heads/{branch}"),
            ],
        );
        (!found.is_empty()).then_some(found)
    }

    /// The names of the files the origin's branch holds.
    fn names_at_origin(&self, branch: &str) -> Vec<String> {
        self.raw(
            &self.origin(),
            &["ls-tree", "--name-only", &format!("refs/heads/{branch}")],
        )
        .lines()
        .map(str::to_owned)
        .collect()
    }

    /// Writes the files of the origin's branch into a new directory and
    /// returns it.
    fn export(&self, branch: &str, into: &str) -> PathBuf {
        let dir = self.dir.path().join(into);
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        for name in self.names_at_origin(branch) {
            let bytes = self.raw_bytes(
                &self.origin(),
                &["cat-file", "blob", &format!("refs/heads/{branch}:{name}")],
            );
            fs::write(dir.join(&name), bytes).unwrap();
        }
        dir
    }

    /// The last record of the journal the origin's branch holds, after the
    /// journal's own verification of it.
    fn mirrored_head(&self, branch: &str) -> Option<Head> {
        let report = verify(&self.export(branch, "exported")).unwrap();
        assert_eq!(report.torn_tail, None);
        report.head
    }

    /// How many commits the origin's branch has.
    fn commits_at_origin(&self, branch: &str) -> u64 {
        self.raw(
            &self.origin(),
            &["rev-list", "--count", &format!("refs/heads/{branch}")],
        )
        .parse()
        .unwrap()
    }
}

impl Machine<'_> {
    fn ledger(&self) -> PathBuf {
        self.root.join("ledger")
    }

    fn repo(&self) -> PathBuf {
        self.root.join("repo")
    }

    fn scratch(&self) -> PathBuf {
        self.root.join("scratch")
    }

    fn on(&self, branch: &str) -> (PathBuf, PathBuf, PathBuf, String) {
        (
            self.repo(),
            self.ledger(),
            self.scratch(),
            branch.to_owned(),
        )
    }

    fn look(&self) -> Standing {
        let (repo, ledger, scratch, branch) = self.on(BRANCH);
        mirror(&self.fixture.git, &repo, &ledger, &scratch, &branch)
            .look()
            .unwrap()
    }

    fn publish_to(&self, branch: &str) -> Result<Mirrored, MirrorError> {
        let (repo, ledger, scratch, branch) = self.on(branch);
        mirror(&self.fixture.git, &repo, &ledger, &scratch, &branch).publish()
    }

    fn publish(&self) -> Mirrored {
        self.publish_to(BRANCH).unwrap()
    }

    fn restore_from(
        &self,
        branch: &str,
    ) -> Result<treadmill_engine::mirror::Restored, MirrorError> {
        let (repo, ledger, scratch, branch) = self.on(branch);
        mirror(&self.fixture.git, &repo, &ledger, &scratch, &branch).restore(|_| Ok(()))
    }

    /// Appends `count` records whose content says who wrote them, and
    /// returns the head of the journal.
    fn append(&self, who: &str, count: u64) -> Head {
        let options = Options {
            segment_max_bytes: SEGMENT_MAX,
            durability: Durability::NoSync,
        };
        let (mut journal, _) = Journal::open(&self.ledger(), options, |_| Ok(())).unwrap();
        for n in 0..count {
            journal
                .append(
                    "2026-12-11T13:00:00.000000Z",
                    "example.happened",
                    &json!({"by": who, "n": n, "padding": "x".repeat(40)}),
                )
                .unwrap();
        }
        journal.head().unwrap()
    }

    /// Appends one record that repeats `text`, as the record of a failure
    /// repeats what a program said.
    fn append_saying(&self, text: &str) -> Head {
        let options = Options {
            segment_max_bytes: SEGMENT_MAX,
            durability: Durability::NoSync,
        };
        let (mut journal, _) = Journal::open(&self.ledger(), options, |_| Ok(())).unwrap();
        journal
            .append(
                "2026-12-11T13:00:00.000000Z",
                "example.failed",
                &json!({"error": text}),
            )
            .unwrap();
        journal.head().unwrap()
    }

    /// Publishes as an engine that was trusted with the values `known`.
    fn publish_knowing(&self, known: &[&[u8]]) -> Result<Mirrored, MirrorError> {
        Mirror {
            git: &self.fixture.git,
            repo: &self.repo(),
            remote: "origin",
            branch: BRANCH,
            ledger: &self.ledger(),
            scratch: &self.scratch(),
            known_secrets: known,
        }
        .publish()
    }

    /// The journal's own files: `(first record, length)`.
    fn segments(&self) -> Vec<(u64, u64)> {
        segment_files(&self.ledger())
            .unwrap()
            .into_iter()
            .map(|segment| (segment.first_seq, segment.len))
            .collect()
    }
}

fn mirror<'a>(
    git: &'a Git,
    repo: &'a Path,
    ledger: &'a Path,
    scratch: &'a Path,
    branch: &'a str,
) -> Mirror<'a> {
    Mirror {
        git,
        repo,
        remote: "origin",
        branch,
        ledger,
        scratch,
        known_secrets: &[],
    }
}

fn published(result: &Mirrored) -> (Oid, u64) {
    match result {
        Mirrored::Published { commit, head_seq } => (commit.clone(), *head_seq),
        other => panic!("not published: {other:?}"),
    }
}

fn names(first: &[u64]) -> Vec<String> {
    first.iter().map(|seq| segment_file_name(*seq)).collect()
}

#[test]
fn the_mirror_follows_the_journal_one_small_file_at_a_time() {
    let fixture = Fixture::new();
    let a = fixture.machine("a");

    // A journal without a record has nothing to keep a copy of.
    assert_eq!(a.look(), Standing::Absent);
    assert_eq!(a.publish(), Mirrored::UpToDate { head_seq: 0 });
    assert_eq!(fixture.at_origin(BRANCH), None);

    // The first push holds the journal from its first record.
    let head = a.append("a", 3);
    assert_eq!(head.seq, 3);
    let (first, head_seq) = published(&a.publish());
    assert_eq!(head_seq, 3);
    assert_eq!(fixture.at_origin(BRANCH).as_deref(), Some(first.as_str()));
    assert_eq!(fixture.names_at_origin(BRANCH), names(&[1]));
    assert_eq!(fixture.mirrored_head(BRANCH), Some(head));
    // No local branch was needed, and nothing was checked out.
    assert_eq!(fixture.git.branch_head(&a.repo(), BRANCH).unwrap(), None);

    // Nothing new: nothing is sent, and the branch stays where it is.
    assert_eq!(a.publish(), Mirrored::UpToDate { head_seq: 3 });
    assert_eq!(fixture.at_origin(BRANCH).as_deref(), Some(first.as_str()));
    match a.look() {
        Standing::Ours {
            commit,
            head,
            files,
        } => {
            assert_eq!(commit, first);
            assert_eq!(head.map(|head| head.seq), Some(3));
            assert_eq!(files.len(), 1);
        }
        other => panic!("{other:?}"),
    }

    // A line that is being written is not a record yet, and is not sent.
    let open = segment_files(&a.ledger()).unwrap().pop().unwrap();
    let sound = fs::read(&open.path).unwrap();
    let mut torn = sound.clone();
    torn.extend_from_slice(b"{\"v\":1,\"seq\":4,\"half a rec");
    fs::write(&open.path, &torn).unwrap();
    assert_eq!(a.publish(), Mirrored::UpToDate { head_seq: 3 });
    fs::write(&open.path, &sound).unwrap();

    // What is new goes into a file of its own, named for its first record.
    // The file that was there is not stored again: it is the same object.
    let blob_of_first = |fixture: &Fixture| {
        fixture.raw(
            &fixture.origin(),
            &[
                "rev-parse",
                &format!("refs/heads/{BRANCH}:{}", segment_file_name(1)),
            ],
        )
    };
    let before = blob_of_first(&fixture);
    let head = a.append("a", 1);
    assert_eq!(
        a.segments().len(),
        1,
        "still one segment: {:?}",
        a.segments()
    );
    let (second, head_seq) = published(&a.publish());
    assert_eq!(head_seq, 4);
    assert_eq!(fixture.names_at_origin(BRANCH), names(&[1, 4]));
    assert_eq!(blob_of_first(&fixture), before);
    assert_eq!(fixture.mirrored_head(BRANCH), Some(head));
    // The branch has a history of its own, one commit per push.
    assert_eq!(fixture.git.parents(&a.repo(), &second).unwrap(), [first]);
    assert_eq!(fixture.commits_at_origin(BRANCH), 2);

    // The journal finishes its first segment and begins others. The pieces
    // of a finished segment make way for the whole file; the open segment
    // is there from its first record.
    let mut pushes = 2;
    for round in 0..6 {
        let head = a.append("a", 2 + round % 3);
        let (_, head_seq) = published(&a.publish());
        pushes += 1;
        assert_eq!(head_seq, head.seq);
        assert_eq!(fixture.mirrored_head(BRANCH), Some(head), "round {round}");
        assert_eq!(fixture.commits_at_origin(BRANCH), pushes);

        let segments = a.segments();
        let (open, finished) = segments.split_last().unwrap();
        let at_origin = fixture.names_at_origin(BRANCH);
        for (first_seq, len) in finished {
            let name = segment_file_name(*first_seq);
            assert!(at_origin.contains(&name), "{name} of {at_origin:?}");
            // Whole, byte for byte.
            let stored = fixture.raw_bytes(
                &fixture.origin(),
                &["cat-file", "blob", &format!("refs/heads/{BRANCH}:{name}")],
            );
            assert_eq!(stored.len() as u64, *len);
            assert_eq!(stored, fs::read(a.ledger().join(&name)).unwrap());
        }
        // Nothing but whole segments before the open one.
        let before_open: Vec<String> = at_origin
            .iter()
            .filter(|name| **name < segment_file_name(open.0))
            .cloned()
            .collect();
        let whole: Vec<u64> = finished.iter().map(|(first, _)| *first).collect();
        assert_eq!(before_open, names(&whole));
    }
    assert!(a.segments().len() >= 3, "{:?}", a.segments());
}

#[test]
fn a_segment_that_was_finished_without_a_record_after_it_is_mirrored_to_its_end() {
    let fixture = Fixture::new();
    let a = fixture.machine("a");
    a.append("a", 2);
    assert_eq!(published(&a.publish()).1, 2);

    // The journal fills its first segment and the engine dies right after
    // it made the file of the next one, before the first record went in.
    let mut head = a.append("a", 1);
    while a.segments().len() == 1 {
        head = a.append("a", 1);
    }
    let (open, _) = *a.segments().last().unwrap();
    let last_of_first = open - 1;
    // Take the records of the open segment away again, as if they had
    // never been written.
    fs::write(a.ledger().join(segment_file_name(open)), b"").unwrap();
    assert!(head.seq >= open);

    let (_, head_seq) = published(&a.publish());
    assert_eq!(head_seq, last_of_first);
    assert_eq!(fixture.names_at_origin(BRANCH), names(&[1]));
    assert_eq!(
        fixture.mirrored_head(BRANCH).map(|head| head.seq),
        Some(last_of_first)
    );
    assert_eq!(
        a.publish(),
        Mirrored::UpToDate {
            head_seq: last_of_first
        }
    );
}

#[test]
fn a_journal_with_a_credential_in_it_is_not_pushed_from_that_record_on() {
    let fixture = Fixture::new();
    let a = fixture.machine("a");
    a.append("a", 2);
    let (first, _) = published(&a.publish());

    // Put together here: no file of this repository holds a text with the
    // shape of a credential.
    let token = format!("{}{}", ["gh", "p_"].concat(), "m".repeat(36));
    let refused = |result: Result<Mirrored, MirrorError>, record: u64, rule: &str| match result {
        Err(MirrorError::Credential {
            record: found,
            rule: named,
        }) => {
            assert_eq!((found, named), (record, rule));
        }
        other => panic!("{other:?}"),
    };
    let nothing_was_pushed = || {
        assert_eq!(fixture.at_origin(BRANCH).as_deref(), Some(first.as_str()));
        assert_eq!(fixture.mirrored_head(BRANCH).map(|head| head.seq), Some(2));
        // Not as an object without a branch either: what the remote can
        // hand out is what its branches reach.
        let reachable = fixture.raw(&fixture.origin(), &["rev-list", "--objects", "--all"]);
        for object in reachable.lines().filter_map(|line| line.split(' ').next()) {
            let content = fixture.raw_bytes(&fixture.origin(), &["cat-file", "-p", object]);
            assert!(
                !content
                    .windows(token.len())
                    .any(|window| window == token.as_bytes()),
                "the object {object} at the remote holds the credential"
            );
        }
    };

    // Among the records that would go into a small file of their own. The
    // record after it is held back with it: the copy has no gaps.
    a.append_saying(&format!("the remote said: bad credentials for {token}"));
    a.append("a", 1);
    refused(a.publish_to(BRANCH), 3, "github-token");
    nothing_was_pushed();
    // Asking again changes nothing, and neither does looking.
    refused(a.publish_to(BRANCH), 3, "github-token");
    match a.look() {
        Standing::Ours { head, .. } => assert_eq!(head.map(|head| head.seq), Some(2)),
        other => panic!("{other:?}"),
    }

    // In a segment the journal has finished with, which would go whole.
    a.append("a", 12);
    assert!(a.segments().len() >= 2, "{:?}", a.segments());
    refused(a.publish_to(BRANCH), 3, "github-token");
    nothing_was_pushed();

    // A value the engine was trusted with has no shape to go by. The one
    // that knows it does not push it; nothing else can tell.
    let elsewhere = Fixture::new();
    let b = elsewhere.machine("b");
    let known = "0123456789abcdef-no-shape";
    b.append("b", 1);
    b.append_saying(&format!("the key was {known}"));
    refused(b.publish_knowing(&[known.as_bytes()]), 2, "known-secret");
    assert_eq!(elsewhere.at_origin(BRANCH), None);
    let (_, head_seq) = published(&b.publish_knowing(&[]).unwrap());
    assert_eq!(head_seq, 2);
}

#[test]
fn a_journal_that_does_not_continue_the_mirror_is_told_so_and_pushes_nothing() {
    let fixture = Fixture::new();
    let a = fixture.machine("a");
    a.append("a", 3);
    let (commit, _) = published(&a.publish());
    let untouched = |fixture: &Fixture| {
        assert_eq!(fixture.at_origin(BRANCH).as_deref(), Some(commit.as_str()));
    };

    // Another journal, shorter than the mirror.
    let b = fixture.machine("b");
    b.append("b", 2);
    match b.publish() {
        Mirrored::Diverged { detail } => {
            assert!(detail.contains("ends at record 3"), "{detail}");
            assert!(detail.contains("does not reach"), "{detail}");
        }
        other => panic!("{other:?}"),
    }
    untouched(&fixture);
    assert!(matches!(b.look(), Standing::Diverged { .. }));

    // The same journal, now longer than the mirror: its third record is
    // another one.
    b.append("b", 2);
    match b.publish() {
        Mirrored::Diverged { detail } => {
            assert!(detail.contains("Two histories"), "{detail}");
        }
        other => panic!("{other:?}"),
    }
    untouched(&fixture);

    // A journal that has no record at all, in a new state directory.
    let c = fixture.machine("c");
    assert!(matches!(c.publish(), Mirrored::Diverged { .. }));
    untouched(&fixture);

    // The one the mirror is a copy of goes on as before.
    let head = a.append("a", 1);
    assert_eq!(published(&a.publish()).1, 4);
    assert_eq!(fixture.mirrored_head(BRANCH), Some(head));
}

/// Puts a commit with the given files on a branch of the origin, as
/// somebody with an ordinary clone would.
fn foreign_branch(fixture: &Fixture, branch: &str, files: &[(&str, &[u8])]) {
    let clone = fixture
        .dir
        .path()
        .join(format!("clone-{}", branch.replace('/', "-")));
    fixture.raw(
        fixture.dir.path(),
        &[
            "init",
            "--quiet",
            "--initial-branch=work",
            clone.to_str().unwrap(),
        ],
    );
    for (name, content) in files {
        let path = clone.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }
    fixture.raw(&clone, &["add", "--all"]);
    fixture.raw(&clone, &["commit", "--quiet", "-m", "Something else"]);
    fixture.raw(
        &clone,
        &[
            "push",
            "--quiet",
            fixture.origin().to_str().unwrap(),
            &format!("work:refs/heads/{branch}"),
        ],
    );
}

#[test]
fn a_branch_that_holds_something_else_is_never_written_to() {
    let fixture = Fixture::new();
    let a = fixture.machine("a");
    a.append("a", 2);

    // A branch, the files it holds, and what is said about it.
    type Case = (
        &'static str,
        &'static [(&'static str, &'static [u8])],
        &'static str,
    );
    let cases: [Case; 3] = [
        (
            "treadmill/notes",
            &[("README.md", b"# Notes\n")],
            "is not a file of a journal",
        ),
        (
            "treadmill/tree",
            &[("docs/journal-00000000000000000001.jsonl", b"{}\n")],
            "something other than the files of a journal",
        ),
        (
            "treadmill/words",
            &[("journal-00000000000000000001.jsonl", b"not a record\n")],
            "does not end in a record",
        ),
    ];
    for (branch, files, expected) in cases {
        foreign_branch(&fixture, branch, files);
        let before = fixture.at_origin(branch);
        match a.publish_to(branch).unwrap() {
            Mirrored::Diverged { detail } => {
                assert!(detail.contains(expected), "{branch}: {detail}");
                assert!(detail.contains(branch), "{branch}: {detail}");
            }
            other => panic!("{branch}: {other:?}"),
        }
        assert_eq!(fixture.at_origin(branch), before, "{branch}");

        // Nor is it taken for a journal to restore from.
        let b = fixture.machine(&format!("restore-{}", branch.replace('/', "-")));
        let error = b.restore_from(branch).unwrap_err();
        assert!(matches!(error, MirrorError::NotAJournal { .. }), "{error}");
        assert!(!b.ledger().exists());
    }

    // A branch that is not one of the engine's own is not pushed to, even
    // when the remote has none of that name.
    let error = a.publish_to("backup").unwrap_err();
    assert!(matches!(error, MirrorError::NotOwned(_)), "{error}");
    assert_eq!(fixture.at_origin("backup"), None);
}

#[test]
fn a_lost_journal_is_restored_from_the_mirror_and_goes_on() {
    let fixture = Fixture::new();
    let a = fixture.machine("a");
    // Several pushes, across more than one segment.
    for count in [3, 1, 4, 2] {
        a.append("a", count);
        a.publish();
    }
    let lost = a.append("a", 0);
    assert!(a.segments().len() >= 2, "{:?}", a.segments());

    // Another machine takes the journal from the mirror.
    let b = fixture.machine("b");
    let restored = b.restore_from(BRANCH).unwrap();
    assert_eq!(restored.head, Some(lost));
    assert_eq!(restored.records, lost.seq);
    assert_eq!(
        restored.commit.as_str(),
        fixture.at_origin(BRANCH).unwrap().as_str()
    );
    assert_eq!(restored.files, fixture.names_at_origin(BRANCH).len());
    assert!(!fixture.dir.path().join("b/ledger.restoring").exists());

    // It is a journal: it verifies, holds the same records, and is the one
    // the mirror is a copy of.
    let mut kinds_a = Vec::new();
    treadmill_ledger::scan(&a.ledger(), |record| {
        kinds_a.push((record.seq, record.hash));
        Ok(())
    })
    .unwrap();
    let mut kinds_b = Vec::new();
    treadmill_ledger::scan(&b.ledger(), |record| {
        kinds_b.push((record.seq, record.hash));
        Ok(())
    })
    .unwrap();
    assert_eq!(kinds_a, kinds_b);
    assert_eq!(b.publish(), Mirrored::UpToDate { head_seq: lost.seq });

    // It goes on from there, and the mirror follows it.
    let head = b.append("b", 2);
    assert_eq!(head.seq, lost.seq + 2);
    assert_eq!(published(&b.publish()).1, head.seq);
    assert_eq!(fixture.mirrored_head(BRANCH), Some(head));

    // The machine that was thought lost comes back. It has not written
    // since: the mirror is past its end.
    let there = fixture.at_origin(BRANCH);
    match a.publish() {
        Mirrored::Diverged { detail } => assert!(detail.contains("does not reach"), "{detail}"),
        other => panic!("{other:?}"),
    }
    // And when it has written: its records are not the mirror's.
    a.append("a", 5);
    match a.publish() {
        Mirrored::Diverged { detail } => assert!(detail.contains("Two histories"), "{detail}"),
        other => panic!("{other:?}"),
    }
    assert_eq!(fixture.at_origin(BRANCH), there);

    // The restored journal fills segments of its own and stays mirrored.
    for round in 0..5 {
        let head = b.append("b", 3);
        assert_eq!(published(&b.publish()).1, head.seq, "round {round}");
        assert_eq!(fixture.mirrored_head(BRANCH), Some(head), "round {round}");
    }

    // A third machine restores what the second one wrote.
    let c = fixture.machine("c");
    let again = c.restore_from(BRANCH).unwrap();
    assert_eq!(again.head, Some(b.append("b", 0)));
}

#[test]
fn a_restore_takes_an_empty_place_only_and_leaves_no_half_a_journal() {
    let fixture = Fixture::new();
    let b = fixture.machine("b");

    // Nothing to restore from.
    let error = b.restore_from(BRANCH).unwrap_err();
    assert!(matches!(error, MirrorError::NoMirror(_)), "{error}");
    assert!(!b.ledger().exists());

    let a = fixture.machine("a");
    let head = a.append("a", 4);
    a.publish();

    // A directory that holds anything is left alone.
    fs::create_dir_all(b.ledger()).unwrap();
    fs::write(b.ledger().join("state.json"), b"{}").unwrap();
    let error = b.restore_from(BRANCH).unwrap_err();
    assert!(matches!(error, MirrorError::Occupied(_)), "{error}");
    assert_eq!(fs::read(b.ledger().join("state.json")).unwrap(), b"{}");
    assert_eq!(fs::read_dir(b.ledger()).unwrap().count(), 1);

    // An empty directory is as good as none, and what a restore that was
    // cut off left next to it is cleared away.
    fs::remove_file(b.ledger().join("state.json")).unwrap();
    let staging = fixture.dir.path().join("b/ledger.restoring");
    fs::create_dir_all(&staging).unwrap();
    fs::write(staging.join(segment_file_name(1)), b"half of a file").unwrap();
    fs::write(staging.join("stray"), b"left over").unwrap();
    let restored = b.restore_from(BRANCH).unwrap();
    assert_eq!(restored.head, Some(head));
    assert!(!staging.exists());
    assert_eq!(verify(&b.ledger()).unwrap().head, Some(head));
    assert!(!b.ledger().join("stray").exists());

    // The caller sees the journal before it is put in place, and can turn
    // it down.
    let d = fixture.machine("d");
    let (repo, ledger, scratch) = (d.repo(), d.ledger(), d.scratch());
    let error = mirror(&fixture.git, &repo, &ledger, &scratch, BRANCH)
        .restore(|staged| {
            assert_eq!(verify(staged).unwrap().head, Some(head));
            Err("it is another campaign's".to_owned())
        })
        .unwrap_err();
    assert!(
        matches!(&error, MirrorError::Refused { reason, .. } if reason.contains("another")),
        "{error}"
    );
    assert!(!d.ledger().exists());
    assert!(!fixture.dir.path().join("d/ledger.restoring").exists());

    // A mirror whose records do not hold together is not put in place.
    let content = fs::read(a.ledger().join(segment_file_name(1))).unwrap();
    let mut damaged = content.clone();
    let spot = damaged.iter().position(|byte| *byte == b'x').unwrap();
    damaged[spot] = b'y';
    foreign_branch(
        &fixture,
        "treadmill/damaged",
        &[(&segment_file_name(1), &damaged)],
    );
    let c = fixture.machine("c");
    let error = c.restore_from("treadmill/damaged").unwrap_err();
    assert!(matches!(error, MirrorError::NotAJournal { .. }), "{error}");
    assert!(!c.ledger().exists());
    assert!(!fixture.dir.path().join("c/ledger.restoring").exists());
}
