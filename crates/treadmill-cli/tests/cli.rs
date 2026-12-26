//! End-to-end tests: the real binary, real files, real exit codes.

#![allow(clippy::unwrap_used, reason = "test code")]

use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use treadmill_core::{Event, FailureKind, IterationOutcome, Phase, PhaseOutcome};
use treadmill_ledger::{Durability, Journal, Options, RunLock};

const OK: i32 = 0;
const FAILURE: i32 = 1;
const USAGE: i32 = 2;
const LEDGER: i32 = 3;
const BUSY: i32 = 5;
const NOT_ALLOWED: i32 = 6;

struct Run {
    code: i32,
    stdout: String,
    stderr: String,
}

/// A campaign directory in a temporary place, and the binary pointed at it.
struct Sandbox {
    dir: tempfile::TempDir,
}

impl Sandbox {
    fn new() -> Self {
        Self {
            dir: tempfile::tempdir().unwrap(),
        }
    }

    fn state(&self) -> PathBuf {
        self.dir.path().join("state")
    }

    fn ledger(&self) -> PathBuf {
        self.state().join("ledger")
    }

    fn snapshot(&self) -> PathBuf {
        self.ledger().join("state.json")
    }

    fn journal(&self) -> PathBuf {
        self.ledger().join("journal-00000000000000000001.jsonl")
    }

    /// Runs the binary with a clean environment and this state directory.
    fn run(&self, args: &[&str]) -> Run {
        let state = self.state();
        self.run_with(&[("TREADMILL_STATE_DIR", state.to_str().unwrap())], args)
    }

    fn run_with(&self, env: &[(&str, &str)], args: &[&str]) -> Run {
        let output = Command::new(env!("CARGO_BIN_EXE_treadmill"))
            .env_clear()
            .envs(env.iter().copied())
            .args(args)
            .output()
            .unwrap();
        Run {
            code: output
                .status
                .code()
                .expect("the binary is not killed by a signal"),
            stdout: String::from_utf8(output.stdout).unwrap(),
            stderr: String::from_utf8(output.stderr).unwrap(),
        }
    }

    fn ok(&self, args: &[&str]) -> Run {
        let run = self.run(args);
        assert_eq!(run.code, OK, "{args:?} failed: {}", run.stderr);
        run
    }

    fn init(&self) {
        self.ok(&["init", "--campaign", "demo", "--mission", "build a thing"]);
    }

    fn status_json(&self) -> Value {
        serde_json::from_str(&self.ok(&["status", "--json"]).stdout).unwrap()
    }

    /// Every file under the state directory, with its content.
    fn files(&self) -> BTreeMap<PathBuf, Vec<u8>> {
        fn walk(dir: &Path, found: &mut BTreeMap<PathBuf, Vec<u8>>) {
            let Ok(entries) = fs::read_dir(dir) else {
                return;
            };
            for entry in entries {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    walk(&path, found);
                } else {
                    found.insert(path.clone(), fs::read(&path).unwrap());
                }
            }
        }
        let mut found = BTreeMap::new();
        walk(&self.state(), &mut found);
        found
    }

    /// Appends events straight to the journal, as an engine would.
    fn append(&self, events: &[Event]) {
        let options = Options {
            durability: Durability::NoSync,
            ..Options::default()
        };
        let (mut journal, _) = Journal::open(&self.ledger(), options, |_| Ok(())).unwrap();
        for event in events {
            let (kind, data) = event.to_parts().unwrap();
            journal
                .append("2026-12-11T00:00:00.000000Z", kind, &data)
                .unwrap();
        }
    }
}

/// Byte offsets just after each line of `bytes`.
fn line_ends(bytes: &[u8]) -> Vec<usize> {
    bytes
        .iter()
        .enumerate()
        .filter(|(_, byte)| **byte == b'\n')
        .map(|(index, _)| index + 1)
        .collect()
}

#[test]
fn a_campaign_is_created_paused_resumed_and_verified() {
    let sandbox = Sandbox::new();
    let run = sandbox.ok(&[
        "init",
        "--campaign",
        "demo",
        "--mission",
        "  build a thing  ",
    ]);
    assert!(
        run.stdout.starts_with("created campaign demo in "),
        "{}",
        run.stdout
    );

    let status = sandbox.ok(&["status"]).stdout;
    for expected in [
        "campaign    demo\n",
        "mission     build a thing\n",
        "status      active\n",
        "engine      not running\n",
        "ledger      1 record in 1 segment, head 1:",
        "iteration   none open; the next is 1\n",
        "next        start iteration 1\n",
    ] {
        assert!(
            status.contains(expected),
            "missing {expected:?} in:\n{status}"
        );
    }

    assert_eq!(
        sandbox.ok(&["pause", "--reason", "maintenance"]).stdout,
        "paused: maintenance\n"
    );
    let status = sandbox.status_json();
    assert_eq!(status["state"]["status"]["state"], "paused");
    assert_eq!(status["state"]["status"]["reason"], "maintenance");
    assert_eq!(
        status["next"],
        json!({"action": "idle", "reason": "paused"})
    );
    assert_eq!(status["ledger"]["records"], 2);
    assert_eq!(status["engine"], "not_running");
    assert_eq!(status["warnings"], json!([]));

    // Asking twice is not an error and records nothing.
    assert!(
        sandbox
            .ok(&["pause"])
            .stdout
            .starts_with("already paused since ")
    );
    assert_eq!(
        sandbox.ok(&["resume"]).stdout,
        "resumed (was paused: maintenance)\n"
    );
    assert_eq!(sandbox.ok(&["resume"]).stdout, "already active\n");

    let verify = sandbox.ok(&["ledger", "verify"]);
    assert!(
        verify
            .stdout
            .starts_with("ok: 3 records in 1 segment, head 3:"),
        "{}",
        verify.stdout
    );
    assert_eq!(verify.stderr, "");
    let verify: Value =
        serde_json::from_str(&sandbox.ok(&["ledger", "verify", "--json"]).stdout).unwrap();
    assert_eq!(verify["ok"], true);
    assert_eq!(verify["records"], 3);
    assert_eq!(verify["anchored"], true);

    // The snapshot names the journal head.
    let snapshot: Value = serde_json::from_slice(&fs::read(sandbox.snapshot()).unwrap()).unwrap();
    assert_eq!(snapshot["ledger"], verify["head"]);
    assert_eq!(snapshot["state"]["status"]["state"], "active");

    // The state it keeps is what an engine goes on from, and `verify`
    // holds it against the journal.
    assert_eq!(verify["kept_state"], "agrees");
    assert_eq!(
        snapshot["resume"]["state_version"],
        treadmill_core::STATE_VERSION
    );

    // A kept state that says something else, sealed as the engine seals
    // it: only reading the journal can tell.
    let mut state: treadmill_core::CampaignState =
        serde_json::from_value(snapshot["state"].clone()).unwrap();
    state.totals.merged = 7;
    let mut sealed = format!(
        "{} {}\n",
        snapshot["ledger"]["seq"],
        snapshot["ledger"]["hash"].as_str().unwrap()
    )
    .into_bytes();
    serde_json::to_writer(&mut sealed, &state).unwrap();
    let mut forged = snapshot.clone();
    forged["state"] = serde_json::to_value(&state).unwrap();
    forged["resume"]["seal"] = treadmill_ledger::ChainHash::of(&sealed).to_string().into();
    fs::write(sandbox.snapshot(), serde_json::to_vec(&forged).unwrap()).unwrap();
    assert_eq!(sandbox.status_json()["state"]["totals"]["merged"], 0);
    let verify = sandbox.run(&["ledger", "verify"]);
    assert_eq!(verify.code, LEDGER, "{}", verify.stdout);
    assert!(
        verify.stderr.contains(
            "the state it keeps for record 3 is not what the journal's records amount to"
        ),
        "{}",
        verify.stderr
    );

    // The same file with the seal it had is not gone on from at all, and
    // the next command that writes replaces it.
    forged["resume"]["seal"] = snapshot["resume"]["seal"].clone();
    fs::write(sandbox.snapshot(), serde_json::to_vec(&forged).unwrap()).unwrap();
    let verify: Value =
        serde_json::from_str(&sandbox.ok(&["ledger", "verify", "--json"]).stdout).unwrap();
    assert_eq!(verify["kept_state"], "none");
    sandbox.ok(&["pause"]);
    let verify: Value =
        serde_json::from_str(&sandbox.ok(&["ledger", "verify", "--json"]).stdout).unwrap();
    assert_eq!(verify["kept_state"], "agrees");
    assert_eq!(sandbox.status_json()["state"]["totals"]["merged"], 0);
}

#[test]
fn a_campaign_is_created_only_once() {
    let sandbox = Sandbox::new();
    sandbox.init();
    let before = sandbox.files();
    let run = sandbox.run(&["init", "--campaign", "demo", "--mission", "something else"]);
    assert_eq!(run.code, NOT_ALLOWED);
    assert!(
        run.stderr.contains("already holds campaign \"demo\""),
        "{}",
        run.stderr
    );
    // Only the lock file's note may differ.
    let mut after = sandbox.files();
    after.remove(&sandbox.state().join("lock"));
    let mut before = before;
    before.remove(&sandbox.state().join("lock"));
    assert_eq!(after, before);
}

