//! The functions a model may call, against a real directory.

#![allow(clippy::unwrap_used, reason = "test code")]

use std::fs;
use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::path::PathBuf;
use std::time::Duration;

use proptest::prelude::*;
use serde_json::{Map, Value, json};
use tempfile::TempDir;
use treadmill_agent::Cancel;
use treadmill_agent::tools::{ToolLimits, ToolOutcome, Toolbox};

struct Bench {
    dir: TempDir,
    tools: Toolbox,
}

impl Bench {
    fn new() -> Self {
        Self::with(ToolLimits::default(), &["sh", "cat", "sleep", "true"])
    }

    fn with(limits: ToolLimits, allow: &[&str]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("tree/src")).unwrap();
        fs::create_dir_all(dir.path().join("tree/.git")).unwrap();
        fs::write(dir.path().join("tree/.git/config"), "[core]\n").unwrap();
        fs::write(dir.path().join("tree/README.md"), "# Demo\n").unwrap();
        fs::write(
            dir.path().join("tree/src/lib.rs"),
            "pub fn one() -> u32 {\n    1\n}\n\npub fn two() -> u32 {\n    2\n}\n",
        )
        .unwrap();
        fs::write(dir.path().join("outside.txt"), "not yours\n").unwrap();
        let tools = Toolbox::new(
            &dir.path().join("tree"),
            &dir.path().join("scratch"),
            limits,
            allow.iter().map(|name| (*name).to_owned()).collect(),
        )
        .unwrap();
        Self { dir, tools }
    }

    fn tree(&self) -> PathBuf {
        self.dir.path().join("tree")
    }

    fn call(&self, name: &str, arguments: Value) -> ToolOutcome {
        let arguments: Map<String, Value> = arguments.as_object().unwrap().clone();
        self.tools.call(name, &arguments, &Cancel::new())
    }

    fn done(&self, name: &str, arguments: Value) -> String {
        match self.call(name, arguments) {
            ToolOutcome::Done(text) => text,
            other => panic!("{name}: {other:?}"),
        }
    }

    fn failed(&self, name: &str, arguments: Value) -> String {
        match self.call(name, arguments) {
            ToolOutcome::Failed(reason) => reason,
            other => panic!("{name}: {other:?}"),
        }
    }
}

#[test]
fn the_functions_are_described_and_run_only_when_something_is_allowed() {
    let bench = Bench::new();
    let names: Vec<String> = bench
        .tools
        .specs()
        .into_iter()
        .map(|spec| spec.name)
        .collect();
    assert_eq!(
        names,
        [
            "read_file",
            "list_dir",
            "search",
            "write_file",
            "edit_file",
            "run",
            "finish"
        ]
    );
    for spec in bench.tools.specs() {
        assert_eq!(spec.parameters["type"], json!("object"), "{}", spec.name);
        assert!(!spec.description.is_empty());
        let properties = spec.parameters["properties"].as_object().unwrap();
        for required in spec.parameters["required"].as_array().unwrap() {
            assert!(properties.contains_key(required.as_str().unwrap()));
        }
    }

    let bench = Bench::with(ToolLimits::default(), &[]);
    assert!(bench.tools.specs().iter().all(|spec| spec.name != "run"));
    let reason = bench.failed("run", json!({"command": "true"}));
    assert!(reason.contains("no function `run`"), "{reason}");
    let reason = bench.failed("delete_everything", json!({}));
    assert!(reason.contains("read_file, list_dir"), "{reason}");
}

