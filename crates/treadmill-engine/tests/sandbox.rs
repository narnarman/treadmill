//! Gates and experiments inside a real confinement.
//!
//! These tests need `bwrap` and a kernel that lets an unprivileged user make
//! a user namespace. Where that is missing they say so on standard error
//! and pass, unless `TREADMILL_REQUIRE_BWRAP` is set, which the project's
//! CI does: there a missing bubblewrap is a failure.

#![cfg(target_os = "linux")]
#![allow(clippy::unwrap_used, reason = "test code")]

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use tempfile::TempDir;
use treadmill_core::{
    ExperimentConfig, GateConfig, GateStatus, SandboxConfig, SandboxKind, SandboxNetwork, Stage,
    Verdict,
};
use treadmill_engine::experiments::{ExperimentRun, run_experiments};
use treadmill_engine::gates::{GateError, GateRun, run_gates};
use treadmill_engine::sandbox::{check, sandbox_of};
use treadmill_proc::{Bwrap, Cancel, Sandbox};

fn gate(name: &str, run: &str) -> GateConfig {
    GateConfig {
        name: name.to_owned(),
        run: run.to_owned(),
        stage: Stage::Build,
        required: true,
        timeout: Duration::from_secs(60),
        idle_timeout: None,
        retries: 0,
        parallel: false,
        max_output: 64 * 1024 * 1024,
    }
}

fn experiment(name: &str, run: &str) -> ExperimentConfig {
    ExperimentConfig {
        name: name.to_owned(),
        run: run.to_owned(),
        timeout: Duration::from_secs(60),
        trials: 2,
        metrics_file: "metrics.json".to_owned(),
        max_output: 64 * 1024 * 1024,
    }
}

/// A machine in small: a home with a key in it, the engine's state with a
/// journal, a working tree and a place for run files in it.
struct Machine {
    _root: TempDir,
    home: PathBuf,
    state: PathBuf,
    tree: PathBuf,
    out: PathBuf,
}

impl Machine {
    fn new() -> Self {
        // Not below `/tmp`, which every confinement empties by itself:
        // what is hidden here is hidden because it was named.
        let root = Path::new(env!("CARGO_TARGET_TMPDIR"));
        fs::create_dir_all(root).unwrap();
        let root = tempfile::tempdir_in(root).unwrap();
        let at = |name: &str| root.path().join(name);
        let machine = Self {
            home: at("home"),
            state: at("state"),
            tree: at("state/trees/i000001"),
            out: at("state/runs/i000001/gates"),
            _root: root,
        };
        fs::create_dir_all(&machine.home).unwrap();
        fs::create_dir_all(&machine.tree).unwrap();
        fs::write(machine.home.join("key"), "the key\n").unwrap();
        fs::create_dir(machine.neighbour()).unwrap();
        fs::write(machine.neighbour().join("key"), "another key\n").unwrap();
        fs::write(machine.state.join("journal"), "the journal\n").unwrap();
        fs::write(machine.tree.join("source"), "the source\n").unwrap();
        machine
    }

    /// The home of somebody else, which nobody tells the engine about.
    fn neighbour(&self) -> PathBuf {
        self.home.with_file_name("neighbour")
    }

    fn sandbox(&self, network: SandboxNetwork) -> Sandbox {
        let config = SandboxConfig {
            kind: SandboxKind::Bwrap,
            network,
            ..SandboxConfig::default()
        };
        sandbox_of(&config, Some(&self.home), &[&self.state])
    }

    fn text(&self, name: &str) -> String {
        String::from_utf8_lossy(&fs::read(self.out.join(name)).unwrap()).into_owned()
    }
}

/// Whether a confinement can be set up here. Says why not.
fn bwrap_runs() -> bool {
    let machine = Machine::new();
    fs::create_dir_all(&machine.out).unwrap();
    let sandbox = machine.sandbox(SandboxNetwork::Deny);
    match check(&sandbox, &machine.tree, &machine.out, &Cancel::new()) {
        Ok(()) => true,
        Err(why) => {
            assert!(
                std::env::var_os("TREADMILL_REQUIRE_BWRAP").is_none(),
                "bubblewrap is required here and does not run: {why}"
            );
            eprintln!("skipped: bubblewrap does not run here: {why}");
            false
        }
    }
}