#[test]
fn commands_on_a_missing_campaign_create_nothing() {
    let sandbox = Sandbox::new();
    for args in [
        &["status"][..],
        &["pause"],
        &["resume"],
        &["ledger", "verify"],
        &["ledger", "accept-loss", "--confirm"],
    ] {
        let run = sandbox.run(args);
        assert_eq!(run.code, NOT_ALLOWED, "{args:?}: {}", run.stderr);
        assert!(run.stderr.contains("treadmill init"), "{}", run.stderr);
        assert!(
            !sandbox.state().exists(),
            "{args:?} created the state directory"
        );
    }
}

#[test]
fn an_address_with_a_credential_in_it_is_turned_down_and_not_repeated() {
    let sandbox = Sandbox::new();
    // Put together here, like every text of this kind in the tests.
    let password = ["correct-horse", "-battery-staple"].concat();
    let addresses = [
        format!("https://builder:{password}@example.org/team/project.git"),
        // A token is given as the user name as often as a password is.
        format!("https://{password}@example.org/team/project.git"),
        format!("ssh://builder:{password}@example.org/project.git"),
    ];
    let turned_down = |args: &[&str]| {
        let run = sandbox.run(args);
        assert_eq!(run.code, USAGE, "{}", run.stderr);
        assert!(
            run.stderr.contains("--repo") && run.stderr.contains("TREADMILL_FORGE_TOKEN"),
            "{}",
            run.stderr
        );
        // The refusal ends up in terminals and logs: it does not say what
        // it was given.
        assert!(!run.stderr.contains(&password) && !run.stdout.contains(&password));
    };

    // A campaign is not created with such an address, and no journal is
    // restored from one: nothing is written at all.
    for address in &addresses {
        turned_down(&[
            "init",
            "--campaign",
            "demo",
            "--mission",
            "x",
            "--repo",
            address,
        ]);
        turned_down(&["ledger", "restore", "--repo", address]);
    }
    assert!(!sandbox.state().exists());

    // And a campaign that exists is not attached to one.
    sandbox.init();
    let before = sandbox.files();
    for address in &addresses {
        turned_down(&["attach", "--repo", address]);
    }
    assert_eq!(sandbox.files(), before);
}

#[test]
fn wrong_usage_is_told_apart_from_failure() {
    let sandbox = Sandbox::new();
    // Neither a directory nor a name.
    assert_eq!(sandbox.run_with(&[], &["status"]).code, USAGE);
    // A name, but nowhere to derive a directory from.
    assert_eq!(
        sandbox
            .run_with(&[], &["--campaign", "demo", "status"])
            .code,
        USAGE
    );
    // A directory, but a new campaign needs a name.
    let run = sandbox.run(&["init", "--mission", "x"]);
    assert_eq!(run.code, USAGE);
    assert!(run.stderr.contains("--campaign"), "{}", run.stderr);

    for name in ["Demo", "-x", "a_b", "a/b"] {
        let run = sandbox.run(&["init", "--campaign", name, "--mission", "x"]);
        assert_eq!(run.code, USAGE, "{name}");
    }
    assert_eq!(
        sandbox
            .run(&["init", "--campaign", "demo", "--mission", "   "])
            .code,
        USAGE
    );
    assert_eq!(sandbox.run(&["no-such-command"]).code, USAGE);
    assert!(!sandbox.state().exists());

    sandbox.init();
    let run = sandbox.run(&["status", "--campaign", "other"]);
    assert_eq!(run.code, USAGE);
    assert!(
        run.stderr.contains("belongs to campaign \"demo\""),
        "{}",
        run.stderr
    );
    assert_eq!(sandbox.run(&["pause", "--reason", " "]).code, USAGE);
}

/// Ledgers that earlier versions of the engine wrote, each up to the moment
/// it was killed in the middle of its work. `tests/journals/README.md` says
/// how they were made. They are never to be written anew: what is tested is
/// that this version still reads what is out there.
#[test]
fn ledgers_of_earlier_versions_are_carried_on() {
    for (version, records, merged, open) in
        [("m2", 136, 2, 1), ("m6", 140, 2, 1), ("m7", 220, 3, 3)]
    {
        let sandbox = Sandbox::new();
        fs::create_dir_all(sandbox.ledger()).unwrap();
        let kept = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/journals")
            .join(version);
        for entry in fs::read_dir(&kept).unwrap() {
            let entry = entry.unwrap();
            fs::write(
                sandbox.ledger().join(entry.file_name()),
                fs::read(entry.path()).unwrap(),
            )
            .unwrap();
        }
        // With the snapshot that version left, and from the journal alone.
        for snapshot in [true, false] {
            if !snapshot {
                fs::remove_file(sandbox.snapshot()).unwrap();
            }
            let status = sandbox.status_json();
            assert_eq!(
                status["state"]["totals"]["merged"], merged,
                "{version}: {status}"
            );
            assert_eq!(
                status["state"]["open"].as_object().unwrap().len(),
                open,
                "{version}: {status}"
            );
        }
        let verify: Value =
            serde_json::from_str(&sandbox.ok(&["ledger", "verify", "--json"]).stdout).unwrap();
        assert_eq!(verify["records"], records, "{version}: {verify}");
        let history = sandbox.ok(&["history"]).stdout;
        assert_eq!(history.matches("  merged  ").count(), merged, "{history}");
        sandbox.ok(&["report"]);

        // And it can be written on.
        sandbox.ok(&["pause"]);
        sandbox.ok(&["ledger", "verify"]);
        assert_eq!(sandbox.status_json()["state"]["totals"]["merged"], merged);
    }
}

#[test]
fn the_state_directory_is_derived_from_the_campaign_name() {
    let sandbox = Sandbox::new();
    let base = sandbox.dir.path();
    let (xdg, home, systemd) = (base.join("xdg"), base.join("home"), base.join("lib"));
    let text = |path: &Path| path.to_str().unwrap().to_owned();
    let init = ["init", "--campaign", "demo", "--mission", "x"];

    let run = sandbox.run_with(&[("HOME", &text(&home))], &init);
    assert_eq!(run.code, OK, "{}", run.stderr);
    assert!(
        home.join(".local/state/treadmill/demo/ledger/state.json")
            .is_file()
    );

    let env = [("HOME", text(&home)), ("XDG_STATE_HOME", text(&xdg))];
    let env: Vec<(&str, &str)> = env
        .iter()
        .map(|(key, value)| (*key, value.as_str()))
        .collect();
    assert_eq!(sandbox.run_with(&env, &init).code, OK);
    assert!(xdg.join("treadmill/demo/ledger/state.json").is_file());

    let listed = format!("{}:{}", text(&systemd), text(&base.join("second")));
    let env = [
        ("HOME", text(&home)),
        ("XDG_STATE_HOME", text(&xdg)),
        ("STATE_DIRECTORY", listed),
    ];
    let env: Vec<(&str, &str)> = env
        .iter()
        .map(|(key, value)| (*key, value.as_str()))
        .collect();
    assert_eq!(sandbox.run_with(&env, &init).code, OK);
    assert!(systemd.join("demo/ledger/state.json").is_file());

    // The name can come from the environment as well.
    let env = [
        ("HOME", text(&home)),
        ("TREADMILL_CAMPAIGN", "demo".to_owned()),
    ];
    let env: Vec<(&str, &str)> = env
        .iter()
        .map(|(key, value)| (*key, value.as_str()))
        .collect();
    let run = sandbox.run_with(&env, &["status"]);
    assert_eq!(run.code, OK, "{}", run.stderr);
    assert!(run.stdout.contains("campaign    demo\n"));
}

/// The milestone's promise: a crash at any byte of an append leaves a
/// campaign that still answers `status` and carries on with the next write.
#[test]
fn a_crash_at_any_byte_of_an_append_is_survived() {
    let sandbox = Sandbox::new();
    sandbox.init();
    sandbox.ok(&["pause"]);
    // What the disk looks like when the next append has not finished: the
    // snapshot still names record 2.
    let snapshot_at_2 = fs::read(sandbox.snapshot()).unwrap();
    sandbox.ok(&["resume"]);
    let full = fs::read(sandbox.journal()).unwrap();
    let ends = line_ends(&full);
    assert_eq!(ends.len(), 3);

    for cut in ends[1]..full.len() {
        fs::write(sandbox.journal(), &full[..cut]).unwrap();
        fs::write(sandbox.snapshot(), &snapshot_at_2).unwrap();
        for path in fs::read_dir(sandbox.ledger())
            .unwrap()
            .map(|entry| entry.unwrap().path())
        {
            if path.extension().is_some_and(|extension| extension == "bin") {
                fs::remove_file(path).unwrap();
            }
        }

        let before = sandbox.files();
        let status = sandbox.status_json();
        assert_eq!(status["state"]["status"]["state"], "paused", "cut at {cut}");
        assert_eq!(status["ledger"]["records"], 2, "cut at {cut}");
        assert_eq!(
            status["ledger"]["torn_tail_bytes"],
            cut - ends[1],
            "cut at {cut}"
        );
        assert_eq!(
            status["warnings"].as_array().unwrap().len(),
            usize::from(cut > ends[1])
        );
        let mut after = sandbox.files();
        after.remove(&sandbox.state().join("lock"));
        let mut before = before;
        before.remove(&sandbox.state().join("lock"));
        assert_eq!(after, before, "status changed a file (cut at {cut})");

        // Check the full write path at a sample of positions; every position
        // goes through the same code, covered byte by byte in the ledger's
        // own tests.
        if cut == ends[1] || cut == ends[1] + 1 || cut + 1 == full.len() || cut % 23 == 0 {
            let run = sandbox.ok(&["resume"]);
            assert_eq!(run.stdout, "resumed (was paused: operator request)\n");
            let torn = cut > ends[1];
            assert_eq!(
                run.stderr.contains("unfinished record"),
                torn,
                "{}",
                run.stderr
            );
            let verify: Value =
                serde_json::from_str(&sandbox.ok(&["ledger", "verify", "--json"]).stdout).unwrap();
            assert_eq!(verify["records"], if torn { 4 } else { 3 }, "cut at {cut}");
            assert_eq!(verify["torn_tail_bytes"], 0);
            if torn {
                let backup = sandbox.ledger().join("torn-00000000000000000003.bin");
                assert_eq!(
                    fs::read(backup).unwrap(),
                    &full[ends[1]..cut],
                    "cut at {cut}"
                );
            }
        }
    }
}