#[test]
fn a_file_is_read_whole_or_in_parts() {
    let bench = Bench::new();
    let text = bench.done("read_file", json!({"path": "src/lib.rs"}));
    assert!(
        text.starts_with("[lines 1 to 7 of 7]\npub fn one() -> u32 {\n"),
        "{text}"
    );
    assert!(text.ends_with("    2\n}\n"), "{text}");

    let text = bench.done(
        "read_file",
        json!({"path": "./src/lib.rs", "start_line": 5, "max_lines": 2}),
    );
    assert_eq!(
        text,
        "[lines 5 to 6 of 7]\npub fn two() -> u32 {\n    2\n[1 more lines; read on with start_line 7]"
    );
    // A number written as a string, as small models do.
    let text = bench.done(
        "read_file",
        json!({"path": "src/lib.rs", "start_line": "7"}),
    );
    assert_eq!(text, "[lines 7 to 7 of 7]\n}\n");

    fs::write(bench.tree().join("empty.txt"), "").unwrap();
    assert_eq!(
        bench.done("read_file", json!({"path": "empty.txt"})),
        "`empty.txt` is empty"
    );

    for (arguments, needle) in [
        (json!({"path": "src/nope.rs"}), "there is no `src/nope.rs`"),
        (json!({"path": "src"}), "is a directory; use list_dir"),
        (
            json!({"path": "src/lib.rs", "start_line": 8}),
            "past its end",
        ),
        (
            json!({"path": "src/lib.rs", "start_line": -1}),
            "whole number",
        ),
        (json!({"path": 7}), "must be a string"),
        (json!({}), "`path` is missing"),
        (
            json!({"path": "src/lib.rs", "lines": 3}),
            "no argument `lines`",
        ),
    ] {
        let reason = bench.failed("read_file", arguments.clone());
        assert!(reason.contains(needle), "{arguments}: {reason}");
    }

    fs::write(bench.tree().join("blob.bin"), [0xff, 0xfe, 0x00]).unwrap();
    let reason = bench.failed("read_file", json!({"path": "blob.bin"}));
    assert!(reason.contains("not a text file"), "{reason}");
}

#[test]
fn a_long_file_comes_in_parts_that_join_up() {
    let limits = ToolLimits {
        max_result_bytes: 600,
        ..ToolLimits::default()
    };
    let bench = Bench::with(limits, &[]);
    let lines: Vec<String> = (1..=200).map(|n| format!("line number {n}")).collect();
    fs::write(bench.tree().join("long.txt"), lines.join("\n") + "\n").unwrap();

    let mut read = Vec::new();
    let mut start = 1;
    for _ in 0..200 {
        let text = bench.done(
            "read_file",
            json!({"path": "long.txt", "start_line": start}),
        );
        assert!(text.len() <= 600, "{}", text.len());
        let mut body: Vec<&str> = text.lines().collect();
        let header = body.remove(0);
        assert!(
            header.starts_with(&format!("[lines {start} to ")),
            "{header}"
        );
        let last = body.last().unwrap().to_owned();
        if last.starts_with('[') {
            body.pop();
        }
        read.extend(body.iter().map(|line| (*line).to_owned()));
        match last
            .strip_suffix(']')
            .and_then(|note| note.rsplit(' ').next())
        {
            Some(next) if last.starts_with('[') => start = next.parse().unwrap(),
            _ => break,
        }
    }
    assert_eq!(read, lines);
}

#[test]
fn a_line_longer_than_an_answer_is_said_to_be_cut() {
    let limits = ToolLimits {
        max_result_bytes: 600,
        ..ToolLimits::default()
    };
    let bench = Bench::with(limits, &[]);
    let long = "x".repeat(5000);
    fs::write(
        bench.tree().join("min.js"),
        format!("first\n{long}\nlast\n"),
    )
    .unwrap();

    let text = bench.done("read_file", json!({"path": "min.js"}));
    assert_eq!(
        text,
        "[lines 1 to 1 of 3]\nfirst\n[2 more lines; read on with start_line 2]"
    );
    let text = bench.done("read_file", json!({"path": "min.js", "start_line": 2}));
    assert!(text.len() <= 600, "{}", text.len());
    assert!(text.starts_with("[lines 2 to 2 of 3]\nxxxx"), "{text}");
    assert!(
        text.contains("[line 2 is 5000 bytes long; only its first 280 are shown"),
        "{text}"
    );
    // The lines after it can still be reached.
    assert!(
        text.ends_with("[1 more lines; read on with start_line 3]"),
        "{text}"
    );
    assert_eq!(
        bench.done("read_file", json!({"path": "min.js", "start_line": 3})),
        "[lines 3 to 3 of 3]\nlast\n"
    );
}