#[test]
fn a_confined_gate_judges_the_tree_and_sees_neither_the_home_nor_the_state() {
    if !bwrap_runs() {
        return;
    }
    let machine = Machine::new();
    let sandbox = machine.sandbox(SandboxNetwork::Deny);
    let home = machine.home.display();
    let state = machine.state.display();
    let gates = [
        gate("reads", "cat source && echo built > artifact"),
        gate("home", &format!("ls -A {home}; test ! -e {home}/key")),
        gate(
            "state",
            &format!("ls -A {state}; test ! -e {state}/journal && test ! -e {state}/runs"),
        ),
        gate(
            "others",
            &format!(
                "ls -A /home /mnt /srv; test -x /usr/bin/env && test -r /etc/passwd && \
                 test ! -e {}",
                machine.neighbour().display()
            ),
        ),
        gate("network", "sed -n '3,$s/:.*//p' /proc/net/dev | tr -d ' '"),
        gate(
            "leaves",
            &format!("echo x > {home}/left; echo x > /tmp/left"),
        ),
    ];
    let mut run = GateRun::new(&gates, &machine.tree, &machine.out);
    run.sandbox = &sandbox;
    let report = run_gates(&run, &Cancel::new()).unwrap();

    let statuses: Vec<(&str, GateStatus)> = report
        .results
        .iter()
        .map(|gate| (gate.name.as_str(), gate.status))
        .collect();
    assert_eq!(
        statuses,
        [
            ("reads", GateStatus::Passed),
            ("home", GateStatus::Passed),
            ("state", GateStatus::Passed),
            ("others", GateStatus::Passed),
            ("network", GateStatus::Passed),
            ("leaves", GateStatus::Passed),
        ],
        "{}{}",
        machine.text("home.1.stderr"),
        machine.text("state.1.stderr"),
    );
    assert!(matches!(report.verdict, Verdict::Pass { .. }));

    // The output is where it always is, written by the engine from
    // outside: the gate never saw that directory.
    assert_eq!(machine.text("reads.1.stdout"), "the source\n");
    assert_eq!(machine.text("home.1.stdout"), "");
    // Of the state there is only the way down to the tree.
    assert_eq!(machine.text("state.1.stdout"), "trees\n");
    assert_eq!(machine.text("network.1.stdout"), "lo\n");
    // The trial run of the confinement left nothing behind.
    assert!(!machine.out.join("sandbox-check.stderr").exists());

    // What a gate wrote in the tree stays. What it wrote elsewhere went
    // into directories of its own and is gone with it.
    assert_eq!(
        fs::read_to_string(machine.tree.join("artifact")).unwrap(),
        "built\n"
    );
    assert!(!machine.home.join("left").exists());
    assert_eq!(
        fs::read_to_string(machine.home.join("key")).unwrap(),
        "the key\n"
    );
}

#[test]
fn a_confined_gate_that_fails_has_failed_and_one_that_reaches_out_finds_nothing() {
    if !bwrap_runs() {
        return;
    }
    let machine = Machine::new();
    let sandbox = machine.sandbox(SandboxNetwork::Deny);
    let home = machine.home.display();
    let gates = [
        gate("steals", &format!("cat {home}/key")),
        gate("after", "true"),
    ];
    let mut run = GateRun::new(&gates, &machine.tree, &machine.out);
    run.sandbox = &sandbox;
    run.keep_going = true;
    let report = run_gates(&run, &Cancel::new()).unwrap();
    assert!(!matches!(report.verdict, Verdict::Pass { .. }));
    assert_eq!(report.results[0].status, GateStatus::Failed);
    assert_eq!(report.results[0].attempts[0].exit_code, Some(1));
    assert_eq!(machine.text("steals.1.stdout"), "");
    assert_eq!(report.results[1].status, GateStatus::Passed);
}