/// Losing acknowledged records is a different thing: no crash does that.
/// Reading still works, writing refuses, and the way out is explicit.
#[test]
fn lost_records_are_reported_refused_and_can_be_accepted() {
    let sandbox = Sandbox::new();
    sandbox.init();
    sandbox.ok(&["pause"]);
    sandbox.ok(&["resume"]);
    let full = fs::read(sandbox.journal()).unwrap();
    let ends = line_ends(&full);

    // Lose the last record, cleanly or with debris, or only its newline.
    for cut in [ends[1], ends[1] + 40, full.len() - 1] {
        fs::write(sandbox.journal(), &full[..cut]).unwrap();
        let before = sandbox.files();

        let status = sandbox.ok(&["status"]);
        assert!(
            status.stdout.contains("status      paused"),
            "{}",
            status.stdout
        );
        assert!(
            status.stderr.contains("records were lost"),
            "{}",
            status.stderr
        );

        // What the journal still has is shown, and not as all there was.
        for args in [&["history"][..], &["report"]] {
            let run = sandbox.ok(args);
            assert!(
                run.stderr.contains("warning: the journal ends at record 2")
                    && run.stderr.contains("records were lost"),
                "{args:?}: {}",
                run.stderr
            );
        }
        for args in [&["history", "--json"][..], &["report", "--json"]] {
            let shown: Value = serde_json::from_str(&sandbox.ok(args).stdout).unwrap();
            let warnings = shown["warnings"].as_array().unwrap();
            assert_eq!(warnings.len(), 1, "{args:?}: {shown}");
        }

        for args in [&["pause"][..], &["resume"], &["ledger", "verify"]] {
            let run = sandbox.run(args);
            assert_eq!(run.code, LEDGER, "{args:?} at cut {cut}: {}", run.stderr);
            assert!(
                run.stderr.contains("was acknowledged earlier"),
                "{}",
                run.stderr
            );
        }
        let run = sandbox.run(&["ledger", "accept-loss"]);
        assert_eq!(run.code, USAGE);
        assert!(run.stderr.contains("--confirm"), "{}", run.stderr);

        let mut after = sandbox.files();
        after.remove(&sandbox.state().join("lock"));
        let mut before = before;
        before.remove(&sandbox.state().join("lock"));
        assert_eq!(
            after, before,
            "a refused command changed a file (cut at {cut})"
        );
    }

    let run = sandbox.ok(&["ledger", "accept-loss", "--confirm"]);
    assert!(
        run.stdout.starts_with("accepted: record 3 is given up"),
        "{}",
        run.stdout
    );
    // The loss is on record, and everything works again.
    let journal = fs::read_to_string(sandbox.journal()).unwrap();
    assert!(journal.contains("\"kind\":\"ledger.rewound\""), "{journal}");
    assert_eq!(
        sandbox.ok(&["resume"]).stdout,
        "resumed (was paused: operator request)\n"
    );
    sandbox.ok(&["ledger", "verify"]);
    let run = sandbox.ok(&["ledger", "accept-loss", "--confirm"]);
    assert!(
        run.stdout.starts_with("nothing to accept"),
        "{}",
        run.stdout
    );

    // Even the whole journal can go missing without status claiming that
    // there never was a campaign.
    fs::write(sandbox.journal(), b"").unwrap();
    let run = sandbox.run(&["status"]);
    assert_eq!(run.code, LEDGER, "{}", run.stderr);
}

#[test]
fn a_damaged_journal_stops_every_command_and_is_left_alone() {
    let sandbox = Sandbox::new();
    sandbox.init();
    sandbox.ok(&["pause"]);
    let mut bytes = fs::read(sandbox.journal()).unwrap();
    bytes[120] ^= 0x01;
    fs::write(sandbox.journal(), &bytes).unwrap();
    let before = sandbox.files();

    for args in [
        &["status"][..],
        &["pause"],
        &["resume"],
        &["ledger", "verify"],
        &["ledger", "accept-loss"],
        &["ledger", "accept-loss", "--confirm"],
        &["init", "--campaign", "demo", "--mission", "x"],
    ] {
        let run = sandbox.run(args);
        assert_eq!(run.code, LEDGER, "{args:?}: {}", run.stderr);
        assert!(
            run.stderr.contains("the journal is corrupt at"),
            "{}",
            run.stderr
        );
        assert!(
            run.stderr.contains("journal-00000000000000000001.jsonl:0"),
            "{}",
            run.stderr
        );
    }
    let mut after = sandbox.files();
    after.remove(&sandbox.state().join("lock"));
    let mut before = before;
    before.remove(&sandbox.state().join("lock"));
    assert_eq!(after, before);
}

/// The variable that turns [`engine_stand_in`] from a test that does nothing
/// into a process that holds the run lock of the directory it names.
const HOLD_LOCK: &str = "TREADMILL_TEST_HOLD_LOCK";

/// With [`HOLD_LOCK`]: for how many milliseconds the lock is held.
const HOLD_LOCK_FOR: &str = "TREADMILL_TEST_HOLD_LOCK_FOR_MS";

/// Not a test of its own: [`a_running_engine_blocks_writers_but_not_status`]
/// starts this test binary again with [`HOLD_LOCK`] set, and this is what
/// the copy does. It stands in for a running engine: it takes the run lock,
/// says so, and holds it until its standard input ends.
#[test]
fn engine_stand_in() {
    let Some(state) = std::env::var_os(HOLD_LOCK) else {
        return;
    };
    let _lock = RunLock::try_acquire(Path::new(&state))
        .unwrap()
        .expect("free");
    println!("locked");
    // For a given time, or until standard input ends.
    if let Some(millis) = std::env::var(HOLD_LOCK_FOR)
        .ok()
        .and_then(|millis| millis.parse().ok())
    {
        std::thread::sleep(Duration::from_millis(millis));
        return;
    }
    let mut rest = Vec::new();
    let _ = std::io::stdin().read_to_end(&mut rest);
}

/// An engine that stays looks at a held campaign at every poll and holds
/// the lock for an instant. A command that needs the lock for a moment
/// itself waits that out, where it used to end as busy.
#[test]
fn a_command_waits_out_an_engine_that_only_looks_in() {
    let sandbox = Sandbox::new();
    sandbox.init();
    sandbox.ok(&["pause", "--reason", "a look at it"]);

    let mut engine = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "engine_stand_in", "--nocapture"])
        .env(HOLD_LOCK, sandbox.state())
        .env(HOLD_LOCK_FOR, "700")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut said = BufReader::new(engine.stdout.take().unwrap()).lines();
    assert!(
        said.by_ref().any(|line| line.unwrap().contains("locked")),
        "the stand-in for the engine did not take the lock"
    );

    let started = Instant::now();
    let resume = sandbox.run(&["resume"]);
    assert_eq!(resume.code, OK, "{}", resume.stderr);
    assert_eq!(resume.stdout, "resumed (was paused: a look at it)\n");
    assert!(started.elapsed() >= Duration::from_millis(400));
    engine.wait().unwrap();
    assert_eq!(sandbox.status_json()["state"]["status"]["state"], "active");
}