#[test]
fn a_directory_is_listed_without_the_repository_record() {
    let bench = Bench::new();
    assert_eq!(bench.done("list_dir", json!({})), "README.md\nsrc/");
    assert_eq!(bench.done("list_dir", json!({"path": "src"})), "lib.rs");
    fs::create_dir(bench.tree().join("docs")).unwrap();
    assert_eq!(
        bench.done("list_dir", json!({"path": "docs"})),
        "`docs` is an empty directory"
    );
    let reason = bench.failed("list_dir", json!({"path": "README.md"}));
    assert!(reason.contains("is a file; use read_file"), "{reason}");
    let reason = bench.failed("list_dir", json!({"path": "nope"}));
    assert!(reason.contains("there is no `nope`"), "{reason}");

    let limits = ToolLimits {
        max_entries: 3,
        ..ToolLimits::default()
    };
    let bench = Bench::with(limits, &[]);
    for n in 0..5 {
        fs::write(bench.tree().join(format!("f{n}")), "").unwrap();
    }
    assert_eq!(
        bench.done("list_dir", json!({"path": "."})),
        "README.md\nf0\nf1\n[4 more entries are not shown]"
    );
}

#[test]
fn a_search_names_the_lines_and_leaves_build_output_alone() {
    let bench = Bench::new();
    fs::create_dir_all(bench.tree().join("target/debug")).unwrap();
    fs::write(bench.tree().join("target/debug/out.txt"), "pub fn one\n").unwrap();
    fs::write(bench.tree().join(".git/HEAD"), "pub fn one\n").unwrap();
    fs::write(bench.tree().join("blob.bin"), b"pub fn one\0\n").unwrap();
    symlink(
        bench.dir.path().join("outside.txt"),
        bench.tree().join("link.txt"),
    )
    .unwrap();
    // A file that happens to be called like a build directory is searched.
    fs::write(
        bench.tree().join("src/build"),
        "pub fn one, in a file named build\n",
    )
    .unwrap();

    assert_eq!(
        bench.done("search", json!({"text": "pub fn"})),
        "src/build:1: pub fn one, in a file named build\n\
         src/lib.rs:1: pub fn one() -> u32 {\n\
         src/lib.rs:5: pub fn two() -> u32 {"
    );
    assert_eq!(
        bench.done(
            "search",
            json!({"text": "PUB FN TWO", "path": "src/lib.rs", "ignore_case": true})
        ),
        "src/lib.rs:5: pub fn two() -> u32 {"
    );
    assert_eq!(
        bench.done("search", json!({"text": "PUB FN"})),
        "nothing found"
    );
    assert_eq!(
        bench.done("search", json!({"text": "not yours"})),
        "nothing found"
    );
    // A pattern is not one: it is looked for as it is.
    assert_eq!(
        bench.done("search", json!({"text": "fn .*two"})),
        "nothing found"
    );
    let reason = bench.failed("search", json!({"text": ""}));
    assert!(reason.contains("empty"), "{reason}");
    let reason = bench.failed("search", json!({"text": "x", "path": "nope"}));
    assert!(reason.contains("there is no `nope`"), "{reason}");

    let limits = ToolLimits {
        max_matches: 1,
        ..ToolLimits::default()
    };
    let bench = Bench::with(limits, &[]);
    let text = bench.done("search", json!({"text": "pub fn"}));
    assert!(text.starts_with("src/lib.rs:1: "), "{text}");
    assert!(text.ends_with("[more lines match; make the text longer or the directory smaller]"));
}