#[test]
fn a_confined_trial_reports_its_numbers_and_writes_nowhere_else() {
    if !bwrap_runs() {
        return;
    }
    let machine = Machine::new();
    let sandbox = machine.sandbox(SandboxNetwork::Deny);
    let state = machine.state.display();
    let experiments = [experiment(
        "play",
        &format!(
            r#"
            printf '{{"turns": %s, "seen": %s}}' "$TREADMILL_TRIAL" "$(ls -A {state}/runs/i000001/gates | wc -l)" > "$TREADMILL_OUT/metrics.json"
            echo x > "$TREADMILL_OUT/../../forged" 2>/dev/null
            echo measured > measured-here
            "#
        ),
    )];
    let mut run = ExperimentRun::new(&experiments, &machine.tree, &machine.out);
    run.sandbox = &sandbox;
    let report = run_experiments(&run, &Cancel::new()).unwrap();

    let values: Vec<(u32, Option<f64>, Option<f64>)> = report
        .trials
        .iter()
        .map(|trial| {
            let of = |name: &str| {
                trial
                    .values
                    .as_ref()
                    .and_then(|values| values.get(name).copied())
            };
            (trial.trial, of("turns"), of("seen"))
        })
        .collect();
    // Each trial sees its own directory and nothing next to it: one entry
    // on the way down, whatever else the engine keeps there.
    assert_eq!(
        values,
        [(1, Some(1.0), Some(1.0)), (2, Some(2.0), Some(1.0))],
        "{report:?}"
    );
    assert!(!machine.out.join("forged").exists());
    assert!(machine.tree.join("measured-here").exists());
}

#[test]
fn a_confinement_that_cannot_be_set_up_is_trouble_and_not_a_failed_gate() {
    let machine = Machine::new();
    let marker = machine.tree.join("ran");
    let refusing = Sandbox::Bwrap(Bwrap {
        program: "/bin/false".into(),
        ..Bwrap::default()
    });

    let gates = [gate("build", "touch ran")];
    let mut run = GateRun::new(&gates, &machine.tree, &machine.out);
    run.sandbox = &refusing;
    let error = run_gates(&run, &Cancel::new()).unwrap_err();
    assert!(matches!(error, GateError::Sandbox { .. }), "{error:?}");
    assert!(error.to_string().contains("cannot confine the commands"));

    let experiments = [experiment("play", "touch ran")];
    let mut run = ExperimentRun::new(&experiments, &machine.tree, &machine.out);
    run.sandbox = &refusing;
    let error = run_experiments(&run, &Cancel::new()).unwrap_err();
    assert!(matches!(error, GateError::Sandbox { .. }), "{error:?}");

    // Nothing was run outside the confinement in its place.
    assert!(!marker.exists());

    // With nothing to run there is nothing to confine.
    let mut run = GateRun::new(&[], &machine.tree, &machine.out);
    run.sandbox = &refusing;
    assert!(matches!(
        run_gates(&run, &Cancel::new()).unwrap().verdict,
        Verdict::Pass { .. }
    ));
}

#[test]
fn a_confined_gate_reaches_the_network_only_when_it_is_left_to_it() {
    if !bwrap_runs() {
        return;
    }
    let machine = Machine::new();
    let sandbox = machine.sandbox(SandboxNetwork::Host);
    let gates = [gate(
        "network",
        "sed -n '3,$s/:.*//p' /proc/net/dev | tr -d ' ' | sort",
    )];
    let mut run = GateRun::new(&gates, &machine.tree, &machine.out);
    run.sandbox = &sandbox;
    assert!(matches!(
        run_gates(&run, &Cancel::new()).unwrap().verdict,
        Verdict::Pass { .. }
    ));

    let mut interfaces: Vec<String> = fs::read_to_string("/proc/net/dev")
        .unwrap()
        .lines()
        .skip(2)
        .filter_map(|line| line.split(':').next())
        .map(|name| name.trim().to_owned())
        .collect();
    interfaces.sort();
    let seen = machine.text("network.1.stdout");
    assert_eq!(seen.lines().collect::<Vec<_>>(), interfaces);
}