#[test]
fn a_running_engine_blocks_writers_but_not_status() {
    let sandbox = Sandbox::new();
    sandbox.init();

    // The engine is a process of its own, as in real use. Holding the lock
    // in this process instead would not do: an advisory lock belongs to the
    // open file, and every child that another test's thread forks holds a
    // copy of that file until it calls exec. Dropping the lock here would
    // then not always free it at once.
    let mut engine = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "engine_stand_in", "--nocapture"])
        .env(HOLD_LOCK, sandbox.state())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let engine_pid = engine.id();
    let mut said = BufReader::new(engine.stdout.take().unwrap()).lines();
    assert!(
        said.by_ref().any(|line| line.unwrap().contains("locked")),
        "the stand-in for the engine did not take the lock"
    );

    for args in [
        &["resume"][..],
        &["attach", "--repo", "."],
        &["doctor"],
        &["ledger", "accept-loss", "--confirm"],
    ] {
        let run = sandbox.run(args);
        assert_eq!(run.code, BUSY, "{args:?}: {}", run.stderr);
        assert!(
            run.stderr.contains(&format!("(process {engine_pid})")),
            "{}",
            run.stderr
        );
    }
    let status = sandbox.ok(&["status"]).stdout;
    assert!(
        status.contains(&format!("engine      running (process {engine_pid})\n")),
        "{status}"
    );
    assert!(!status.contains("request"), "{status}");
    sandbox.ok(&["ledger", "verify"]);

    // `pause` and `stop` cannot write to the ledger either. They leave
    // word for the engine instead, and the later word replaces the earlier.
    let records = sandbox.status_json()["ledger"]["records"].clone();
    let pause = sandbox.ok(&["pause", "--reason", "have a look"]).stdout;
    assert!(pause.contains("It was asked to pause"), "{pause}");
    let status = sandbox.ok(&["status"]).stdout;
    assert!(
        status.contains("request     to pause, not yet read by an engine: have a look\n"),
        "{status}"
    );
    let stop = sandbox.ok(&["stop"]).stdout;
    assert!(stop.contains("It was asked to stop"), "{stop}");
    let status = sandbox.status_json();
    assert_eq!(
        status["request"],
        json!({"action": "stop", "reason": "operator request"})
    );
    assert_eq!(status["ledger"]["records"], records);
    assert_eq!(status["state"]["status"]["state"], "active");

    // `resume` takes the word back, and has nothing else it may do.
    let resume = sandbox.ok(&["resume"]).stdout;
    assert!(resume.contains("is withdrawn"), "{resume}");
    assert_eq!(sandbox.status_json()["request"], Value::Null);
    assert_eq!(sandbox.run(&["resume"]).code, BUSY);

    // The engine ends, and with it the lock. Word that was left for it and
    // never read is taken for what it says by whoever comes next: here the
    // operator, who pauses the campaign directly.
    sandbox.ok(&["stop", "--reason", "too late"]);
    drop(engine.stdin.take());
    assert!(engine.wait().unwrap().success());
    let pause = sandbox.ok(&["pause", "--reason", "by hand"]).stdout;
    assert_eq!(pause, "paused: by hand\n");
    let status = sandbox.status_json();
    assert_eq!(status["request"], Value::Null);
    assert_eq!(status["state"]["status"]["reason"], "by hand");

    // A resume withdraws a request nobody read, also when the campaign is
    // not paused at all.
    sandbox.ok(&["resume"]);
    fs::create_dir_all(sandbox.state().join("control")).unwrap();
    fs::write(
        sandbox.state().join("control/request.json"),
        r#"{"action": "pause", "reason": "stale", "at": "2026-01-01T00:00:00Z"}"#,
    )
    .unwrap();
    let resume = sandbox.ok(&["resume"]).stdout;
    assert_eq!(
        resume,
        "already active; the request to pause that was waiting is withdrawn\n"
    );
    assert_eq!(sandbox.status_json()["request"], Value::Null);
}

/// `status` answers the question the whole design turns on: after whatever
/// happened, what does the engine do next?
#[test]
fn status_names_the_next_step_of_an_interrupted_iteration() {
    let sandbox = Sandbox::new();
    sandbox.init();
    let plan = Phase::Plan;
    let build = Phase::Build;
    sandbox.append(&[
        Event::IterationStarted { iter: 1 },
        Event::PhaseStarted {
            iter: 1,
            phase: plan,
            attempt: 1,
        },
        Event::StepIntent {
            iter: 1,
            key: "plan.write".into(),
            detail: json!({}),
        },
        Event::StepDone {
            iter: 1,
            key: "plan.write".into(),
            result: json!({"commit": "abc"}),
        },
        Event::PhaseFinished {
            iter: 1,
            phase: plan,
            outcome: PhaseOutcome::Passed,
        },
        Event::PhaseStarted {
            iter: 1,
            phase: build,
            attempt: 1,
        },
        Event::StepIntent {
            iter: 1,
            key: "build.push".into(),
            detail: json!({}),
        },
        // The engine dies here: a start without an end.
    ]);

    // To look is not to touch: the note of whoever held the lock last
    // stays as it was.
    let lock = sandbox.state().join("lock");
    fs::write(&lock, "4711\n").unwrap();
    sandbox.ok(&["status"]);
    assert_eq!(fs::read_to_string(&lock).unwrap(), "4711\n");
    fs::remove_file(&lock).unwrap();
    sandbox.ok(&["status"]);
    assert!(!lock.exists());

    let status = sandbox.ok(&["status"]).stdout;
    for expected in [
        "iteration   1, started 2026-12-11T00:00:00.000000Z\n",
        "  plan      passed after 1 attempt\n",
        "  build     running, attempt 1, since 2026-12-11T00:00:00.000000Z\n",
        "  experiment pending\n",
        "  feedback  pending\n",
        "  steps     1 done, 1 unconfirmed, 0 failed\n",
        "next        take over build of iteration 1 (attempt 2)\n",
    ] {
        assert!(
            status.contains(expected),
            "missing {expected:?} in:\n{status}"
        );
    }

    // Two more deaths in the same phase: the third attempt is the last.
    sandbox.append(&[
        Event::PhaseResumed {
            iter: 1,
            phase: build,
            attempt: 2,
            cause: "crash".into(),
        },
        Event::PhaseResumed {
            iter: 1,
            phase: build,
            attempt: 3,
            cause: "crash".into(),
        },
    ]);
    let status = sandbox.status_json();
    assert_eq!(
        status["next"],
        json!({"action": "fail_phase", "iter": 1, "phase": "build", "reason": "resume_limit"})
    );
    let history = sandbox.ok(&["history"]).stdout;
    assert!(history.contains("picked up again 2 times"), "{history}");

    // Close the iteration as the engine would, three times over, and the
    // circuit breaker asks for a halt.
    let failed = PhaseOutcome::Failed {
        reason: FailureKind::ResumeLimit,
        detail: String::new(),
    };
    sandbox.append(&[
        Event::PhaseFinished {
            iter: 1,
            phase: build,
            outcome: failed,
        },
        Event::PhaseSkipped {
            iter: 1,
            phase: Phase::Experiment,
            reason: "build failed".into(),
        },
        Event::PhaseStarted {
            iter: 1,
            phase: Phase::Feedback,
            attempt: 1,
        },
        Event::PhaseFinished {
            iter: 1,
            phase: Phase::Feedback,
            outcome: PhaseOutcome::Passed,
        },
        Event::IterationFinished {
            iter: 1,
            outcome: IterationOutcome::Abandoned,
        },
    ]);
    for iter in 2..=3 {
        sandbox.append(&[
            Event::IterationStarted { iter },
            Event::PhaseStarted {
                iter,
                phase: plan,
                attempt: 1,
            },
            Event::PhaseFinished {
                iter,
                phase: plan,
                outcome: PhaseOutcome::Failed {
                    reason: FailureKind::GateFailed,
                    detail: "lint".into(),
                },
            },
            Event::PhaseSkipped {
                iter,
                phase: build,
                reason: "plan failed".into(),
            },
            Event::PhaseSkipped {
                iter,
                phase: Phase::Experiment,
                reason: "plan failed".into(),
            },
            Event::PhaseStarted {
                iter,
                phase: Phase::Feedback,
                attempt: 1,
            },
            Event::PhaseFinished {
                iter,
                phase: Phase::Feedback,
                outcome: PhaseOutcome::Passed,
            },
            Event::IterationFinished {
                iter,
                outcome: IterationOutcome::Abandoned,
            },
        ]);
    }
    let status = sandbox.ok(&["status"]).stdout;
    assert!(
        status
            .contains("finished    3 iterations: 0 merged, 0 rejected, 3 abandoned, 0 escalated\n"),
        "{status}"
    );
    assert!(
        status.contains("breaker     3 failed iterations in a row\n"),
        "{status}"
    );
    assert!(
        status.contains("next        halt (circuit breaker, after 3 failed iterations in a row)\n"),
        "{status}"
    );

    // Halted campaigns cannot be paused, only resumed, and come back on
    // probation.
    sandbox.append(&[Event::CampaignHalted {
        reason: treadmill_core::HaltReason::Breaker {
            consecutive_failures: 3,
        },
    }]);
    let run = sandbox.run(&["pause"]);
    assert_eq!(run.code, NOT_ALLOWED);
    assert!(
        run.stderr.contains("the campaign is halted"),
        "{}",
        run.stderr
    );
    let run = sandbox.ok(&["resume"]);
    assert!(
        run.stdout.contains("was halted: circuit breaker"),
        "{}",
        run.stdout
    );
    assert!(run.stdout.contains("on probation"), "{}", run.stdout);
    let status = sandbox.status_json();
    assert_eq!(
        status["state"]["breaker"],
        json!({"consecutive_failures": 0, "probation": true, "backoff_due": false})
    );
    assert_eq!(
        status["next"],
        json!({"action": "start_iteration", "iter": 4})
    );
}