#[test]
fn a_file_is_written_and_replaced_in_one_step() {
    let bench = Bench::new();
    let text = bench.done(
        "write_file",
        json!({"path": "src/deep/new.rs", "content": "fn new() {}\n"}),
    );
    assert_eq!(text, "created `src/deep/new.rs`: 1 lines, 12 bytes");
    assert_eq!(
        fs::read_to_string(bench.tree().join("src/deep/new.rs")).unwrap(),
        "fn new() {}\n"
    );

    let script = bench.tree().join("run.sh");
    fs::write(&script, "#!/bin/sh\n").unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    let text = bench.done(
        "write_file",
        json!({"path": "run.sh", "content": "#!/bin/sh\necho hi\n"}),
    );
    assert!(text.starts_with("replaced `run.sh`"), "{text}");
    assert_eq!(
        fs::metadata(&script).unwrap().permissions().mode() & 0o777,
        0o755
    );
    // Nothing is left beside the file.
    let left: Vec<_> = fs::read_dir(bench.tree())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| name.ends_with(".tmp"))
        .collect();
    assert!(left.is_empty(), "{left:?}");

    for (arguments, needle) in [
        (json!({"path": "src", "content": ""}), "is a directory"),
        (json!({"path": ".", "content": ""}), "the repository itself"),
        (
            json!({"path": "README.md/x", "content": ""}),
            "cannot write",
        ),
        (json!({"path": "a.txt"}), "`content` is missing"),
    ] {
        let reason = bench.failed("write_file", arguments.clone());
        assert!(reason.contains(needle), "{arguments}: {reason}");
    }

    // A name the temporary file would take is in use, as a link to a
    // file outside. The link is not written through, and stays.
    let bench = Bench::new();
    let outside = bench.dir.path().join("outside.txt");
    for serial in 0..3 {
        symlink(
            &outside,
            bench
                .tree()
                .join(format!(".a.txt.{}.{serial}.tmp", std::process::id())),
        )
        .unwrap();
    }
    let text = bench.done("write_file", json!({"path": "a.txt", "content": "mine\n"}));
    assert!(text.starts_with("created `a.txt`"), "{text}");
    assert_eq!(
        fs::read_to_string(bench.tree().join("a.txt")).unwrap(),
        "mine\n"
    );
    assert_eq!(fs::read_to_string(&outside).unwrap(), "not yours\n");
    assert!(
        bench
            .tree()
            .join(format!(".a.txt.{}.0.tmp", std::process::id()))
            .is_symlink()
    );

    let limits = ToolLimits {
        max_write_bytes: 10,
        ..ToolLimits::default()
    };
    let bench = Bench::with(limits, &[]);
    let reason = bench.failed(
        "write_file",
        json!({"path": "big.txt", "content": "01234567890"}),
    );
    assert!(reason.contains("11 bytes"), "{reason}");
    assert!(!bench.tree().join("big.txt").exists());
}

#[test]
fn an_edit_replaces_text_that_is_there_exactly_once() {
    let bench = Bench::new();
    let text = bench.done(
        "edit_file",
        json!({"path": "src/lib.rs", "old_text": "pub fn two() -> u32 {\n    2", "new_text": "pub fn two() -> u32 {\n    22"}),
    );
    assert_eq!(text, "edited `src/lib.rs` at line 5");
    assert_eq!(
        fs::read_to_string(bench.tree().join("src/lib.rs")).unwrap(),
        "pub fn one() -> u32 {\n    1\n}\n\npub fn two() -> u32 {\n    22\n}\n"
    );

    let before = fs::read_to_string(bench.tree().join("src/lib.rs")).unwrap();
    for (arguments, needle) in [
        (
            json!({"path": "src/lib.rs", "old_text": "-> u32 {", "new_text": "-> u64 {"}),
            "2 times",
        ),
        (
            json!({"path": "src/lib.rs", "old_text": "fn three", "new_text": "fn four"}),
            "is not in `src/lib.rs`",
        ),
        (
            json!({"path": "src/lib.rs", "old_text": "", "new_text": "x"}),
            "old_text is empty",
        ),
        (
            json!({"path": "src/lib.rs", "old_text": "one", "new_text": "one"}),
            "are the same",
        ),
        (
            json!({"path": "src/nope.rs", "old_text": "a", "new_text": "b"}),
            "there is no",
        ),
    ] {
        let reason = bench.failed("edit_file", arguments.clone());
        assert!(reason.contains(needle), "{arguments}: {reason}");
    }
    assert_eq!(
        fs::read_to_string(bench.tree().join("src/lib.rs")).unwrap(),
        before
    );
}