/// The unit files that ship with the engine call it the way it is called
/// here: the campaign's name in the environment, the state under the
/// directory systemd hands over.
#[test]
fn the_shipped_units_call_commands_that_exist_and_find_the_campaign() {
    let sandbox = Sandbox::new();
    let root = sandbox.dir.path().to_str().unwrap();
    let named = [("STATE_DIRECTORY", root), ("TREADMILL_CAMPAIGN", "demo")];
    // The unit that runs every campaign names none.
    let unnamed = [("STATE_DIRECTORY", root)];
    let made = sandbox.run_with(&named, &["init", "--mission", "m"]);
    assert_eq!(made.code, OK, "{}", made.stderr);
    assert!(sandbox.dir.path().join("demo/ledger").is_dir());

    let units = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../packaging/systemd");
    let mut seen = Vec::new();
    for kind in ["system", "user"] {
        for name in [
            "treadmill@.service",
            "treadmill-run@.service",
            "treadmill-run-all.service",
            "treadmill-watchdog@.service",
        ] {
            let text = fs::read_to_string(units.join(kind).join(name)).unwrap();
            let template = name.contains('@');
            assert_eq!(
                text.contains("\nEnvironment=TREADMILL_CAMPAIGN=%i\n"),
                template,
                "{kind}/{name}"
            );
            assert_eq!(text.contains("%i"), template, "{kind}/{name}");
            let env = if template { &named[..] } else { &unnamed };
            let commands: Vec<&str> = text
                .lines()
                .filter_map(|line| line.strip_prefix("ExecStart=/usr/bin/treadmill "))
                .collect();
            assert_eq!(commands.len(), 1, "{kind}/{name}");
            let args: Vec<&str> = commands[0].split_whitespace().collect();
            let run = sandbox.run_with(env, &args);
            // A campaign that is attached to no repository cannot tick, and
            // says so. What matters here is that the command was understood
            // and the campaign found.
            let expected = if args[0] == "watchdog" {
                OK
            } else {
                NOT_ALLOWED
            };
            assert_eq!(run.code, expected, "{kind}/{name}: {}", run.stderr);
            seen.push(args[0].to_owned());
            // The engine that stays needs no timer. It tells its manager
            // how it is, and the unit has to say that it will.
            if args[0] == "run" {
                assert!(text.contains("\nType=notify\n"), "{kind}/{name}");
                assert!(text.contains("\nWatchdogSec="), "{kind}/{name}");
                continue;
            }
            // Every timer starts a service that is there.
            let timer = name.replace(".service", ".timer");
            let timer = fs::read_to_string(units.join(kind).join(&timer)).unwrap();
            assert!(
                timer.contains("\n[Install]\nWantedBy=timers.target\n"),
                "{kind}/{name}"
            );
        }
    }
    assert_eq!(
        seen,
        [
            "tick", "run", "run", "watchdog", "tick", "run", "run", "watchdog"
        ]
    );
}

#[test]
fn the_version_is_printed() {
    let sandbox = Sandbox::new();
    let run = sandbox.run_with(&[], &["--version"]);
    assert_eq!(run.code, OK);
    assert_eq!(
        run.stdout,
        format!("treadmill {}\n", env!("CARGO_PKG_VERSION"))
    );
}

/// The names of the commands that `--help` lists.
fn listed_commands(sandbox: &Sandbox) -> Vec<String> {
    let help = sandbox.run_with(&[], &["--help"]);
    assert_eq!(help.code, OK);
    let names: Vec<String> = help
        .stdout
        .lines()
        .skip_while(|line| *line != "Commands:")
        .skip(1)
        .take_while(|line| !line.is_empty())
        .filter_map(|line| line.split_whitespace().next())
        .filter(|name| *name != "help")
        .map(str::to_owned)
        .collect();
    assert!(names.iter().any(|name| name == "tick"), "{names:?}");
    names
}

#[test]
fn completions_know_every_command_and_need_no_campaign() {
    let sandbox = Sandbox::new();
    let commands = listed_commands(&sandbox);
    for shell in ["bash", "zsh", "fish"] {
        let run = sandbox.run_with(&[], &["completions", shell]);
        assert_eq!(run.code, OK, "{shell}: {}", run.stderr);
        for command in &commands {
            assert!(run.stdout.contains(command), "{shell}: {command}");
        }
        assert!(!run.stdout.contains("man-pages\\ "), "{shell}");
    }
    let unknown = sandbox.run_with(&[], &["completions", "tcsh"]);
    assert_eq!(unknown.code, USAGE);
    assert!(!sandbox.state().exists());
}

#[test]
fn a_manual_page_is_written_for_every_listed_command() {
    let sandbox = Sandbox::new();
    let commands = listed_commands(&sandbox);
    // It is for whoever makes a package, and not listed.
    assert!(!commands.iter().any(|name| name == "man-pages"));

    let pages = sandbox.dir.path().join("pages");
    let args = ["man-pages", pages.to_str().unwrap()];
    // Nothing is made up: a directory that is not there is an error.
    let absent = sandbox.run_with(&[], &args);
    assert_eq!(absent.code, FAILURE);
    assert!(absent.stderr.contains("pages"), "{}", absent.stderr);

    fs::create_dir(&pages).unwrap();
    let run = sandbox.run_with(&[], &args);
    assert_eq!(run.code, OK, "{}", run.stderr);
    assert!(pages.join("treadmill.1").is_file());
    for command in &commands {
        let page = fs::read_to_string(pages.join(format!("treadmill-{command}.1"))).unwrap();
        assert!(page.contains(".SH SYNOPSIS"), "{command}");
    }
    assert!(!pages.join("treadmill-man-pages.1").exists());
}

// ---------------------------------------------------------------------------
// Configuration and gates. These commands need no campaign.
// ---------------------------------------------------------------------------

/// A repository-like directory with a `treadmill.toml`.
struct Project {
    dir: tempfile::TempDir,
}

impl Project {
    fn new(config: &str) -> Self {
        let project = Self {
            dir: tempfile::tempdir().unwrap(),
        };
        fs::write(project.config(), config).unwrap();
        fs::create_dir(project.tree()).unwrap();
        project
    }

    fn config(&self) -> PathBuf {
        self.dir.path().join("treadmill.toml")
    }

    /// A working tree apart from the directory of the configuration.
    fn tree(&self) -> PathBuf {
        self.dir.path().join("tree")
    }

    fn out(&self) -> PathBuf {
        self.dir.path().join("out")
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_treadmill"));
        command
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap())
            .env("TREADMILL_CONFIG", self.config())
            .args(args);
        command
    }

    fn run(&self, args: &[&str]) -> Run {
        let output = self.command(args).output().unwrap();
        Run {
            code: output.status.code().expect("not killed by a signal"),
            stdout: String::from_utf8(output.stdout).unwrap(),
            stderr: String::from_utf8(output.stderr).unwrap(),
        }
    }

    /// `gate run` with the output kept inside the project directory.
    fn gate_run(&self, args: &[&str]) -> Run {
        let out = self.out();
        let mut all = vec!["gate", "run", "--out-dir", out.to_str().unwrap()];
        all.extend_from_slice(args);
        self.run(&all)
    }
}

const GATES: &str = r#"
version = 1

[campaign]
name = "demo"

[budget.daily]
cost_usd = 30
iterations = 40

[[gate]]
name = "build"
run = "echo compiling; pwd -P > where-it-ran"

[[gate]]
name = "test"
run = "echo 'test api::lists ... FAILED' >&2; exit 101"

[[gate]]
name = "lint"
run = "touch lint-ran"

[[gate]]
name = "slow"
run = "true"
stage = "experiment"
required = false
"#;

#[test]
fn a_good_configuration_is_summarized() {
    let project = Project::new(GATES);
    let run = project.run(&["config", "check"]);
    assert_eq!(run.code, OK, "{}", run.stderr);
    assert!(run.stdout.contains("treadmill.toml: ok"), "{}", run.stdout);
    assert!(run.stdout.contains("campaign    demo"), "{}", run.stdout);
    assert!(
        run.stdout
            .contains("gates       4: build, test, lint, slow (experiment, optional)"),
        "{}",
        run.stdout
    );
    assert!(
        run.stdout
            .contains("budget      daily: cost $30.00, 40 iterations"),
        "{}",
        run.stdout
    );
    assert!(
        run.stdout.contains(
            "merge       mode review; left to a person above 800 lines or 40 files; dependency \
             files: review\n"
        ),
        "{}",
        run.stdout
    );
    assert_eq!(run.stderr, "");

    // What the campaign chose about merging shows up the way it was read.
    let project = Project::new(&format!(
        "{GATES}\n[merge]\nmode = \"auto\"\nmax_changed_lines = 120\nmax_changed_files = 6\n\
         dependencies = \"deny\"\n"
    ));
    let run = project.run(&["config", "check"]);
    assert_eq!(run.code, OK, "{}", run.stderr);
    assert!(
        run.stdout.contains(
            "merge       mode auto; left to a person above 120 lines or 6 files; dependency \
             files: deny\n"
        ),
        "{}",
        run.stdout
    );

    // A choice that is none is refused with the three there are.
    let project = Project::new(&format!("{GATES}\n[merge]\ndependencies = \"maybe\"\n"));
    let run = project.run(&["config", "check"]);
    assert_eq!(run.code, USAGE, "{}", run.stdout);
    assert!(
        run.stderr.contains("merge.dependencies")
            && run.stderr.contains("use \"allow\", \"review\" or \"deny\""),
        "{}",
        run.stderr
    );
}

#[test]
fn a_configuration_without_gates_or_budgets_passes_with_warnings() {
    let project = Project::new("version = 1\n[campaign]\nname = \"demo\"\n");
    let run = project.run(&["config", "check"]);
    assert_eq!(run.code, OK, "{}", run.stderr);
    assert!(run.stdout.contains("gates       none"), "{}", run.stdout);
    assert!(
        run.stdout.contains("budget      no limits"),
        "{}",
        run.stdout
    );
    assert!(run.stdout.contains("executors   none"), "{}", run.stdout);
    assert!(!run.stdout.contains("phases"), "{}", run.stdout);
    assert!(
        run.stderr.contains("warning: no required gate is defined"),
        "{}",
        run.stderr
    );
    assert!(
        run.stderr.contains("warning: no budget is set"),
        "{}",
        run.stderr
    );
}