#[test]
fn no_path_leads_out_of_the_working_tree_or_into_its_record() {
    let bench = Bench::new();
    let outside = bench.dir.path().join("outside.txt");
    symlink(&outside, bench.tree().join("link.txt")).unwrap();
    symlink(bench.dir.path(), bench.tree().join("up")).unwrap();
    symlink(bench.tree().join(".git"), bench.tree().join("record")).unwrap();
    symlink(bench.tree().join("nowhere"), bench.tree().join("dangling")).unwrap();
    symlink(bench.tree().join("src"), bench.tree().join("alias")).unwrap();

    let paths = [
        ("../outside.txt", "has `..`"),
        ("src/../../outside.txt", "has `..`"),
        (outside.to_str().unwrap(), "absolute path"),
        ("/etc/passwd", "absolute path"),
        ("link.txt", "out of the repository"),
        ("up/outside.txt", "out of the repository"),
        ("up/new.txt", "out of the repository"),
        (".git/config", "`.git`"),
        ("./.git/config", "`.git`"),
        ("src/.git/config", "`.git`"),
        ("record/config", "into `.git`"),
        ("dangling", "leads nowhere"),
        ("", "empty"),
        ("a\0b", "NUL"),
    ];
    for (path, needle) in paths {
        for (name, arguments) in [
            ("read_file", json!({"path": path})),
            ("list_dir", json!({"path": path})),
            ("search", json!({"text": "x", "path": path})),
            ("write_file", json!({"path": path, "content": "mine now\n"})),
            (
                "edit_file",
                json!({"path": path, "old_text": "not yours", "new_text": "mine"}),
            ),
        ] {
            let reason = bench.failed(name, arguments);
            assert!(reason.contains(needle), "{name} {path:?}: {reason}");
        }
    }
    assert_eq!(fs::read_to_string(&outside).unwrap(), "not yours\n");
    assert_eq!(
        fs::read_to_string(bench.tree().join(".git/config")).unwrap(),
        "[core]\n"
    );
    assert!(!bench.dir.path().join("new.txt").exists());

    // A link that stays inside is a path like any other for reading, and
    // is not written through.
    let text = bench.done("read_file", json!({"path": "alias/lib.rs", "max_lines": 1}));
    assert!(text.contains("pub fn one"), "{text}");
    symlink(bench.tree().join("README.md"), bench.tree().join("readme")).unwrap();
    let reason = bench.failed("write_file", json!({"path": "readme", "content": "x"}));
    assert!(reason.contains("is a symbolic link"), "{reason}");
}

#[test]
fn a_program_on_the_list_is_run_without_a_shell_and_its_output_comes_back() {
    let bench = Bench::new();
    fs::write(
        bench.tree().join("say.sh"),
        "echo out; echo err >&2; pwd; exit 3\n",
    )
    .unwrap();
    // It ran to its end, so the call did what was asked: that it ended
    // with 3 is the answer.
    let reason = bench.done("run", json!({"command": "sh say.sh"}));
    let tree = fs::canonicalize(bench.tree()).unwrap();
    assert_eq!(
        reason,
        format!(
            "exit code 3\n--- stdout ---\nout\n{}\n--- stderr ---\nerr",
            tree.display()
        )
    );
    assert_eq!(
        bench.done("run", json!({"command": "cat README.md"})),
        "exit code 0\n--- stdout ---\n# Demo"
    );
    assert_eq!(bench.done("run", json!({"command": "true"})), "exit code 0");

    for (command, needle) in [
        (
            "rm -rf .",
            "`rm` may not be run here; these may: sh, cat, sleep, true",
        ),
        ("cat README.md | sh", "no shell"),
        ("/bin/cat README.md", "is a path"),
        ("", "empty"),
    ] {
        let reason = bench.failed("run", json!({"command": command}));
        assert!(reason.contains(needle), "{command:?}: {reason}");
    }
    let reason = bench.failed("run", json!({"cmd": "true"}));
    assert!(reason.contains("no argument `cmd`"), "{reason}");

    // The engine's environment does not reach the program.
    fs::write(
        bench.tree().join("env.sh"),
        "echo \"[${CARGO_MANIFEST_DIR:-unset}]\"\n",
    )
    .unwrap();
    assert!(std::env::var_os("CARGO_MANIFEST_DIR").is_some());
    assert!(
        bench
            .done("run", json!({"command": "sh env.sh"}))
            .contains("[unset]")
    );

    // Nothing is left in the scratch directory.
    let left: Vec<_> = fs::read_dir(bench.dir.path().join("scratch"))
        .unwrap()
        .collect();
    assert!(left.is_empty(), "{left:?}");
}