#[test]
fn the_summary_says_what_each_executor_runs_and_which_phase_uses_it() {
    let project = Project::new(
        r#"
version = 1

[campaign]
name = "demo"

[executor.cloud]
preset = "claude-code"

[executor.local]
kind = "command"
argv = ["./agent.sh", "--note", "two words", "{prompt_file}"]
prompt_via = "file"
timeout = "20m"
env_allow = ["AGENT_HOME"]

[phase.plan]
executor = "cloud"
[phase.build]
executor = "local"
[phase.feedback]
executor = "cloud"
"#,
    );
    let run = project.run(&["config", "check"]);
    assert_eq!(run.code, OK, "{}", run.stderr);
    assert!(
        run.stdout.contains(
            "executors   cloud: preset claude-code v1, runs `claude -p --output-format \
             stream-json --verbose --permission-mode acceptEdits`, prompt by stdin, usage \
             from claude-json, at most 45m and 15m of silence, also sees ANTHROPIC_API_KEY\n"
        ),
        "{}",
        run.stdout
    );
    assert!(
        run.stdout.contains(
            "            local: runs `./agent.sh --note \"two words\" {prompt_file}`, prompt \
             by file, usage from nothing (time only), at most 20m, also sees AGENT_HOME\n"
        ),
        "{}",
        run.stdout
    );
    assert!(
        run.stdout
            .contains("phases      plan: cloud, build: local, feedback: cloud\n"),
        "{}",
        run.stdout
    );
}

#[test]
fn limits_that_cannot_see_an_executor_are_pointed_out() {
    let project = Project::new(
        r#"
version = 1

[campaign]
name = "demo"

[budget.daily]
cost_usd = 20

[budget.phase.build]
tokens = 2000000

[[gate]]
name = "test"
run = "true"

[executor.script]
kind = "command"
argv = ["./agent.sh"]

[executor.codex]
preset = "codex"

[executor.claude]
preset = "claude-code"

[executor.spare]
kind = "command"
argv = ["./other.sh"]

[phase.plan]
executor = "claude"
[phase.build]
executor = "codex"
[phase.feedback]
executor = "script"
"#,
    );
    let run = project.run(&["config", "check"]);
    assert_eq!(run.code, OK, "{}", run.stderr);
    let warnings: Vec<&str> = run.stderr.lines().collect();
    assert_eq!(
        warnings,
        [
            // In name order. Claude Code reports both and is not mentioned.
            "treadmill: warning: the cost limits do not see what the executor codex spends: with \
             usage_parser = \"codex-jsonl\" its calls report no cost",
            "treadmill: warning: the token limits do not see what the executor script uses: with \
             usage_parser = \"none\" its calls report no tokens",
            "treadmill: warning: the cost limits do not see what the executor script spends: with \
             usage_parser = \"none\" its calls report no cost",
            "treadmill: warning: no phase uses the executor spare",
        ],
        "{}",
        run.stderr
    );

    // Without such limits there is nothing to point out.
    let project = Project::new(
        "version = 1\n[campaign]\nname = \"demo\"\n[budget.daily]\nwall_clock = \"8h\"\n\
         [[gate]]\nname = \"test\"\nrun = \"true\"\n\
         [executor.script]\nkind = \"command\"\nargv = [\"./agent.sh\"]\n",
    );
    let run = project.run(&["config", "check"]);
    assert_eq!(run.code, OK, "{}", run.stderr);
    assert_eq!(run.stderr, "");
}

#[test]
fn a_bad_configuration_is_refused_with_every_problem_named() {
    let project = Project::new(
        "version = 1\n[campaign]\nname = \"Demo\"\n[budget.daily]\ntokens = 0\n\
         [[gate]]\nname = \"a\"\nrun = \"true\"\ntimeout = \"10\"\n",
    );
    for args in [
        &["config", "check"][..],
        &["gate", "list"],
        &["gate", "run"],
    ] {
        let run = project.run(args);
        assert_eq!(run.code, USAGE, "{args:?}: {}", run.stderr);
        assert_eq!(run.stdout, "", "{args:?}");
        for needle in [
            "cannot be used",
            "campaign.name: \"Demo\" is not a valid name",
            "budget.daily.tokens: must be greater than 0",
            "gate[0].timeout: \"10\" has no unit",
        ] {
            assert!(run.stderr.contains(needle), "{args:?}: {}", run.stderr);
        }
    }
}

#[test]
fn a_typo_in_a_key_and_a_missing_file_are_usage_errors() {
    let project = Project::new("version = 1\n[campaign]\nname = \"demo\"\nnmae = 3\n");
    let run = project.run(&["config", "check"]);
    assert_eq!(run.code, USAGE);
    assert!(
        run.stderr.contains("unknown field `nmae`"),
        "{}",
        run.stderr
    );
    assert!(run.stderr.contains("line 4"), "{}", run.stderr);

    let missing = project.dir.path().join("elsewhere.toml");
    let run = project.run(&["config", "check", "--config", missing.to_str().unwrap()]);
    assert_eq!(run.code, USAGE);
    assert!(
        run.stderr.contains("cannot read the configuration"),
        "{}",
        run.stderr
    );
    // The cause is part of the message; it is not repeated below it.
    assert_eq!(run.stderr.lines().count(), 1, "{}", run.stderr);
}

#[test]
fn a_credential_in_the_configuration_is_refused_without_being_echoed() {
    // Put together here so that this file does not look like it holds one.
    let token = format!("ghp_{}", "a1B2c3D4".repeat(5));
    let project = Project::new(&format!(
        "version = 1\n[campaign]\nname = \"demo\"\n\
         [[gate]]\nname = \"push\"\nrun = \"git push https://x:{token}@example.test/r\"\n"
    ));
    let run = project.run(&["config", "check"]);
    assert_eq!(run.code, USAGE);
    assert!(
        run.stderr
            .contains("gate[0].run: looks like a GitHub token"),
        "{}",
        run.stderr
    );
    assert!(!run.stderr.contains(&token));
    assert!(!run.stdout.contains(&token));
}

#[test]
fn the_gates_are_listed_for_people_and_for_programs() {
    let project = Project::new(GATES);
    let run = project.run(&["gate", "list"]);
    assert_eq!(run.code, OK, "{}", run.stderr);
    let lines: Vec<&str> = run.stdout.lines().collect();
    assert_eq!(lines.len(), 5, "{}", run.stdout);
    assert!(lines[0].starts_with("NAME "), "{}", lines[0]);
    assert!(lines[1].starts_with("build  build "), "{}", lines[1]);
    assert!(
        lines[4].starts_with("slow   experiment  no "),
        "{}",
        lines[4]
    );

    let run = project.run(&["gate", "list", "--json"]);
    let gates: Value = serde_json::from_str(&run.stdout).unwrap();
    assert_eq!(gates.as_array().unwrap().len(), 4);
    assert_eq!(
        gates[3],
        json!({
            "name": "slow",
            "run": "true",
            "stage": "experiment",
            "required": false,
            "timeout_ms": 600_000,
            "idle_timeout_ms": null,
            "retries": 0,
            "parallel": false,
            "max_output_bytes": 268_435_456,
        })
    );
}

#[test]
fn a_failing_gate_fails_the_run_and_shows_why() {
    let project = Project::new(GATES);
    let run = project.gate_run(&[]);

    assert_eq!(run.code, FAILURE, "{}", run.stderr);
    let lines: Vec<&str> = run.stdout.lines().collect();
    assert!(lines[0].starts_with("build  passed "), "{}", run.stdout);
    assert!(
        lines[1].starts_with("test   FAILED   exited with code 101, "),
        "{}",
        run.stdout
    );
    assert!(
        lines[2].starts_with("lint   not run  the required gate \"test\" failed"),
        "{}",
        run.stdout
    );
    assert!(
        run.stdout
            .contains("--- test: the end of its stderr ---\ntest api::lists ... FAILED\n"),
        "{}",
        run.stdout
    );
    assert!(
        run.stdout
            .contains("verdict  fail: test failed; lint not run"),
        "{}",
        run.stdout
    );
    assert!(run.stdout.contains("failure  "), "{}", run.stdout);
    assert_eq!(
        run.stderr,
        "treadmill: the gates did not pass: test failed; lint not run\n"
    );

    // The full output is in the files.
    assert_eq!(
        fs::read_to_string(project.out().join("build.1.stdout")).unwrap(),
        "compiling\n"
    );
    assert_eq!(
        fs::read_to_string(project.out().join("test.1.stderr")).unwrap(),
        "test api::lists ... FAILED\n"
    );
    // The gate after the failure did not run.
    assert!(!project.dir.path().join("lint-ran").exists());
}

#[test]
fn chosen_gates_run_in_configuration_order_and_can_pass() {
    let project = Project::new(GATES);
    let run = project.gate_run(&["lint", "build"]);
    assert_eq!(run.code, OK, "{}", run.stderr);
    let lines: Vec<&str> = run.stdout.lines().collect();
    assert!(lines[0].starts_with("build  passed"), "{}", run.stdout);
    assert!(lines[1].starts_with("lint   passed"), "{}", run.stdout);
    assert!(run.stdout.contains("verdict  pass\n"), "{}", run.stdout);
    assert_eq!(run.stderr, "");

    // Without --workdir the gates run where the configuration file is.
    let ran_in = fs::read_to_string(project.dir.path().join("where-it-ran")).unwrap();
    assert_eq!(
        Path::new(ran_in.trim_end()),
        fs::canonicalize(project.dir.path()).unwrap()
    );

    let run = project.gate_run(&["nope"]);
    assert_eq!(run.code, USAGE);
    assert_eq!(
        run.stderr,
        "treadmill: there is no gate named \"nope\"; the gates are: build, test, lint, slow\n"
    );
}