#[test]
fn a_program_that_runs_too_long_or_prints_too_much_is_stopped() {
    let limits = ToolLimits {
        run_timeout: Duration::from_millis(300),
        max_result_bytes: 2000,
        ..ToolLimits::default()
    };
    let bench = Bench::with(limits, &["sleep", "sh"]);
    let reason = bench.failed("run", json!({"command": "sleep 30"}));
    assert!(
        reason.starts_with("stopped: it ran longer than"),
        "{reason}"
    );

    // A call that is given less time than the limit ends at that time.
    let patient = Bench::new();
    let arguments = json!({"command": "sleep 30"});
    let started = std::time::Instant::now();
    let outcome = patient.tools.call_within(
        "run",
        arguments.as_object().unwrap(),
        Duration::from_millis(300),
        &Cancel::new(),
    );
    let ToolOutcome::Failed(reason) = outcome else {
        panic!("{outcome:?}");
    };
    assert!(
        reason.starts_with("stopped: it ran longer than"),
        "{reason}"
    );
    assert!(started.elapsed() < Duration::from_secs(20));

    fs::write(
        bench.tree().join("loud.sh"),
        "i=0; while [ $i -lt 2000 ]; do echo \"line $i of many\"; i=$((i+1)); done\n",
    )
    .unwrap();
    let limits = ToolLimits {
        max_result_bytes: 2000,
        ..ToolLimits::default()
    };
    let bench2 = Bench::with(limits, &["sh"]);
    fs::copy(bench.tree().join("loud.sh"), bench2.tree().join("loud.sh")).unwrap();
    let text = bench2.done("run", json!({"command": "sh loud.sh"}));
    assert!(text.len() <= 2100, "{}", text.len());
    assert!(text.contains("line 0 of many"), "{text}");
    assert!(text.contains("line 1999 of many"), "{text}");
}

#[test]
fn a_stopping_engine_ends_the_program() {
    let bench = Bench::new();
    let cancel = Cancel::new();
    cancel.cancel();
    let arguments = json!({"command": "sleep 30"}).as_object().unwrap().clone();
    assert_eq!(
        bench.tools.call("run", &arguments, &cancel),
        ToolOutcome::Cancelled
    );
}

#[test]
fn finishing_carries_the_summary() {
    let bench = Bench::new();
    assert_eq!(
        bench.call("finish", json!({"summary": "Added two."})),
        ToolOutcome::Finished("Added two.".to_owned())
    );
    assert_eq!(
        bench.call("finish", json!({})),
        ToolOutcome::Finished(String::new())
    );
    assert_eq!(ToolOutcome::Finished("x".to_owned()).text(), "finished");
    assert_eq!(ToolOutcome::Failed("no".to_owned()).text(), "error: no");
    assert_eq!(ToolOutcome::Done("yes".to_owned()).text(), "yes");
}

fn path_piece() -> impl Strategy<Value = String> {
    prop_oneof![
        Just("..".to_owned()),
        Just(".".to_owned()),
        Just("/".to_owned()),
        Just("src".to_owned()),
        Just(".git".to_owned()),
        Just("up".to_owned()),
        Just("link.txt".to_owned()),
        Just("alias".to_owned()),
        Just("outside.txt".to_owned()),
        Just("new".to_owned()),
        "[a-z./]{0,5}",
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// Whatever path a model makes up, nothing outside the working tree
    /// and nothing in its `.git` is created or changed.
    #[test]
    fn no_made_up_path_writes_outside(pieces in proptest::collection::vec(path_piece(), 1..6), slash in any::<bool>()) {
        let bench = Bench::new();
        symlink(bench.dir.path().join("outside.txt"), bench.tree().join("link.txt")).unwrap();
        symlink(bench.dir.path(), bench.tree().join("up")).unwrap();
        symlink(bench.tree().join("src"), bench.tree().join("alias")).unwrap();
        let mut path = pieces.join("/");
        if slash {
            path.insert(0, '/');
        }
        let _ = bench.call("write_file", json!({"path": path, "content": "written\n"}));
        let _ = bench.call("edit_file", json!({"path": path, "old_text": "not yours", "new_text": "written"}));
        let _ = bench.call("edit_file", json!({"path": path, "old_text": "[core]", "new_text": "written"}));

        prop_assert_eq!(fs::read_to_string(bench.dir.path().join("outside.txt")).unwrap(), "not yours\n");
        prop_assert_eq!(fs::read_to_string(bench.tree().join(".git/config")).unwrap(), "[core]\n");
        let mut beside: Vec<String> = fs::read_dir(bench.dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        beside.sort();
        prop_assert_eq!(beside, ["outside.txt", "scratch", "tree"]);
        let record: Vec<String> = fs::read_dir(bench.tree().join(".git"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        prop_assert_eq!(record, ["config"]);
    }
}

#[test]
fn a_pipe_in_the_tree_is_refused_and_not_waited_for() {
    let bench = Bench::new();
    let made = std::process::Command::new("mkfifo")
        .arg(bench.tree().join("pipe"))
        .status()
        .unwrap();
    assert!(made.success());
    symlink("pipe", bench.tree().join("way")).unwrap();
    for path in ["pipe", "way"] {
        for (name, arguments) in [
            ("read_file", json!({"path": path})),
            (
                "edit_file",
                json!({"path": path, "old_text": "a", "new_text": "b"}),
            ),
        ] {
            let reason = bench.failed(name, arguments);
            assert_eq!(reason, format!("`{path}` is not a regular file"), "{name}");
        }
    }
    // A search goes past it.
    assert!(
        bench
            .done("search", json!({"text": "Demo"}))
            .contains("README.md")
    );
}

#[test]
fn a_file_too_large_to_hold_is_not_opened_for_reading_or_editing() {
    let limits = ToolLimits {
        max_file_bytes: 1000,
        ..ToolLimits::default()
    };
    let bench = Bench::with(limits, &[]);
    fs::write(bench.tree().join("fits.txt"), "x\n".repeat(500)).unwrap();
    fs::write(bench.tree().join("big.log"), "x\n".repeat(501)).unwrap();

    assert!(
        bench
            .done("read_file", json!({"path": "fits.txt"}))
            .contains("x\n")
    );
    for (name, arguments) in [
        ("read_file", json!({"path": "big.log", "max_lines": 1})),
        (
            "edit_file",
            json!({"path": "big.log", "old_text": "x", "new_text": "y"}),
        ),
    ] {
        let reason = bench.failed(name, arguments);
        assert!(reason.contains("has 1002 bytes"), "{reason}");
        assert!(reason.contains("over 1000 bytes"), "{reason}");
    }
    assert_eq!(
        fs::read_to_string(bench.tree().join("big.log")).unwrap(),
        "x\n".repeat(501)
    );
}

#[test]
fn a_search_in_a_working_tree_of_git_leaves_out_what_git_ignores() {
    let bench = Bench::new();
    let tree = bench.tree();
    let git = |args: &[&str]| {
        let output = std::process::Command::new("git")
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", bench.dir.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(["-c", "user.name=A Person"])
            .args(["-c", "user.email=person@example.invalid"])
            .current_dir(&tree)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    for dir in ["src", "out", "target", "vendor/kept"] {
        fs::create_dir_all(tree.join(dir)).unwrap();
    }
    fs::write(tree.join(".gitignore"), "out/\n*.log\n").unwrap();
    fs::write(tree.join("src/lib.txt"), "the needle, tracked\n").unwrap();
    fs::write(
        tree.join("target/kept.txt"),
        "the needle, tracked in target\n",
    )
    .unwrap();
    git(&["init", "--quiet"]);
    git(&["add", "--all"]);
    git(&["commit", "--quiet", "--message", "seed"]);
    // After the commit: new and not ignored, ignored by directory, ignored
    // by pattern, and tracked but gone.
    fs::write(tree.join("src/new.txt"), "the needle, new\n").unwrap();
    fs::write(tree.join("out/made.txt"), "the needle, made\n").unwrap();
    fs::write(tree.join("src/run.log"), "the needle, logged\n").unwrap();
    fs::write(tree.join("vendor/kept/dep.txt"), "the needle, vendored\n").unwrap();
    fs::remove_file(tree.join("target/kept.txt")).unwrap();
    fs::write(tree.join("target/built.txt"), "the needle, built\n").unwrap();

    let found = bench.done("search", json!({"text": "needle"}));
    assert_eq!(
        found.lines().collect::<Vec<_>>(),
        [
            "src/lib.txt:1: the needle, tracked",
            "src/new.txt:1: the needle, new",
            // Not ignored, so it is looked at, although a walk would have
            // passed a directory of this name by.
            "target/built.txt:1: the needle, built",
            "vendor/kept/dep.txt:1: the needle, vendored",
        ]
    );
    // Below a directory, and for one file.
    assert_eq!(
        bench.done("search", json!({"text": "needle", "path": "src"})),
        "src/lib.txt:1: the needle, tracked\nsrc/new.txt:1: the needle, new"
    );
    assert_eq!(
        bench.done("search", json!({"text": "needle", "path": "out"})),
        "nothing found"
    );
    // A file that is named is searched, ignored or not.
    assert_eq!(
        bench.done("search", json!({"text": "needle", "path": "src/run.log"})),
        "src/run.log:1: the needle, logged"
    );
    // Nothing of the question to git is left in the scratch directory.
    let left: Vec<_> = fs::read_dir(bench.dir.path().join("scratch"))
        .unwrap()
        .collect();
    assert!(left.is_empty(), "{left:?}");
}

#[test]
fn a_search_does_not_follow_a_tracked_directory_that_became_a_link() {
    let bench = Bench::new();
    let tree = bench.tree();
    let git = |args: &[&str]| {
        let output = std::process::Command::new("git")
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", bench.dir.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(["-c", "user.name=A Person"])
            .args(["-c", "user.email=person@example.invalid"])
            .current_dir(&tree)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    fs::create_dir_all(tree.join("src/deep")).unwrap();
    fs::create_dir_all(tree.join("docs")).unwrap();
    fs::write(tree.join("src/secret.txt"), "the needle, in the tree\n").unwrap();
    fs::write(tree.join("src/deep/secret.txt"), "the needle, deeper\n").unwrap();
    fs::write(tree.join("docs/note.txt"), "the needle, in a note\n").unwrap();
    git(&["init", "--quiet"]);
    git(&["add", "--all"]);
    git(&["commit", "--quiet", "--message", "seed"]);

    // Outside the tree: files of the same names, which git's list still
    // names once the directory is a link to here.
    let outside = bench.dir.path().join("outside");
    fs::create_dir_all(outside.join("deep")).unwrap();
    fs::write(outside.join("secret.txt"), "the needle, somebody else's\n").unwrap();
    fs::write(outside.join("deep/secret.txt"), "the needle, theirs too\n").unwrap();
    fs::remove_dir_all(tree.join("src")).unwrap();
    symlink(&outside, tree.join("src")).unwrap();

    let found = bench.done("search", json!({"text": "needle"}));
    assert_eq!(
        found.lines().collect::<Vec<_>>(),
        ["docs/note.txt:1: the needle, in a note"],
        "{found}"
    );
    // Asked for by name, the link is refused as every path through a link
    // out of the tree is.
    let refused = bench.failed("search", json!({"text": "needle", "path": "src"}));
    assert!(refused.contains("leads out of the repository"), "{refused}");
}