#[test]
fn the_working_tree_the_stage_and_keep_going_can_be_chosen() {
    let project = Project::new(GATES);
    let tree = project.tree();
    let run = project.gate_run(&[
        "--workdir",
        tree.to_str().unwrap(),
        "--stage",
        "build",
        "--keep-going",
        "--json",
    ]);
    assert_eq!(run.code, FAILURE, "{}", run.stderr);
    let output: Value = serde_json::from_str(&run.stdout).unwrap();
    let results = output["report"]["results"].as_array().unwrap();
    // The build stage leaves out the experiment-only gate.
    let summary: Vec<(&str, &str)> = results
        .iter()
        .map(|result| {
            (
                result["name"].as_str().unwrap(),
                result["status"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        summary,
        [("build", "passed"), ("test", "failed"), ("lint", "passed")]
    );
    assert_eq!(output["report"]["verdict"]["verdict"], "fail");
    assert_eq!(output["report"]["verdict"]["not_run"], json!([]));
    assert_eq!(output["workdir"], json!(tree));
    // The gates ran in the chosen tree.
    assert!(tree.join("lint-ran").exists());
    assert_eq!(
        Path::new(
            fs::read_to_string(tree.join("where-it-ran"))
                .unwrap()
                .trim_end()
        ),
        fs::canonicalize(&tree).unwrap()
    );
}

#[test]
fn a_time_limit_stops_a_run_and_bad_options_are_usage_errors() {
    let project = Project::new(
        "version = 1\n[campaign]\nname = \"demo\"\n\
         [[gate]]\nname = \"forever\"\nrun = \"sleep 600\"\n",
    );
    let started = Instant::now();
    let run = project.gate_run(&["--time-limit", "300ms"]);
    assert!(started.elapsed() < Duration::from_secs(60));
    assert_eq!(run.code, FAILURE, "{}", run.stderr);
    assert!(
        run.stdout.contains("forever  FAILED   timed out after 0."),
        "{}",
        run.stdout
    );

    for bad in ["10", "0s", "soon"] {
        let run = project.gate_run(&["--time-limit", bad]);
        assert_eq!(run.code, USAGE, "{bad}: {}", run.stderr);
        assert!(run.stderr.contains("--time-limit: "), "{}", run.stderr);
    }

    let missing = project.dir.path().join("no-such-tree");
    let run = project.gate_run(&["--workdir", missing.to_str().unwrap()]);
    assert_eq!(run.code, USAGE, "{}", run.stderr);
    assert!(run.stderr.contains("is not a directory"), "{}", run.stderr);

    let empty = Project::new("version = 1\n[campaign]\nname = \"demo\"\n");
    let run = empty.gate_run(&[]);
    assert_eq!(run.code, USAGE);
    assert!(run.stderr.contains("defines no gates"), "{}", run.stderr);
}

#[test]
fn without_an_output_directory_a_fresh_private_one_is_made() {
    use std::os::unix::fs::PermissionsExt;

    let project = Project::new(
        "version = 1\n[campaign]\nname = \"demo\"\n[[gate]]\nname = \"hello\"\nrun = \"echo hi\"\n",
    );
    let run = project.run(&["gate", "run"]);
    assert_eq!(run.code, OK, "{}", run.stderr);
    let dir = run
        .stdout
        .lines()
        .find_map(|line| line.strip_prefix("output   "))
        .map(PathBuf::from)
        .unwrap();
    assert_eq!(
        fs::read_to_string(dir.join("hello.1.stdout")).unwrap(),
        "hi\n"
    );
    let mode = fs::metadata(&dir).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o700, "{mode:o}");
    fs::remove_dir_all(dir).unwrap();
}

/// True while the process runs code; a zombie does not count.
fn is_running(pid: u32) -> bool {
    let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false;
    };
    let state = stat
        .rfind(')')
        .and_then(|end| stat[end + 1..].split_ascii_whitespace().next());
    !matches!(state, Some("Z" | "X") | None)
}

#[test]
fn an_interrupt_ends_the_gates_before_the_command_exits() {
    let project = Project::new(
        "version = 1\n[campaign]\nname = \"demo\"\n\
         [[gate]]\nname = \"long\"\nrun = \"sleep 600 & echo $! > helper.pid; echo $$ > gate.pid; touch ready; wait\"\n\
         [[gate]]\nname = \"after\"\nrun = \"touch after-ran\"\n",
    );
    let out = project.out();
    let child = project
        .command(&["gate", "run", "--out-dir", out.to_str().unwrap()])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let started = Instant::now();
    let ready = project.dir.path().join("ready");
    while !ready.exists() {
        assert!(started.elapsed() < Duration::from_secs(60), "never ready");
        std::thread::sleep(Duration::from_millis(5));
    }
    let pid_in = |file: &str| -> u32 {
        fs::read_to_string(project.dir.path().join(file))
            .unwrap()
            .trim()
            .parse()
            .unwrap()
    };
    let (gate, helper) = (pid_in("gate.pid"), pid_in("helper.pid"));
    assert!(is_running(gate) && is_running(helper));

    // What a terminal does on Ctrl-C, sent to the command alone: the gate
    // is in a process group of its own and does not get the signal.
    let status = Command::new("kill")
        .args(["-INT", &child.id().to_string()])
        .status()
        .unwrap();
    assert!(status.success());

    let output = child.wait_with_output().unwrap();
    assert!(started.elapsed() < Duration::from_secs(60));
    assert_eq!(output.status.code(), Some(FAILURE));
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert_eq!(stderr, "treadmill: interrupted before the gates finished\n");
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains("long   not run  cancelled"), "{stdout}");
    assert!(
        stdout.contains("after  not run  the run was cancelled"),
        "{stdout}"
    );

    // By the time the command has exited, nothing it started is running.
    assert!(!is_running(gate), "the gate's shell survived");
    assert!(!is_running(helper), "the gate's helper survived");
    assert!(!project.dir.path().join("after-ran").exists());
}

#[test]
fn gate_and_config_commands_ignore_the_campaign_location() {
    // No state directory, no campaign name, no HOME: these commands work
    // on the configuration file alone.
    let project = Project::new(GATES);
    let run = project.run(&["gate", "list"]);
    assert_eq!(run.code, OK, "{}", run.stderr);
    // A command that does need a campaign still says so.
    let run = project.run(&["status"]);
    assert_eq!(run.code, USAGE);
    assert!(run.stderr.contains("which campaign?"), "{}", run.stderr);
}

#[test]
fn the_configuration_of_this_repository_is_accepted() {
    // The file at the root is the example the documentation points to, and
    // what `treadmill gate run` uses on this repository itself. It must keep
    // passing as the format grows.
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let config = root.join("treadmill.toml");
    let project = Project::new("");
    let run = project.run(&["config", "check", "--config", config.to_str().unwrap()]);
    assert_eq!(run.code, OK, "{}", run.stderr);

    let run = project.run(&[
        "gate",
        "list",
        "--json",
        "--config",
        config.to_str().unwrap(),
    ]);
    assert_eq!(run.code, OK, "{}", run.stderr);
    let gates: Value = serde_json::from_str(&run.stdout).unwrap();
    let names: Vec<&str> = gates
        .as_array()
        .unwrap()
        .iter()
        .map(|gate| gate["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["fmt", "clippy", "test", "doc"]);
}

// ---------------------------------------------------------------------------
// Experiments and metrics
// ---------------------------------------------------------------------------

/// A campaign that measures: an experiment that counts the lines of
/// `notes.txt` in the tree three times over, and one that fails unless the
/// tree holds `bench.ok`.
const MEASURES: &str = r#"
version = 1

[campaign]
name = "demo"

[[gate]]
name = "build"
run = "true"

[[experiment]]
name = "size"
run = """
lines=$(wc -l < notes.txt | tr -d ' ')
echo "counted $lines lines in trial $TREADMILL_TRIAL"
printf '{"lines": %s, "trial": %s}' "$lines" "$TREADMILL_TRIAL" > "$TREADMILL_OUT/metrics.json"
"""
trials = 3
timeout = "1m"

[[experiment]]
name = "bench"
run = """
if [ ! -f bench.ok ]; then echo 'bench: no build to measure' >&2; exit 2; fi
printf '{"ms": 120}' > "$TREADMILL_OUT/metrics.json"
"""

[[experiment]]
name = "spare"
run = "true"

[[metric]]
name = "size.lines"
direction = "down"
aggregate = "max"
ratchet = true
tolerance = 2
at_most = 5

[[metric]]
name = "size.trial"
direction = "up"
aggregate = "median"

[[metric]]
name = "bench.ms"
direction = "down"
ratchet = true
"#;

impl Project {
    /// A project that measures, with `lines` lines of notes in its tree.
    fn measuring(lines: usize, bench: bool) -> Self {
        let project = Self::new(MEASURES);
        fs::write(project.tree().join("notes.txt"), "a note\n".repeat(lines)).unwrap();
        if bench {
            fs::write(project.tree().join("bench.ok"), "").unwrap();
        }
        project
    }

    /// `experiment run` on the tree, with the output kept inside the
    /// project directory.
    fn experiment_run(&self, args: &[&str]) -> Run {
        let (out, tree) = (self.out(), self.tree());
        let mut all = vec![
            "experiment",
            "run",
            "--out-dir",
            out.to_str().unwrap(),
            "--workdir",
            tree.to_str().unwrap(),
        ];
        all.extend_from_slice(args);
        self.run(&all)
    }
}

#[test]
fn experiments_and_metrics_are_summarized_with_what_is_asked_of_them() {
    let project = Project::new(MEASURES);
    let run = project.run(&["config", "check"]);
    assert_eq!(run.code, OK, "{}", run.stderr);
    assert!(
        run.stdout.contains(
            "experiments size: 3 trials, at most 1m each, numbers from metrics.json\n            \
             bench: 1 trial, at most 10m each, numbers from metrics.json\n            \
             spare: 1 trial, at most 10m each, numbers from metrics.json\n"
        ),
        "{}",
        run.stdout
    );
    assert!(
        run.stdout.contains(
            "metrics     size.lines: max of 3 trials, lower is better, may not rise by more than \
             2, at most 5\n            \
             size.trial: median of 3 trials, higher is better; written down, decides nothing\n            \
             bench.ms: lower is better, may not rise\n"
        ),
        "{}",
        run.stdout
    );
    assert!(
        run.stderr.contains(
            "warning: no metric reads the experiment spare, so a campaign does not run it\n"
        ),
        "{}",
        run.stderr
    );
    assert!(!run.stderr.contains("experiment size"), "{}", run.stderr);

    // A campaign that measures nothing shows neither row.
    let plain = Project::new(GATES);
    let run = plain.run(&["config", "check"]);
    assert!(!run.stdout.contains("experiments"), "{}", run.stdout);
    assert!(!run.stdout.contains("metrics"), "{}", run.stdout);

    // What is wrong with a metric is said the way everything else is.
    let broken = Project::new(&MEASURES.replace("name = \"bench.ms\"", "name = \"ghost.ms\""));
    let run = broken.run(&["config", "check"]);
    assert_eq!(run.code, USAGE, "{}", run.stdout);
    assert!(run.stderr.contains("ghost"), "{}", run.stderr);
}

#[test]
fn the_experiments_a_campaign_would_run_show_what_it_would_measure() {
    let project = Project::measuring(4, true);
    let run = project.experiment_run(&[]);
    assert_eq!(run.code, OK, "{}{}", run.stdout, run.stderr);
    assert_eq!(run.stderr, "");
    let lines: Vec<&str> = run.stdout.lines().collect();
    // The experiment no metric reads is left out, as in a campaign.
    assert!(
        lines[0].starts_with("size   trial 1    ok       2 numbers, "),
        "{}",
        run.stdout
    );
    assert!(
        lines[2].starts_with("size   trial 3    ok       2 numbers, "),
        "{}",
        run.stdout
    );
    assert!(
        lines[3].starts_with("bench  trial 1    ok       1 number, "),
        "{}",
        run.stdout
    );
    assert_eq!(lines[4], "");
    assert_eq!(
        &lines[5..8],
        [
            "size.lines  4           lower is better, may not rise by more than 2, at most 5",
            "size.trial  2           higher is better; written down, decides nothing",
            "bench.ms    120         lower is better, may not rise",
        ],
        "{}",
        run.stdout
    );
    assert!(run.stdout.contains("\ntook     "), "{}", run.stdout);
    assert!(
        run.stdout
            .ends_with(&format!("output   {}\n", project.out().display())),
        "{}",
        run.stdout
    );
    // What each trial printed and reported is kept.
    assert_eq!(
        fs::read_to_string(project.out().join("size.2.stdout")).unwrap(),
        "counted 4 lines in trial 2\n"
    );
    assert!(project.out().join("size/3/metrics.json").is_file());
    assert!(!project.out().join("spare").exists());
    // Nothing was written into the tree.
    let mut left: Vec<_> = fs::read_dir(project.tree())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    left.sort();
    assert_eq!(left, ["bench.ok", "notes.txt"]);
}

#[test]
fn a_metric_without_a_value_or_outside_its_bounds_fails_the_run() {
    // Too many notes for the bound, and nothing for the bench to measure.
    let project = Project::measuring(7, false);
    let run = project.experiment_run(&[]);
    assert_eq!(run.code, FAILURE, "{}", run.stdout);
    assert!(
        run.stdout
            .contains("bench  trial 1    NOTHING  the command exited with code 2, "),
        "{}",
        run.stdout
    );
    assert!(
        run.stdout.contains(
            "--- bench, trial 1: the end of its stderr ---\nbench: no build to measure\n"
        ),
        "{}",
        run.stdout
    );
    assert!(
        run.stdout.contains(
            "size.lines  7           lower is better, may not rise by more than 2, at most 5  \
             <- is 7, above the most allowed, 5\n"
        ),
        "{}",
        run.stdout
    );
    assert!(
        run.stdout.contains(
            "bench.ms    no value    lower is better, may not rise  <- the experiment bench gave \
             nothing: the command exited with code 2\n"
        ),
        "{}",
        run.stdout
    );
    assert_eq!(
        run.stderr,
        "treadmill: the experiments did not give what a campaign needs: size.lines is 7, above \
         the most allowed, 5; bench.ms has no value\n"
    );

    // As JSON, with the whole report.
    let run = project.experiment_run(&["--json"]);
    assert_eq!(run.code, FAILURE, "{}", run.stdout);
    let output: Value = serde_json::from_str(&run.stdout).unwrap();
    assert_eq!(output["workdir"], json!(project.tree()));
    assert_eq!(output["report"]["trials"].as_array().unwrap().len(), 4);
    assert_eq!(output["report"]["trials"][1]["values"]["lines"], 7.0);
    assert_eq!(output["report"]["trials"][3]["exit_code"], 2);
    let metrics = output["metrics"].as_array().unwrap();
    assert_eq!(metrics[0]["name"], "size.lines");
    assert_eq!(metrics[0]["value"], 7.0);
    assert_eq!(metrics[0]["decides"], true);
    assert_eq!(metrics[0]["problem"], "is 7, above the most allowed, 5");
    assert_eq!(metrics[1]["decides"], false);
    assert!(metrics[1]["problem"].is_null());
    assert!(metrics[2]["value"].is_null());
    assert_eq!(metrics[2]["problem"], "has no value");
}

#[test]
fn chosen_experiments_run_alone_and_unknown_ones_are_usage_errors() {
    let project = Project::measuring(1, false);
    // The one that would fail is not asked for. The one no metric reads
    // runs when it is named, and has to work: it reports nothing.
    let run = project.experiment_run(&["size"]);
    assert_eq!(run.code, OK, "{}{}", run.stdout, run.stderr);
    assert!(!run.stdout.contains("bench"), "{}", run.stdout);

    let run = project.experiment_run(&["spare", "size"]);
    assert_eq!(run.code, FAILURE, "{}", run.stdout);
    assert!(
        run.stdout
            .contains("spare  trial 1    NOTHING  the file metrics.json was not written, "),
        "{}",
        run.stdout
    );
    assert_eq!(
        run.stderr,
        "treadmill: the experiments did not give what a campaign needs: the experiment spare \
         gave nothing\n"
    );

    let run = project.experiment_run(&["nope"]);
    assert_eq!(run.code, USAGE);
    assert_eq!(
        run.stderr,
        "treadmill: there is no experiment named \"nope\"; the experiments are: size, bench, \
         spare\n"
    );

    for bad in ["10", "0s", "soon"] {
        let run = project.experiment_run(&["--time-limit", bad]);
        assert_eq!(run.code, USAGE, "{bad}: {}", run.stderr);
        assert!(run.stderr.contains("--time-limit: "), "{}", run.stderr);
    }

    // A configuration with nothing to run says what is missing.
    let none = Project::new(GATES);
    let run = none.run(&["experiment", "run"]);
    assert_eq!(run.code, USAGE);
    assert!(
        run.stderr
            .ends_with("defines no experiments; add an [[experiment]] table\n"),
        "{}",
        run.stderr
    );
    let unread = Project::new(&format!(
        "{GATES}\n[[experiment]]\nname = \"spare\"\nrun = \"true\"\n"
    ));
    let run = unread.run(&["experiment", "run"]);
    assert_eq!(run.code, USAGE);
    assert!(
        run.stderr.contains(
            "defines no metric, so a campaign would run no experiment; add a [[metric]] table, \
             or name the experiments to run"
        ),
        "{}",
        run.stderr
    );
}

#[test]
fn a_time_limit_stops_the_experiments_and_the_run_says_so() {
    let project = Project::new(
        "version = 1\n[campaign]\nname = \"demo\"\n\
         [[experiment]]\nname = \"forever\"\nrun = \"sleep 600\"\n\
         [[metric]]\nname = \"forever.x\"\ndirection = \"up\"\n",
    );
    let started = Instant::now();
    let run = project.experiment_run(&["--time-limit", "300ms"]);
    assert!(started.elapsed() < Duration::from_secs(60));
    assert_eq!(run.code, FAILURE, "{}", run.stderr);
    assert!(
        run.stdout
            .contains("forever  trial 1    NOTHING  the command did not finish in time, "),
        "{}",
        run.stdout
    );
    assert_eq!(
        run.stderr,
        "treadmill: the experiments did not give what a campaign needs: the time limit was \
         reached before every trial had run\n"
    );
}
