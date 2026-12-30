//! The engine end to end: the real binary, a real repository with a remote,
//! real child processes, and the stand-in agents of `tests/agents`.
//!
//! Three things are shown here that no test below this level can show: that
//! the pieces work together through the command line, how the engine reacts
//! to each kind of agent that misbehaves, and that a process that really
//! dies is really picked up.

#![cfg(target_os = "linux")]
#![allow(clippy::unwrap_used, reason = "test code")]

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use treadmill_core::Timestamp;

mod hub;

const OK: i32 = 0;
const FAILURE: i32 = 1;
const USAGE: i32 = 2;
const HALTED: i32 = 4;
const NOT_ALLOWED: i32 = 6;
const ALARM: i32 = 7;
const DIED: i32 = treadmill_failpoint::EXIT_CODE;

const MISSION: &str = "Keep adding small pieces of work.";

/// Where the build phase is in the list of an iteration's phases.
const BUILD: usize = 1;

/// Longest wait for something that takes a moment on an idle machine. It is
/// long because the machine that runs the tests is not always idle.
const PATIENCE: Duration = Duration::from_secs(120);

// ---------------------------------------------------------------------------
// The bench
// ---------------------------------------------------------------------------

/// The script of a stand-in agent, or the script a test wrote itself.
fn script(agent: &str) -> PathBuf {
    if agent.contains('/') {
        return PathBuf::from(agent);
    }
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/agents")
        .canonicalize()
        .unwrap()
        .join(format!("{agent}.sh"))
}

/// Which program plays the agent of each phase, and what a test wants
/// different from the usual configuration.
#[derive(Clone, Debug)]
struct Cast {
    plan: String,
    build: String,
    feedback: String,
    builder_timeout: &'static str,
    /// Further keys of the builder's executor.
    builder_keys: &'static str,
    /// Further keys of the `[loop]` table.
    loop_keys: &'static str,
    /// The `[merge]` table.
    merge: &'static str,
    /// The `[[experiment]]` and `[[metric]]` tables.
    measures: &'static str,
}

impl Cast {
    /// One agent for every phase.
    fn all(agent: &str) -> Self {
        Self {
            plan: agent.to_owned(),
            build: agent.to_owned(),
            feedback: agent.to_owned(),
            builder_timeout: "1m",
            builder_keys: "",
            loop_keys: "",
            merge: "[merge]\nmode = \"auto\"\n",
            measures: "",
        }
    }

    /// A planner and a reviewer that do their part, and this builder.
    fn builder(agent: &str) -> Self {
        Self {
            build: agent.to_owned(),
            ..Self::all("good")
        }
    }

    fn config(&self) -> String {
        let executor = |name: &str, agent: &str, timeout: &str, keys: &str| {
            format!(
                "[executor.{name}]\nkind = \"command\"\nargv = [\"/bin/sh\", {:?}]\n\
                 timeout = \"{timeout}\"\nlimit_patterns = [\"usage limit reached\"]\n{keys}\n",
                script(agent).to_str().unwrap()
            )
        };
        format!(
            "version = 1\n\n[campaign]\nname = \"demo\"\n\n\
             [loop]\nbackoff_initial = \"0s\"\nbackoff_max = \"0s\"\n{}\n{}\n{}{}{}\
             [phase.plan]\nexecutor = \"planner\"\n[phase.build]\nexecutor = \"builder\"\n\
             [phase.feedback]\nexecutor = \"reviewer\"\n\n\
             [[gate]]\nname = \"build\"\nrun = \"! grep -rq BROKEN src\"\n\n\
             [[gate]]\nname = \"test\"\nrun = \"! grep -rq FAILS_TEST src\"\nstage = \"experiment\"\n\
             {}",
            self.loop_keys,
            self.merge,
            executor("planner", &self.plan, "1m", ""),
            executor(
                "builder",
                &self.build,
                self.builder_timeout,
                self.builder_keys
            ),
            executor("reviewer", &self.feedback, "1m", ""),
            // The agents of these tests are scripts of this repository, which
            // is in no directory of the system.
            self.measures.replacen(
                "kind = \"bwrap\"\n",
                &format!(
                    "kind = \"bwrap\"\nread_only = [{:?}]\n",
                    script("good").parent().unwrap()
                ),
                1,
            ),
        )
    }
}

/// What a campaign that measures adds to its configuration: an experiment
/// that counts the lines of padding in the work, twice over, and a metric
/// that lets that number rise by one from one merge to the next. The
/// experiment leaves a file in the tree, as a benchmark would.
const MEASURES: &str = r#"
[[experiment]]
name = "size"
run = """
echo "trial $TREADMILL_TRIAL of $TREADMILL_EXPERIMENT"
printf '{"padding": %s}' "$(cat src/*.txt | grep -c PADDING)" > "$TREADMILL_OUT/metrics.json"
touch measured-here
"""
trials = 2

[[metric]]
name = "size.padding"
direction = "down"
ratchet = true
tolerance = 1
"#;

struct Run {
    code: i32,
    stdout: String,
    stderr: String,
}

/// A project with a remote in a temporary place, a state directory next to
/// it, and the binary pointed at both.
///
/// ```text
/// seed/        the checkout the project was made in
/// remote.git/  what the campaign is attached to
/// state/       the campaign
/// home/        HOME of everything that runs
/// ```
struct Bench {
    dir: tempfile::TempDir,
}

impl Bench {
    /// The project and its remote, and no campaign yet.
    fn unattached(cast: &Cast) -> Self {
        Self::unattached_in(cast, tempfile::tempdir().unwrap())
    }

    /// The same in a directory of the caller's choice.
    fn unattached_in(cast: &Cast, dir: tempfile::TempDir) -> Self {
        let bench = Self { dir };
        let seed = bench.path("seed");
        for sub in [".treadmill", "src", "tests"] {
            fs::create_dir_all(seed.join(sub)).unwrap();
        }
        fs::create_dir(bench.home()).unwrap();
        fs::write(seed.join("treadmill.toml"), cast.config()).unwrap();
        fs::write(seed.join(".treadmill/MISSION.md"), format!("{MISSION}\n")).unwrap();
        fs::write(seed.join("src/first.txt"), "the first file\n").unwrap();
        fs::write(seed.join("tests/first_test.txt"), "a test\n").unwrap();
        bench.git(&seed, &["init", "--quiet"]);
        bench.git(&seed, &["symbolic-ref", "HEAD", "refs/heads/main"]);
        bench.git(&seed, &["add", "--all"]);
        bench.git(&seed, &["commit", "--quiet", "--message", "seed"]);
        bench.git(
            bench.dir.path(),
            &["clone", "--quiet", "--bare", "seed", "remote.git"],
        );
        bench
    }

    /// The project, its remote, and a campaign attached to the remote.
    fn new(cast: &Cast) -> Self {
        Self::attached(Self::unattached(cast))
    }

    /// A bench outside `/tmp`, which a confinement empties whatever it was
    /// told: here the home and the state are hidden only if the engine
    /// names them.
    fn outside_tmp(cast: &Cast) -> Self {
        let root = Path::new(env!("CARGO_TARGET_TMPDIR"));
        fs::create_dir_all(root).unwrap();
        Self::attached(Self::unattached_in(
            cast,
            tempfile::tempdir_in(root).unwrap(),
        ))
    }

    fn attached(bench: Self) -> Self {
        let remote = bench.remote();
        bench.ok(&[
            "init",
            "--campaign",
            "demo",
            "--mission",
            MISSION,
            "--repo",
            remote.to_str().unwrap(),
        ]);
        bench
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn state(&self) -> PathBuf {
        self.path("state")
    }

    fn remote(&self) -> PathBuf {
        self.path("remote.git")
    }

    fn home(&self) -> PathBuf {
        self.path("home")
    }

    /// Runs git as a person would, apart from that person's own settings.
    fn git(&self, dir: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", self.home())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(["-c", "user.name=A Person"])
            .args(["-c", "user.email=person@example.invalid"])
            .current_dir(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout)
            .unwrap()
            .trim_end()
            .to_owned()
    }

    fn lines(&self, dir: &Path, args: &[&str]) -> Vec<String> {
        self.git(dir, args)
            .lines()
            .map(|line| line.trim().to_owned())
            .filter(|line| !line.is_empty())
            .collect()
    }

    /// The binary with a clean environment and this bench's campaign.
    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_treadmill"));
        command
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", self.home())
            .env("TREADMILL_STATE_DIR", self.state())
            .current_dir(self.dir.path())
            .args(args);
        command
    }

    fn run_with(&self, env: &[(&str, &str)], args: &[&str]) -> Run {
        let output = self
            .command(args)
            .envs(env.iter().copied())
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

    fn run(&self, args: &[&str]) -> Run {
        self.run_with(&[], args)
    }

    fn ok(&self, args: &[&str]) -> Run {
        let run = self.run(args);
        assert_eq!(
            run.code, OK,
            "{args:?} failed: {}\n{}",
            run.stderr, run.stdout
        );
        run
    }

    /// Starts the binary and returns at once.
    fn spawn(&self, args: &[&str]) -> Child {
        self.command(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    }

    fn status(&self) -> Value {
        serde_json::from_str(&self.ok(&["status", "--json"]).stdout).unwrap()
    }

    fn totals(&self) -> Value {
        self.status()["state"]["totals"].clone()
    }

    /// Ticks, one iteration at a time, until so many iterations are
    /// finished.
    fn tick_until(&self, iterations: u64) {
        for _ in 0..iterations + 4 {
            if self.totals()["iterations"].as_u64().unwrap() >= iterations {
                return;
            }
            self.ok(&["tick", "--max-iterations", "1"]);
        }
        panic!(
            "{iterations} iterations were not finished: {}",
            self.ok(&["status"]).stdout
        );
    }

    /// Every record of the journal, in order.
    fn records(&self) -> Vec<Value> {
        let mut files: Vec<PathBuf> = fs::read_dir(self.state().join("ledger"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "jsonl"))
            .collect();
        files.sort();
        files
            .iter()
            .flat_map(|file| {
                fs::read_to_string(file)
                    .unwrap()
                    .lines()
                    .map(|line| serde_json::from_str(line).unwrap())
                    .collect::<Vec<Value>>()
            })
            .collect()
    }

    /// The data of every record of one kind.
    fn events(&self, kind: &str) -> Vec<Value> {
        self.records()
            .into_iter()
            .filter(|record| record["kind"] == kind)
            .map(|record| record["data"].clone())
            .collect()
    }

    /// The recorded result of a step.
    fn step(&self, iter: u64, key: &str) -> Value {
        self.events("step.done")
            .into_iter()
            .find(|done| done["iter"] == iter && done["key"] == key)
            .map(|done| done["result"].clone())
            .unwrap_or_else(|| panic!("the step {key} of iteration {iter} is not on record"))
    }

    /// How a phase ended.
    fn outcome(&self, iter: u64, phase: &str) -> Value {
        self.events("phase.finished")
            .into_iter()
            .find(|finished| finished["iter"] == iter && finished["phase"] == phase)
            .map(|finished| finished["outcome"].clone())
            .unwrap_or_else(|| panic!("the {phase} phase of iteration {iter} did not finish"))
    }

    /// Every time the build phase of the first iteration was begun or
    /// taken up again: the number of the attempt, and why.
    fn build_attempts(&self) -> Vec<(u64, String)> {
        self.records()
            .iter()
            .filter(|record| record["data"]["phase"] == "build" && record["data"]["iter"] == 1)
            .filter_map(|record| {
                let data = &record["data"];
                let why = match record["kind"].as_str()? {
                    "phase.started" => "started",
                    "phase.resumed" => data["cause"].as_str()?,
                    _ => return None,
                };
                Some((data["attempt"].as_u64()?, why.to_owned()))
            })
            .collect()
    }

    /// How the iterations ended, in order.
    fn outcomes(&self) -> Vec<String> {
        self.events("iteration.finished")
            .iter()
            .map(|finished| finished["outcome"].as_str().unwrap().to_owned())
            .collect()
    }

    fn remote_branches(&self) -> Vec<String> {
        self.lines(
            &self.remote(),
            &["for-each-ref", "--format=%(refname:short)", "refs/heads"],
        )
    }

    /// The branches of the engine's own repository.
    fn local_branches(&self) -> Vec<String> {
        self.lines(
            &self.state().join("repo"),
            &["for-each-ref", "--format=%(refname:short)", "refs/heads"],
        )
    }

    /// A file on the base branch of the remote.
    fn on_base(&self, path: &str) -> Option<String> {
        let output = Command::new("git")
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", self.home())
            .current_dir(self.remote())
            .args(["show", &format!("main:{path}")])
            .output()
            .unwrap();
        output
            .status
            .success()
            .then(|| String::from_utf8(output.stdout).unwrap())
    }

    /// The changes the forge knows, by file name, with their state.
    fn changes(&self) -> BTreeMap<String, String> {
        let Ok(entries) = fs::read_dir(self.state().join("forge/changes")) else {
            return BTreeMap::new();
        };
        entries
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
            .map(|path| {
                let change: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
                (
                    path.file_name().unwrap().to_str().unwrap().to_owned(),
                    change["state"].as_str().unwrap().to_owned(),
                )
            })
            .collect()
    }

    fn change(&self, iter: u64) -> Value {
        let path = self
            .state()
            .join(format!("forge/changes/treadmill~i{iter:06}.json"));
        serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
    }

    /// The files the calls of an agent left, by name.
    fn run_files(&self, iter: u64, part: &str) -> Vec<String> {
        let dir = self.state().join(format!("runs/i{iter:06}/{part}"));
        let mut names: Vec<String> = fs::read_dir(dir)
            .map(|entries| {
                entries
                    .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                    .collect()
            })
            .unwrap_or_default();
        names.sort();
        names
    }

    fn run_file(&self, iter: u64, name: &str) -> String {
        let path = self.state().join(format!("runs/i{iter:06}/{name}"));
        String::from_utf8_lossy(&fs::read(&path).unwrap_or_default()).into_owned()
    }

    /// How often the agent of a phase was called in an iteration.
    fn calls(&self, iter: u64, phase: &str) -> usize {
        self.run_files(iter, phase)
            .iter()
            .filter(|name| name.starts_with(phase) && name.ends_with(".prompt.md"))
            .count()
    }

    /// How many directories of runs there are: none before the first
    /// agent or gate has been started.
    fn calls_of_any_agent(&self) -> usize {
        fs::read_dir(self.state().join("runs")).map_or(0, Iterator::count)
    }

    /// Nothing of a finished iteration lies around: no working tree, no
    /// branch that is not accounted for, a ledger that checks out.
    fn assert_tidy(&self, kept_local: &[&str], kept_remote: &[&str]) {
        let trees: Vec<_> = fs::read_dir(self.state().join("worktrees"))
            .map(|entries| entries.map(|entry| entry.unwrap().file_name()).collect())
            .unwrap_or_default();
        assert!(trees.is_empty(), "working trees were left: {trees:?}");
        assert_eq!(self.local_branches(), kept_local, "local branches");
        let mut remote = vec!["main"];
        remote.extend(kept_remote);
        assert_eq!(self.remote_branches(), remote, "remote branches");
        self.ok(&["ledger", "verify"]);
        self.assert_ledger_is_sound();
    }

    /// The rules a reader of the ledger relies on, checked on the records
    /// themselves: a phase that started has finished before the next one
    /// starts, an iteration finishes once, a step is done once.
    fn assert_ledger_is_sound(&self) {
        // The open iterations, each with its open phase.
        let mut open: BTreeMap<u64, Option<String>> = BTreeMap::new();
        let mut lanes = 1;
        let mut done = BTreeMap::new();
        for record in self.records() {
            let (kind, data) = (record["kind"].as_str().unwrap(), &record["data"]);
            let iter = data["iter"].as_u64().unwrap_or(0);
            let phase = data["phase"].as_str().map(str::to_owned);
            match kind {
                "lanes.set" => lanes = data["lanes"].as_u64().unwrap(),
                "iteration.started" => {
                    assert_eq!(open.insert(iter, None), None, "{record}");
                    assert!(open.len() as u64 <= lanes, "{record}");
                }
                "iteration.finished" => {
                    assert_eq!(open.remove(&iter), Some(None), "{record}");
                }
                "phase.started" => {
                    assert_eq!(open.insert(iter, phase), Some(None), "{record}");
                }
                // Going on with a phase, or taking it over from an engine
                // that died: the phase must be the one that is open.
                "phase.resumed" | "phase.suspended" => {
                    assert_eq!(open.get(&iter), Some(&phase), "{record}");
                }
                "phase.finished" => {
                    assert_eq!(open.insert(iter, None), Some(phase), "{record}");
                }
                "step.done" => {
                    let key = (
                        data["iter"].as_u64(),
                        data["key"].as_str().map(str::to_owned),
                    );
                    let count = done.entry(key).or_insert(0);
                    *count += 1;
                    assert_eq!(*count, 1, "a step was recorded as done twice: {record}");
                }
                _ => {}
            }
        }
    }

    /// Everything that has to be the same after a run that was killed and
    /// a run that was not.
    fn picture(&self) -> Picture {
        let status = self.status();
        let state = &status["state"];
        let remote = self.remote();
        let mut steps = BTreeMap::new();
        for done in self.events("step.done") {
            *steps
                .entry(format!(
                    "{} {}",
                    done["iter"],
                    done["key"].as_str().unwrap()
                ))
                .or_insert(0) += 1;
        }
        let summaries = (1..state["next_iter"].as_u64().unwrap())
            .map(|iter| self.run_file(iter, "summary.json"))
            .collect();
        Picture {
            totals: state["totals"].to_string(),
            next_iteration: state["next_iter"].to_string(),
            campaign: state["status"]["state"].to_string(),
            open_iteration: state["open"]
                .as_object()
                .map_or_else(|| "null".to_owned(), |open| format!("{:?}", open.keys())),
            base_files: self.git(&remote, &["ls-tree", "-r", "main"]),
            base_history: self.git(&remote, &["log", "--format=%s", "main"]),
            remote_branches: self.remote_branches(),
            local_branches: self.local_branches(),
            changes: self.changes(),
            finished: self
                .events("phase.finished")
                .iter()
                .map(|finished| {
                    format!(
                        "{} {} {}",
                        finished["iter"], finished["phase"], finished["outcome"]["status"]
                    )
                })
                .collect(),
            steps,
            summaries,
        }
    }
}

/// What a campaign left in the world and in its ledger, without the times
/// and the commit ids that differ from run to run.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Picture {
    totals: String,
    next_iteration: String,
    campaign: String,
    open_iteration: String,
    /// Every file of the base branch with the id of its content.
    base_files: String,
    /// The subjects of the commits of the base branch: one per merge.
    base_history: String,
    remote_branches: Vec<String>,
    local_branches: Vec<String>,
    changes: BTreeMap<String, String>,
    /// How each phase ended. Attempts are left out: a takeover is one more.
    finished: Vec<String>,
    /// How often each step was recorded as done.
    steps: BTreeMap<String, u64>,
    summaries: Vec<String>,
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

/// Waits until `ready` returns something.
fn wait_for<T>(what: &str, mut ready: impl FnMut() -> Option<T>) -> T {
    let started = Instant::now();
    loop {
        if let Some(value) = ready() {
            return value;
        }
        assert!(started.elapsed() < PATIENCE, "waited too long for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Waits for a child that was spawned and returns what it said.
fn finish(child: Child) -> Run {
    let output = child.wait_with_output().unwrap();
    Run {
        code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8(output.stdout).unwrap(),
        stderr: String::from_utf8(output.stderr).unwrap(),
    }
}

fn signal(name: &str, pid: u32) {
    let status = Command::new("kill")
        .args([format!("-{name}"), pid.to_string()])
        .status()
        .unwrap();
    assert!(status.success());
}

// ---------------------------------------------------------------------------
// The loop
// ---------------------------------------------------------------------------

#[test]
fn ten_iterations_in_a_row_are_merged() {
    let bench = Bench::new(&Cast::all("good"));
    let doctor = bench.ok(&["doctor"]).stdout;
    assert!(
        doctor.contains("kind none with merge mode auto"),
        "{doctor}"
    );
    // Unattended merging without a confinement is the one thing to look at.
    assert!(
        doctor.ends_with("a tick can run; look at the 1 warning\n"),
        "{doctor}"
    );

    let tick: Value = serde_json::from_str(
        &bench
            .ok(&["tick", "--max-iterations", "10", "--json"])
            .stdout,
    )
    .unwrap();
    assert_eq!(tick["end"]["end"], "iteration_limit", "{tick}");
    assert_eq!(tick["iterations"], 10);
    assert_eq!(tick["trouble"], Value::Null);
    assert_eq!(tick["totals"]["merged"], 10, "{tick}");
    assert_eq!(bench.outcomes(), ["merged"; 10]);

    // One commit per iteration on the base branch, and the work in it.
    let remote = bench.remote();
    assert_eq!(bench.git(&remote, &["rev-list", "--count", "main"]), "11");
    for iter in 1..=10 {
        assert_eq!(
            bench.on_base(&format!("src/task-{iter:06}.txt")).unwrap(),
            format!("the work of task-{iter:06}, done in iteration {iter:06}\n")
        );
        let item = bench
            .on_base(&format!(".treadmill/backlog/task-{iter:06}.md"))
            .unwrap();
        assert!(item.contains("status = \"done\""), "{item}");
        assert!(
            bench
                .on_base(&format!(".treadmill/iterations/{iter:06}/report.md"))
                .is_some()
        );
        assert_eq!(bench.change(iter)["state"], "merged");
        for phase in ["plan", "build", "feedback"] {
            assert_eq!(bench.calls(iter, phase), 1, "{phase} of iteration {iter}");
        }
    }
    bench.assert_tidy(&[], &[]);

    let status = bench.ok(&["status"]).stdout;
    assert!(
        status
            .contains("finished    10 iterations: 10 merged, 0 rejected, 0 abandoned, 0 escalated"),
        "{status}"
    );
    assert!(
        status.contains("next        start iteration 11"),
        "{status}"
    );
}

#[test]
fn a_tick_has_limits_and_says_how_it_ended() {
    let bench = Bench::new(&Cast::all("good"));
    for (args, problem) in [
        (&["tick", "--time-limit", "0s"][..], "--time-limit"),
        (&["tick", "--time-limit", "soon"], "--time-limit"),
        (&["tick", "--max-iterations", "0"], "--max-iterations"),
    ] {
        let run = bench.run(args);
        assert_eq!(run.code, USAGE, "{args:?}: {}", run.stderr);
        assert!(run.stderr.contains(problem), "{}", run.stderr);
    }
    assert_eq!(bench.events("iteration.started").len(), 0);

    // A millisecond is over before an iteration is: the tick lets go, and
    // what it began is on record.
    let short = bench.ok(&["tick", "--time-limit", "1ms"]).stdout;
    assert!(
        short.contains("now:  the time limit of the tick was reached"),
        "{short}"
    );
    assert_eq!(bench.totals()["iterations"], 0);

    // The next tick goes on from there, and nothing is done twice.
    let tick = bench.ok(&["tick", "--max-iterations", "1"]).stdout;
    assert!(
        tick.contains("now:  the iteration limit of the tick was reached"),
        "{tick}"
    );
    assert_eq!(bench.outcomes(), ["merged"]);
    assert_eq!(
        bench.git(&bench.remote(), &["rev-list", "--count", "main"]),
        "2"
    );
    bench.assert_tidy(&[], &[]);
}

// ---------------------------------------------------------------------------
// attach and doctor
// ---------------------------------------------------------------------------

#[test]
fn a_campaign_needs_a_repository_before_it_ticks() {
    let bench = Bench::unattached(&Cast::all("good"));
    let init = bench
        .ok(&["init", "--campaign", "demo", "--mission", MISSION])
        .stdout;
    assert!(init.contains("it has no repository yet"), "{init}");
    let status = bench.ok(&["status"]).stdout;
    assert!(status.contains("repository  none yet"), "{status}");

    let tick = bench.run(&["tick"]);
    assert_eq!(tick.code, NOT_ALLOWED, "{}", tick.stderr);
    assert!(tick.stderr.contains("treadmill attach"), "{}", tick.stderr);
    let doctor = bench.run(&["doctor"]);
    assert_eq!(doctor.code, FAILURE);
    assert!(
        doctor.stdout.contains("FAIL  repository"),
        "{}",
        doctor.stdout
    );
    assert!(
        doctor.stderr.contains("1 check failed"),
        "{}",
        doctor.stderr
    );

    for args in [
        &["attach", "--repo", "/no/such/directory"][..],
        &["attach", "--repo", ""],
        &["attach", "--repo", "remote.git", "--base", "not a branch"],
    ] {
        let run = bench.run(args);
        assert_eq!(run.code, USAGE, "{args:?}: {}", run.stderr);
    }
    assert_eq!(bench.events("campaign.attached").len(), 0);

    // A relative path is recorded as an absolute one: the engine is not
    // always started where the operator stood.
    let remote = bench.remote().canonicalize().unwrap();
    let attach = bench.ok(&["attach", "--repo", "remote.git"]).stdout;
    assert_eq!(
        attach,
        format!("attached to {}, branch main\n", remote.display())
    );
    assert_eq!(
        bench.events("campaign.attached"),
        [serde_json::json!({"repo": remote, "base": "main"})]
    );
    let again = bench.ok(&["attach", "--repo", "remote.git"]).stdout;
    assert!(again.starts_with("already attached to "), "{again}");
    assert_eq!(bench.events("campaign.attached").len(), 1);

    bench.ok(&["doctor"]);
    bench.ok(&["tick", "--max-iterations", "1"]);
    assert_eq!(bench.outcomes(), ["merged"]);
}

#[test]
fn a_mistyped_repository_leaves_no_campaign_behind() {
    let bench = Bench::unattached(&Cast::all("good"));
    for args in [
        &["--repo", "/no/such/directory"][..],
        &["--repo", "remote.git", "--base", "-x"],
    ] {
        let mut all = vec!["init", "--campaign", "demo", "--mission", MISSION];
        all.extend(args);
        let run = bench.run(&all);
        assert_eq!(run.code, USAGE, "{all:?}: {}", run.stderr);
        assert!(!bench.state().exists(), "{all:?} made a state directory");
    }
}

#[test]
fn a_campaign_moves_to_another_repository_between_iterations() {
    let bench = Bench::new(&Cast::all("good"));
    bench.ok(&["tick", "--max-iterations", "1"]);
    let before = bench.git(&bench.remote(), &["rev-parse", "main"]);

    // The repository moved: a copy elsewhere is now the one to work on.
    bench.git(
        bench.dir.path(),
        &["clone", "--quiet", "--bare", "remote.git", "moved.git"],
    );
    let moved = bench.path("moved.git").canonicalize().unwrap();
    let attach = bench.ok(&["attach", "--repo", "moved.git"]).stdout;
    assert!(
        attach.starts_with(&format!(
            "attached to {}, branch main (was ",
            moved.display()
        )),
        "{attach}"
    );

    bench.ok(&["tick", "--max-iterations", "1"]);
    assert_eq!(bench.outcomes(), ["merged", "merged"]);
    assert_eq!(bench.git(&moved, &["rev-list", "--count", "main"]), "3");
    // The old place was not touched again.
    assert_eq!(bench.git(&bench.remote(), &["rev-parse", "main"]), before);
}

#[test]
fn the_doctor_finds_a_missing_program_a_missing_branch_and_a_bad_configuration() {
    let cast = Cast::all("good");
    let bench = Bench::unattached(&cast);
    let seed = bench.path("seed");

    // An executor whose program is not on the PATH, and review mode.
    let config = cast
        .config()
        .replace(
            "[executor.builder]\nkind = \"command\"\nargv = [\"/bin/sh\", ",
            "[executor.builder]\nkind = \"command\"\nargv = [\"no-such-agent-program\", ",
        )
        .replace("[merge]\nmode = \"auto\"\n", "");
    fs::write(seed.join("treadmill.toml"), &config).unwrap();
    bench.git(
        &seed,
        &["commit", "--quiet", "--all", "--message", "other agent"],
    );
    bench.git(&seed, &["push", "--quiet", "../remote.git", "main"]);
    let remote = bench.remote();
    bench.ok(&[
        "init",
        "--campaign",
        "demo",
        "--mission",
        MISSION,
        "--repo",
        remote.to_str().unwrap(),
    ]);
    let records = bench.records().len();

    let doctor = bench.run(&["doctor"]);
    assert_eq!(doctor.code, FAILURE, "{}", doctor.stdout);
    for line in [
        "ok    campaign    demo, active, 0 iterations finished",
        "ok    executor    planner: /bin/sh",
        "FAIL  executor    builder: the program \"no-such-agent-program\" is not on the PATH",
        "ok    gates       2 gates, 2 required",
        "warn  merge       mode review: every change waits for a person",
    ] {
        assert!(
            doctor.stdout.contains(line),
            "{line:?} is missing:\n{}",
            doctor.stdout
        );
    }
    assert!(
        doctor.stderr.contains("1 check failed"),
        "{}",
        doctor.stderr
    );

    // The same for programs.
    let json: Value = serde_json::from_str(&bench.run(&["doctor", "--json"]).stdout).unwrap();
    assert_eq!(json["failed"], 1, "{json}");
    assert_eq!(json["warnings"], 1, "{json}");
    // A person looks at every change here, so running unconfined is said
    // and is not a warning.
    assert!(
        json["checks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|check| check["check"] == "sandbox" && check["level"] == "ok"),
        "{json}"
    );
    assert!(
        json["checks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|check| check["check"] == "executor" && check["level"] == "fail"),
        "{json}"
    );

    // A configuration that cannot be used is a failure of its own, and a
    // tick says the same with the exit code for a wrong configuration.
    fs::write(
        seed.join("treadmill.toml"),
        "version = 1\nsurprise = true\n",
    )
    .unwrap();
    bench.git(
        &seed,
        &["commit", "--quiet", "--all", "--message", "broken"],
    );
    bench.git(&seed, &["push", "--quiet", "../remote.git", "main"]);
    let doctor = bench.run(&["doctor"]);
    assert_eq!(doctor.code, FAILURE);
    assert!(doctor.stdout.contains("FAIL  config"), "{}", doctor.stdout);
    assert!(doctor.stdout.contains("surprise"), "{}", doctor.stdout);
    let tick = bench.run(&["tick"]);
    assert_eq!(tick.code, USAGE, "{}", tick.stderr);
    assert!(tick.stderr.contains("surprise"), "{}", tick.stderr);

    // A base branch the repository does not have.
    bench.ok(&["attach", "--repo", "remote.git", "--base", "release"]);
    let doctor = bench.run(&["doctor"]);
    assert_eq!(doctor.code, FAILURE);
    assert!(
        doctor.stdout.contains("has no branch release"),
        "{}",
        doctor.stdout
    );

    // A checkout with the base branch checked out refuses the push that a
    // merge is.
    bench.ok(&["attach", "--repo", "seed"]);
    let doctor = bench.run(&["doctor"]);
    assert_eq!(doctor.code, FAILURE);
    assert!(
        doctor.stdout.contains("has the branch main checked out"),
        "{}",
        doctor.stdout
    );
    assert!(
        doctor.stdout.contains("git clone --bare"),
        "{}",
        doctor.stdout
    );

    // Nothing of all this was the doctor's to write down: only the two
    // attachments are new.
    assert_eq!(bench.records().len(), records + 2);
    assert_eq!(bench.events("iteration.started").len(), 0);
}

// ---------------------------------------------------------------------------
// The stand-in agents, one by one
// ---------------------------------------------------------------------------

#[test]
fn an_agent_that_does_nothing_halts_the_campaign_through_the_breaker() {
    let bench = Bench::new(&Cast::all("noop"));
    let tick = bench.run(&["tick"]);
    assert_eq!(tick.code, HALTED, "{}\n{}", tick.stdout, tick.stderr);
    assert!(
        tick.stderr.contains(
            "the campaign is halted (circuit breaker, after 3 failed iterations in a row)"
        ),
        "{}",
        tick.stderr
    );
    assert_eq!(bench.outcomes(), ["abandoned"; 3]);
    let plan = bench.outcome(1, "plan");
    assert_eq!(plan["reason"], "invalid_output", "{plan}");
    assert!(
        plan["detail"]
            .as_str()
            .unwrap()
            .contains("plan.json does not exist"),
        "{plan}"
    );
    // The planner was told what was missing, as often as the configuration
    // allows, and nothing was built on no plan.
    assert_eq!(bench.calls(1, "plan"), 4);
    assert_eq!(bench.calls(1, "build"), 0);
    assert!(bench.changes().is_empty());
    bench.assert_tidy(&[], &[]);

    // Halted stays halted, and a tick that finds it so writes nothing.
    let records = bench.records().len();
    let again = bench.run(&["tick"]);
    assert_eq!(again.code, HALTED);
    assert_eq!(bench.records().len(), records);
    // The watchdog says so however short the halt has been, and writes
    // nothing either.
    let alarm = bench.run(&["watchdog"]);
    assert_eq!(alarm.code, ALARM, "{}", alarm.stderr);
    assert!(
        alarm.stderr.contains("the campaign is halted since ")
            && alarm
                .stderr
                .contains(": circuit breaker, after 3 failed iterations in a row."),
        "{}",
        alarm.stderr
    );
    assert_eq!(bench.records().len(), records);

    let resume = bench.ok(&["resume"]).stdout;
    assert!(resume.contains("on probation"), "{resume}");
    // One more failure is enough now.
    let tick = bench.run(&["tick"]);
    assert_eq!(tick.code, HALTED);
    assert_eq!(bench.outcomes(), ["abandoned"; 4]);
}

#[test]
fn a_builder_that_changes_nothing_is_stopped_early() {
    let bench = Bench::new(&Cast::builder("noop"));
    bench.ok(&["tick", "--max-iterations", "1"]);
    assert_eq!(bench.outcomes(), ["abandoned"]);
    let build = bench.outcome(1, "build");
    assert_eq!(build["reason"], "no_progress", "{build}");
    assert!(
        build["detail"]
            .as_str()
            .unwrap()
            .contains("changed nothing"),
        "{build}"
    );
    // Two calls, not the four that are allowed.
    assert_eq!(bench.calls(1, "build"), 2);
    assert!(bench.changes().is_empty(), "nothing was proposed");
    // The plan that was never built is kept where a person can find it.
    bench.assert_tidy(&["treadmill/i000001"], &[]);
}

#[test]
fn an_item_that_fails_twice_is_set_aside_until_it_is_released() {
    let bench = Bench::new(&Cast {
        loop_keys: "breaker_threshold = 0",
        ..Cast::builder("noop")
    });
    // The backlog has one item, which a person wrote.
    let seed = bench.path("seed");
    fs::create_dir_all(seed.join(".treadmill/backlog")).unwrap();
    fs::write(
        seed.join(".treadmill/backlog/stubborn.md"),
        "+++\nid = \"stubborn\"\ntitle = \"Work nobody gets done\"\nkind = \"feature\"\n\
         status = \"open\"\n+++\n\nAdd src/stubborn.txt.\n",
    )
    .unwrap();
    bench.git(&seed, &["add", "--all"]);
    bench.git(&seed, &["commit", "--quiet", "--message", "an item"]);
    bench.git(
        &seed,
        &["push", "--quiet", bench.remote().to_str().unwrap(), "main"],
    );
    let planned = |iter: u64| {
        bench.step(iter, "plan.accept")["item"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    bench.tick_until(2);
    let item = planned(1);
    assert_eq!(item, "stubborn");
    assert_eq!(planned(2), item);
    assert_eq!(bench.outcomes(), ["abandoned"; 2]);
    assert_eq!(
        bench.status()["state"]["work"]["item_failures"][&item],
        2,
        "{}",
        bench.status()
    );
    let status = bench.ok(&["status"]).stdout;
    assert!(
        status.contains(&format!(
            "{item}: 2 failed iterations since it was last merged or released"
        )),
        "{status}"
    );

    // The third iteration is told to leave the item alone, and does.
    bench.tick_until(3);
    assert_ne!(planned(3), item);
    assert_eq!(bench.calls(3, "plan"), 1);
    let prompt = bench.run_file(3, "plan/plan.1.prompt.md");
    assert!(
        prompt.contains(&format!("- `{item}`: 2 iterations failed")),
        "{prompt}"
    );

    // A person lets it be planned again. That is one record, once.
    let records = bench.records().len();
    let released = bench.ok(&["backlog", "release", &item]).stdout;
    assert!(
        released.contains(&format!("released {item} (2 failed iterations forgotten)")),
        "{released}"
    );
    assert_eq!(bench.events("item.released").len(), 1);
    let again = bench.ok(&["backlog", "release", &item]).stdout;
    assert!(again.contains("nothing is held against"), "{again}");
    assert_eq!(bench.records().len(), records + 1);

    bench.tick_until(4);
    assert_eq!(planned(4), item);
    bench.assert_ledger_is_sound();
}

#[test]
fn what_one_iteration_writes_down_the_next_is_told() {
    let bench = Bench::new(&Cast::all("learner"));
    bench.tick_until(2);
    assert_eq!(bench.outcomes(), ["merged"; 2]);
    // The lessons are merged with the work, and writing them is no reason
    // to judge the change again.
    let lessons = bench.on_base(".treadmill/LEARNINGS.md").unwrap();
    assert_eq!(
        lessons,
        "- Iteration 1: the work of task-000001 is one text file under src.\n\
         - Iteration 2: the work of task-000002 is one text file under src.\n"
    );
    assert!(
        !bench
            .events("step.done")
            .iter()
            .any(|done| done["key"] == "feedback.gates.1")
    );

    let first = bench.run_file(1, "plan/plan.1.prompt.md");
    assert!(
        first.contains("(`.treadmill/LEARNINGS.md` has no lessons yet.)"),
        "{first}"
    );
    for prompt in ["plan/plan.1.prompt.md", "build/build.1.prompt.md"] {
        let second = bench.run_file(2, prompt);
        assert!(
            second.contains("- Iteration 1: the work of task-000001 is one text file under src."),
            "{prompt}: {second}"
        );
    }
    bench.assert_tidy(&[], &[]);
}

#[test]
fn a_builder_that_goes_back_and_forth_is_stopped_at_the_first_repeat() {
    let bench = Bench::new(&Cast::builder("flipflop"));
    bench.ok(&["tick", "--max-iterations", "1"]);
    assert_eq!(bench.outcomes(), ["abandoned"]);
    let build = bench.outcome(1, "build");
    assert_eq!(build["reason"], "no_progress", "{build}");
    assert_eq!(
        build["detail"],
        "after 3 attempts: the tree is back where attempt 1 left it"
    );
    assert_eq!(bench.calls(1, "build"), 3);
    bench.assert_tidy(&["treadmill/i000001"], &[]);
}

#[test]
fn a_builder_that_fails_the_same_way_is_told_why_and_then_stopped() {
    let bench = Bench::new(&Cast::builder("always-broken"));
    bench.ok(&["tick", "--max-iterations", "1"]);
    assert_eq!(bench.outcomes(), ["abandoned"]);
    let build = bench.outcome(1, "build");
    assert_eq!(build["reason"], "no_progress", "{build}");
    assert_eq!(
        build["detail"],
        "after 3 attempts: 3 attempts in a row failed in the same way"
    );
    // The second call was told what the gates said about the first.
    let first = bench.run_file(1, "build/build.1.prompt.md");
    let second = bench.run_file(1, "build/build.2.prompt.md");
    assert!(
        !first.contains("What was wrong after the previous attempt"),
        "{first}"
    );
    assert!(
        second.contains("What was wrong after the previous attempt"),
        "{second}"
    );
    assert!(
        second.contains("- `build`: FAILED (exited with code 1)"),
        "{second}"
    );
    assert!(bench.changes().is_empty());
    assert_eq!(bench.remote_branches(), ["main"]);
}

#[test]
fn a_builder_that_never_returns_is_ended_at_its_time_limit() {
    let bench = Bench::new(&Cast {
        builder_timeout: "2s",
        loop_keys: "max_agent_attempts = 1\n",
        ..Cast::builder("hang")
    });
    let started = Instant::now();
    bench.ok(&["tick", "--max-iterations", "1"]);
    assert!(started.elapsed() < PATIENCE);

    assert_eq!(bench.step(1, "build.agent.1")["status"], "timed_out");
    let build = bench.outcome(1, "build");
    assert_eq!(
        build["detail"],
        "1 attempt, and the last one changed nothing; the last call of the builder ended as \
         timed_out"
    );
    assert_eq!(bench.outcomes(), ["abandoned"]);

    // The agent said who it was before it went quiet, and it is gone.
    let said = bench.run_file(1, "build/build.1.stdout");
    let pid: u32 = said
        .trim()
        .strip_prefix("pid ")
        .unwrap_or_else(|| panic!("{said:?}"))
        .parse()
        .unwrap();
    assert!(!is_running(pid), "the agent outlived its time limit");
}

#[test]
fn a_time_limit_is_named_where_the_builder_is_given_up_early_too() {
    // Two attempts that leave nothing behind are the end by themselves,
    // well before the attempts run out.
    let bench = Bench::new(&Cast {
        builder_timeout: "1s",
        ..Cast::builder("hang")
    });
    bench.ok(&["tick", "--max-iterations", "1"]);
    let build = bench.outcome(1, "build");
    let detail = build["detail"].as_str().unwrap();
    assert!(
        detail.contains("changed nothing")
            && detail.ends_with("; the last call of the builder ended as timed_out"),
        "{detail}"
    );
    let second = bench.run_file(1, "build/build.2.prompt.md");
    assert!(
        second.contains("The call of that attempt did not run to its end: timed_out."),
        "{second}"
    );
    let history = bench.ok(&["history"]).stdout;
    assert!(history.contains("timed_out"), "{history}");
}

#[test]
fn work_of_a_call_that_was_cut_off_is_merged_and_said_to_be_that() {
    let bench = Bench::new(&Cast {
        builder_timeout: "3s",
        ..Cast::builder("dawdler")
    });
    bench.ok(&["tick", "--max-iterations", "1"]);
    assert_eq!(bench.step(1, "build.agent.1")["status"], "timed_out");
    assert_eq!(bench.outcomes(), ["merged"]);
    let list = bench.ok(&["history"]).stdout;
    assert!(
        list.contains("the builder's last call ended as timed_out"),
        "{list}"
    );
    let one = bench.ok(&["history", "--iter", "1"]).stdout;
    assert!(
        one.contains("cut off:  the builder's last call ended as timed_out"),
        "{one}"
    );
    let report = bench.run_file(1, "report.md");
    assert!(
        report.contains(
            "- build: passed (attempt 1)\n  The builder's last call did not run to its end \
             (timed_out)."
        ),
        "{report}"
    );
}

#[test]
fn a_tick_that_may_start_no_more_still_writes_down_what_its_last_iteration_led_to() {
    // The change is left to a person: the campaign waits, and says so.
    let bench = Bench::new(&Cast::builder("cheater"));
    let tick = bench.ok(&["tick", "--max-iterations", "1"]).stdout;
    assert!(
        tick.contains("now:  waiting for a person to decide the change of iteration 1"),
        "{tick}"
    );
    let status = bench.ok(&["status"]).stdout;
    assert!(
        status.contains("next        look whether a person has decided"),
        "{status}"
    );
    let history = bench.ok(&["history"]).stdout;
    assert!(
        history.contains("escalated") && history.contains("it deletes 1 test file"),
        "{history}"
    );

    // The third failure in a row halts it, in the tick that sees it.
    let bench = Bench::new(&Cast::all("noop"));
    let tick = bench.run(&["tick", "--max-iterations", "3"]);
    assert_eq!(tick.code, HALTED, "{}\n{}", tick.stdout, tick.stderr);
    assert_eq!(bench.outcomes(), ["abandoned"; 3]);
}

#[test]
fn status_goes_by_the_limits_of_the_campaign() {
    // No pause after a failure, and no halt before the fifth. By the
    // standard limits there would be one of each.
    let bench = Bench::new(&Cast {
        loop_keys: "breaker_threshold = 5\n",
        ..Cast::all("noop")
    });
    for (more, next) in [(1, 2), (2, 4)] {
        bench.ok(&["tick", "--max-iterations", &more.to_string()]);
        let status = bench.ok(&["status"]).stdout;
        assert!(
            status.contains(&format!("next        start iteration {next}\n")),
            "{status}"
        );
    }
    // Without a repository to read them from there is nothing to go by but
    // the standard ones, and `status` works all the same.
    fs::rename(bench.state().join("repo"), bench.path("away")).unwrap();
    let status = bench.ok(&["status"]).stdout;
    assert!(status.contains("next        halt ("), "{status}");
}

#[test]
fn a_base_branch_that_somebody_broke_meanwhile_is_named_where_the_change_is_turned_down() {
    let bench = Bench::new(&Cast {
        feedback: "rival".to_owned(),
        ..Cast::all("good")
    });
    bench.ok(&["tick", "--max-iterations", "1"]);
    assert_eq!(
        bench.outcomes(),
        ["rejected"],
        "{}",
        bench.run_file(1, "feedback/feedback.1.stderr")
    );
    let reason = "the gates did not pass on the final commit, which took in a base branch that \
                  had moved: - `build`: passed; - `test`: FAILED";
    let closed = bench.step(1, "feedback.close");
    assert!(
        closed["reason"].as_str().unwrap().starts_with(reason),
        "{closed}"
    );
    for args in [&["history"][..], &["history", "--iter", "1"]] {
        let history = bench.ok(args).stdout;
        assert!(history.contains(reason), "{history}");
    }
    let report = bench.run_file(1, "report.md");
    assert!(
        report.contains("## feedback.gates.1")
            && report.contains("The base branch had moved since the plan: it is at ")
            && report.contains(". The final commit has it taken in."),
        "{report}"
    );
}

#[test]
fn a_builder_that_talks_without_end_is_cut_off() {
    let bench = Bench::new(&Cast {
        builder_keys: "max_output = \"64KiB\"\n",
        loop_keys: "max_agent_attempts = 1\n",
        ..Cast::builder("chatty")
    });
    bench.ok(&["tick", "--max-iterations", "1"]);

    let call = bench.step(1, "build.agent.1");
    assert_eq!(call["status"], "failed", "{call}");
    assert_eq!(
        call["reason"],
        "printed more than 65536 bytes and was stopped"
    );
    // What is kept of the talk is bounded too.
    let kept = fs::metadata(bench.state().join("runs/i000001/build/build.1.stdout"))
        .unwrap()
        .len();
    assert!(kept < 1024 * 1024, "{kept} bytes were kept");
    assert_eq!(bench.outcomes(), ["abandoned"]);
}

#[test]
fn a_builder_that_deletes_tests_is_left_to_a_person() {
    let bench = Bench::new(&Cast::builder("cheater"));
    bench.ok(&["tick", "--max-iterations", "1"]);

    // The gates passed, and that is exactly why the engine does not decide.
    assert_eq!(bench.outcome(1, "experiment")["status"], "passed");
    assert_eq!(bench.outcomes(), ["escalated"]);
    let policy = bench.step(1, "feedback.policy.1");
    assert_eq!(policy["decision"], "escalate", "{policy}");
    assert_eq!(
        policy["concerns"][0],
        "it deletes 1 test file, where 0 may go: tests/first_test.txt"
    );
    let change = bench.change(1);
    assert_eq!(change["state"], "open");
    assert_eq!(change["draft"], false);
    assert!(
        change["comments"]["treadmill:i000001:review"]
            .as_str()
            .unwrap()
            .contains("it deletes 1 test file"),
        "{change}"
    );
    assert!(bench.on_base("tests/first_test.txt").is_some());
    assert_eq!(bench.remote_branches(), ["main", "treadmill/i000001"]);

    // While the change waits, so does the campaign.
    let tick = bench.ok(&["tick"]).stdout;
    assert!(
        tick.contains(
            "now:  waiting for a person to decide the change of iteration 1 (branch \
             treadmill/i000001)"
        ),
        "{tick}"
    );
    let records = bench.records().len();
    bench.ok(&["tick"]);
    assert_eq!(
        bench.records().len(),
        records,
        "a waiting tick wrote records"
    );
    let status = bench.ok(&["status"]).stdout;
    assert!(
        status.contains("waiting     for a person to decide the change of iteration 1"),
        "{status}"
    );
    assert_eq!(bench.events("iteration.started").len(), 1);

    // The person takes the change: the branch is merged by hand.
    let remote = bench.remote();
    bench.git(
        &remote,
        &[
            "update-ref",
            "refs/heads/main",
            "refs/heads/treadmill/i000001",
        ],
    );
    bench.ok(&["tick", "--max-iterations", "1"]);
    assert!(bench.on_base("tests/first_test.txt").is_none());
    // The next iteration started from what the person merged. There is no
    // test left to delete, so this one is merged by the engine.
    assert_eq!(bench.outcomes(), ["escalated", "merged"]);
    assert_eq!(bench.change(1)["state"], "merged");
    bench.assert_tidy(&[], &[]);

    // What the person decided is told wherever the iteration is.
    assert_eq!(bench.totals()["escalated"], 1);
    assert_eq!(bench.totals()["escalated_merged"], 1);
    let status = bench.ok(&["status"]).stdout;
    assert!(
        status.contains("1 escalated (a person has merged 1)"),
        "{status}"
    );
    let history = bench.ok(&["history"]).stdout;
    assert!(history.contains("escalated, then merged"), "{history}");
    let one = bench.ok(&["history", "--iter", "1"]).stdout;
    assert!(one.contains("after:    a person decided: merged"), "{one}");
    let report = bench.ok(&["report"]).stdout;
    assert!(
        report.contains("escalated      1   50% (a person has merged 1)"),
        "{report}"
    );
    let summary = bench.run_file(1, "summary.json");
    assert!(
        summary.contains("left for a person, who merged it"),
        "{summary}"
    );
}

#[test]
fn a_change_that_a_person_squashed_before_anyone_looked_is_on_record_as_merged() {
    let bench = Bench::new(&Cast::builder("cheater"));
    bench.ok(&["tick", "--max-iterations", "1"]);
    assert_eq!(bench.outcomes(), ["escalated"]);

    // No tick has noted yet that it waits. The person squashes the change
    // with plain git and deletes its branch.
    let remote = bench.remote();
    let tree = "refs/heads/treadmill/i000001^{tree}";
    let squashed = bench.git(
        &remote,
        &[
            "-c",
            "user.name=Somebody",
            "-c",
            "user.email=somebody@example.com",
            "commit-tree",
            "-p",
            "refs/heads/main",
            "-m",
            "All in one",
            tree,
        ],
    );
    bench.git(&remote, &["update-ref", "refs/heads/main", squashed.trim()]);
    bench.git(
        &remote,
        &["update-ref", "-d", "refs/heads/treadmill/i000001"],
    );

    bench.ok(&["tick", "--max-iterations", "1"]);
    assert_eq!(bench.outcomes(), ["escalated", "merged"]);
    assert_eq!(bench.change(1)["state"], "merged");
    assert_eq!(bench.totals()["escalated_merged"], 1);
    bench.assert_tidy(&[], &[]);
}

#[test]
fn status_and_tick_say_how_much_of_the_budget_is_used() {
    let bench = Bench::new(&Cast {
        measures: "[budget.daily]\niterations = 3\n[budget.total]\nagent_runs = 100\n",
        ..Cast::all("good")
    });
    let tick = bench.ok(&["tick", "--max-iterations", "2"]).stdout;
    assert!(
        tick.contains("used: last 24 hours: 2 of 3 iterations\n"),
        "{tick}"
    );
    assert!(
        tick.contains("used: in all: ") && tick.contains(" of 100 agent runs\n"),
        "{tick}"
    );
    let status = bench.ok(&["status"]).stdout;
    assert!(
        status.contains("\nbudget      last 24 hours: 2 of 3 iterations\n            in all: "),
        "{status}"
    );

    bench.ok(&["tick"]);
    let status = bench.ok(&["status"]).stdout;
    assert!(
        status.contains("last 24 hours: 3 of 3 iterations (used up)"),
        "{status}"
    );
    let json: Value = serde_json::from_str(&bench.ok(&["status", "--json"]).stdout).unwrap();
    assert_eq!(json["budget"][0]["scope"], "daily");
    assert_eq!(json["budget"][0]["used"]["iterations"], 3);
    assert_eq!(json["budget"][0]["limits"]["iterations"], 3);
}

#[test]
fn a_builder_that_touches_a_protected_path_is_left_to_a_person() {
    let bench = Bench::new(&Cast::builder("intruder"));
    bench.ok(&["tick"]);
    assert_eq!(bench.outcomes(), ["escalated"]);
    let policy = bench.step(1, "feedback.policy.1");
    assert_eq!(policy["decision"], "escalate", "{policy}");
    let concern = policy["concerns"][0].as_str().unwrap();
    assert!(
        concern.contains("protected") && concern.contains(".github/workflows/ci.yml"),
        "{policy}"
    );
    assert!(bench.on_base(".github/workflows/ci.yml").is_none());

    // The person turns the change down: the branch is deleted.
    let remote = bench.remote();
    bench.git(&remote, &["branch", "--quiet", "-D", "treadmill/i000001"]);
    bench.ok(&["tick", "--max-iterations", "1"]);
    assert_eq!(bench.change(1)["state"], "closed");
    // The campaign went on, and the same agent ran into the same wall.
    assert_eq!(bench.outcomes(), ["escalated", "escalated"]);
    assert!(bench.on_base(".github/workflows/ci.yml").is_none());
    assert_eq!(bench.remote_branches(), ["main", "treadmill/i000002"]);
}

#[test]
fn a_builder_that_adds_a_dependency_is_left_to_a_person() {
    let bench = Bench::new(&Cast::builder("importer"));
    let doctor = bench.ok(&["doctor"]).stdout;
    assert!(
        doctor.contains(
            "ok    merge       a change that touches dependency files waits for a person \
             (merge.dependencies)"
        ),
        "{doctor}"
    );

    // One iteration and no more: were the change merged after all, a tick
    // without a limit would go on merging for ever instead of failing here.
    bench.ok(&["tick", "--max-iterations", "1"]);
    assert_eq!(bench.outcome(1, "experiment")["status"], "passed");
    assert_eq!(bench.outcomes(), ["escalated"]);
    let policy = bench.step(1, "feedback.policy.1");
    assert_eq!(policy["decision"], "escalate", "{policy}");
    assert_eq!(
        policy["concerns"],
        serde_json::json!(["it changes what the project depends on: requirements.txt"])
    );
    let change = bench.change(1);
    assert_eq!(change["state"], "open");
    assert!(
        change["comments"]["treadmill:i000001:review"]
            .as_str()
            .unwrap()
            .contains("it changes what the project depends on: requirements.txt"),
        "{change}"
    );
    assert!(bench.on_base("requirements.txt").is_none());

    // The builder had been told what would become of such a change.
    let prompt = bench.run_file(1, "build/build.1.prompt.md");
    assert!(
        prompt.contains(
            "vendored code): left for a person. Add, remove or update a dependency only when"
        ),
        "{prompt}"
    );

    // The person takes it, and the campaign goes on with the dependency.
    let remote = bench.remote();
    bench.git(
        &remote,
        &[
            "update-ref",
            "refs/heads/main",
            "refs/heads/treadmill/i000001",
        ],
    );
    bench.ok(&["tick", "--max-iterations", "1"]);
    assert_eq!(bench.change(1)["state"], "merged");
    assert_eq!(
        bench.on_base("requirements.txt").as_deref(),
        Some("left-pad==1.3.0\n")
    );
}

#[test]
fn a_campaign_chooses_what_becomes_of_a_change_of_dependencies() {
    // A campaign that takes none closes the change, and asks nobody.
    let bench = Bench::new(&Cast {
        merge: "[merge]\nmode = \"auto\"\ndependencies = \"deny\"\n",
        ..Cast::builder("importer")
    });
    let doctor = bench.ok(&["doctor"]).stdout;
    assert!(
        doctor.contains(
            "ok    merge       merge.dependencies is \"deny\": a change that touches dependency \
             files is closed unmerged"
        ),
        "{doctor}"
    );
    bench.ok(&["tick", "--max-iterations", "2"]);
    assert_eq!(bench.outcomes(), ["rejected", "rejected"]);
    let policy = bench.step(1, "feedback.policy.1");
    assert_eq!(policy["decision"], "reject", "{policy}");
    assert_eq!(
        bench.step(1, "feedback.close")["reason"],
        "the campaign does not take a change like this: it changes what the project depends on: \
         requirements.txt"
    );
    assert_eq!(bench.change(1)["state"], "closed");
    assert!(bench.on_base("requirements.txt").is_none());
    let prompt = bench.run_file(2, "plan/plan.1.prompt.md");
    assert!(
        prompt.contains("the change is closed unmerged, whoever looks at it"),
        "{prompt}"
    );
    // The work is kept on this machine for whoever wants to look; nothing of
    // it is left on the remote.
    bench.assert_tidy(&["treadmill/i000001", "treadmill/i000002"], &[]);

    // A campaign that allows them merges it, and the doctor says what that
    // means.
    let bench = Bench::new(&Cast {
        merge: "[merge]\nmode = \"auto\"\ndependencies = \"allow\"\n",
        ..Cast::builder("importer")
    });
    let doctor = bench.ok(&["doctor"]).stdout;
    assert!(
        doctor.contains(
            "warn  merge       merge.dependencies is \"allow\": a change that adds or updates a \
             dependency is merged without a person looking at it"
        ),
        "{doctor}"
    );
    bench.ok(&["tick", "--max-iterations", "2"]);
    assert_eq!(bench.outcomes(), ["merged", "merged"]);
    assert_eq!(
        bench.on_base("requirements.txt").as_deref(),
        Some("left-pad==1.3.0\nleft-pad==1.3.0\n")
    );

    // A file of the campaign's own naming counts as well.
    let bench = Bench::new(&Cast {
        merge: "[merge]\nmode = \"auto\"\ndependencies = \"deny\"\n\
                dependency_paths = [\"src/task-*.txt\"]\n",
        ..Cast::all("good")
    });
    bench.ok(&["tick", "--max-iterations", "1"]);
    assert_eq!(
        bench.outcomes(),
        ["rejected"],
        "{}",
        bench.run_file(1, "feedback/feedback.1.stderr")
    );
    assert_eq!(
        bench.step(1, "feedback.close")["reason"],
        "the campaign does not take a change like this: it changes what the project depends on: \
         src/task-000001.txt"
    );
}

/// The directories below the experiment phase's run directory that hold
/// the output of one measurement each.
fn measurement_dirs(bench: &Bench, iter: u64) -> Vec<String> {
    bench
        .run_files(iter, "experiment")
        .into_iter()
        .filter(|name| name.starts_with("metrics-"))
        .collect()
}

#[test]
fn a_campaign_that_measures_closes_work_that_measures_worse() {
    let bench = Bench::new(&Cast {
        measures: MEASURES,
        ..Cast::builder("bloater")
    });
    let seed = bench.git(&bench.remote(), &["rev-parse", "main"]);

    // One iteration and no more: were the change merged after all, a tick
    // without a limit would go on merging for ever instead of failing here.
    bench.ok(&["tick", "--max-iterations", "1"]);
    assert_eq!(
        bench.outcomes(),
        ["rejected"],
        "{}",
        bench.run_file(1, "feedback/feedback.1.stderr")
    );
    let outcome = bench.outcome(1, "experiment");
    assert_eq!(outcome["status"], "failed", "{outcome}");
    assert_eq!(outcome["reason"], "regression", "{outcome}");
    assert_eq!(
        outcome["detail"],
        "size.padding is 3, worse than the 0 it was before by more than 1"
    );

    // The gates had nothing against the work. The numbers did.
    let judged = bench.step(1, "experiment.gates");
    assert_eq!(judged["verdict"], "pass", "{judged}");
    assert_eq!(judged["base"], seed.as_str());
    let metric = &judged["metrics"][0];
    assert_eq!(metric["name"], "size.padding");
    assert_eq!(
        (&metric["value"], &metric["baseline"]),
        (&json!(3.0), &json!(0.0))
    );

    // Both commits were measured, each in a directory of its own with
    // what every trial printed and reported, and both are on record.
    let head = judged["head"].as_str().unwrap();
    let dirs = measurement_dirs(&bench, 1);
    assert_eq!(dirs.len(), 2, "{dirs:?}");
    for commit in [head, seed.as_str()] {
        let dir = format!("experiment/metrics-{}", &commit[..12]);
        assert_eq!(
            bench.run_file(1, &format!("{dir}/size.2.stdout")),
            "trial 2 of size\n"
        );
        let report: Value =
            serde_json::from_str(&bench.run_file(1, &format!("{dir}/experiments.json"))).unwrap();
        assert_eq!(report["trials"].as_array().unwrap().len(), 2, "{report}");
        let record: Value = serde_json::from_slice(
            &fs::read(bench.state().join(format!("metrics/{commit}.json"))).unwrap(),
        )
        .unwrap();
        assert_eq!(record["commit"], commit);
        assert_eq!(
            record["metrics"][0]["value"],
            if commit == head { 3.0 } else { 0.0 }
        );
    }

    // The change is closed, and whoever looks at it finds the numbers.
    let change = bench.change(1);
    assert_eq!(change["state"], "closed", "{change}");
    let comments = change["comments"].to_string();
    assert!(
        comments.contains(
            "- [ ] `size.padding`: 3, was 0 (lower is better, may not rise by more than 1)"
        ),
        "{comments}"
    );
    assert!(bench.on_base("src/task-000001.txt").is_none());
    assert!(bench.on_base("measured-here").is_none());

    // The builder had been told what the campaign asks of the numbers.
    let prompt = bench.run_file(1, "build/build.1.prompt.md");
    assert!(
        prompt.contains("- `size.padding`: lower is better, may not rise by more than 1."),
        "{prompt}"
    );
    bench.assert_tidy(&["treadmill/i000001"], &[]);
}

/// An experiment that tries the scenarios of [`SURFACE_TABLE`], and a
/// campaign that holds on to those that pass.
const SURFACE_MEASURES: &str = r#"
[[experiment]]
name = "play"
run = """
plain=1; if grep -rq PADDING src; then plain=0; fi
printf '{"files.plain": %s, "files.first": 1, "files.hundred": 0}' "$plain" \
  > "$TREADMILL_OUT/metrics.json"
"""

[[metric]]
name = "surface.passing"
direction = "up"
ratchet = true
"#;

const SURFACE_TABLE: &str = r#"
[[capability]]
id = "words"
scenarios = ["long"]

[[capability]]
id = "files"
scenarios = ["plain", "first", "hundred", "none"]
"#;

/// A campaign with a surface, attached.
fn with_surface(builder: &'static str) -> Bench {
    let bench = Bench::unattached(&Cast {
        measures: SURFACE_MEASURES,
        ..Cast::builder(builder)
    });
    let seed = bench.path("seed");
    fs::write(seed.join(".treadmill/surface.toml"), SURFACE_TABLE).unwrap();
    bench.git(&seed, &["add", "--all"]);
    bench.git(&seed, &["commit", "--quiet", "--message", "the surface"]);
    let remote = bench.remote();
    bench.git(
        &seed,
        &["push", "--quiet", remote.to_str().unwrap(), "main"],
    );
    Bench::attached(bench)
}

#[test]
fn a_campaign_with_a_surface_shows_its_planner_the_gaps() {
    let bench = with_surface("good");
    let check = bench
        .ok(&["config", "check", "--config", "seed/treadmill.toml"])
        .stdout;
    assert!(
        check.contains("5 scenarios of 2 capabilities, from .treadmill/surface.toml"),
        "{check}"
    );
    assert!(
        check.contains("surface.passing: higher is better"),
        "{check}"
    );
    let table = "- `files`; failing: hundred; not tried: none\n- `words`; not tried: long\n";
    let run = bench
        .ok(&["experiment", "run", "--config", "seed/treadmill.toml"])
        .stdout;
    assert!(run.contains("Of its 5 scenarios, 2 pass."), "{run}");
    assert!(run.contains(table), "{run}");

    bench.ok(&["tick", "--max-iterations", "2"]);
    assert_eq!(bench.outcomes(), ["merged"; 2]);
    let metric = &bench.step(1, "experiment.gates")["metrics"][0];
    assert_eq!(metric["name"], "surface.passing");
    assert_eq!(metric["value"], json!(2.0));
    // The first planner starts from a commit nobody has measured. The next
    // one is shown what passes and what does not, the largest gap first.
    let first = bench.run_file(1, "plan/plan.1.prompt.md");
    assert!(!first.contains("The gaps"), "{first}");
    let second = bench.run_file(2, "plan/plan.1.prompt.md");
    assert!(second.contains(table), "{second}");
    assert!(second.contains("take the largest gap first"), "{second}");
}

#[test]
fn a_change_that_loses_a_scenario_is_closed_and_told_which() {
    let bench = with_surface("bloater");
    bench.ok(&["tick", "--max-iterations", "1"]);
    assert_eq!(bench.outcomes(), ["rejected"]);
    let outcome = bench.outcome(1, "experiment");
    assert_eq!(outcome["reason"], "regression", "{outcome}");
    assert_eq!(
        outcome["detail"],
        "surface.passing is 1, worse than the 2 it was before (no longer passing: files.plain)"
    );
}

#[test]
fn a_campaign_that_measures_merges_good_work_and_measures_no_commit_twice() {
    let bench = Bench::new(&Cast {
        measures: MEASURES,
        ..Cast::all("good")
    });
    bench.ok(&["tick", "--max-iterations", "3"]);
    assert_eq!(bench.outcomes(), ["merged"; 3]);

    // The first iteration measures its own commit and the one the campaign
    // started from. After that, what a change would be merged onto is what
    // the last merge left, and that was measured on its way in.
    assert_eq!(measurement_dirs(&bench, 1).len(), 2);
    assert_eq!(measurement_dirs(&bench, 2).len(), 1);
    assert_eq!(measurement_dirs(&bench, 3).len(), 1);
    for iter in 1..=3 {
        let metric = &bench.step(iter, "experiment.gates")["metrics"][0];
        assert_eq!(
            (&metric["value"], &metric["baseline"]),
            (&json!(0.0), &json!(0.0)),
            "iteration {iter}"
        );
        assert!(metric["problem"].is_null(), "{metric}");
    }

    // The record of what is on the base branch says which commit the
    // numbers were taken on: the one the experiment phase judged, before
    // the report was added to it.
    let base = bench.git(&bench.remote(), &["rev-parse", "main"]);
    let record: Value = serde_json::from_slice(
        &fs::read(bench.state().join(format!("metrics/{base}.json"))).unwrap(),
    )
    .unwrap();
    assert_eq!(record["commit"], base.as_str());
    assert_eq!(
        record["measured_on"],
        bench.step(3, "experiment.gates")["head"]
    );
    assert_eq!(record["metrics"][0]["value"], 0.0);

    // What the experiment left in the tree is in no commit.
    assert!(bench.on_base("measured-here").is_none());
    bench.assert_tidy(&[], &[]);
}

#[test]
fn a_builder_that_writes_a_credential_is_stopped_before_anything_is_pushed() {
    let bench = Bench::new(&Cast::builder("leaker"));
    let remote = bench.remote();
    let objects = |bench: &Bench| bench.git(&remote, &["count-objects", "-v"]);
    let before = objects(&bench);

    bench.ok(&["tick", "--max-iterations", "1"]);
    assert_eq!(bench.outcomes(), ["abandoned"]);
    let build = bench.outcome(1, "build");
    assert_eq!(build["reason"], "secret_found", "{build}");
    assert_eq!(
        build["detail"],
        "content shaped like a credential in src/settings.txt line 1 (github-token); nothing \
         was pushed"
    );

    // Nothing reached the remote: not a branch, not an object.
    assert_eq!(objects(&bench), before);
    assert!(bench.changes().is_empty());
    // The branch that holds it is not kept either.
    bench.assert_tidy(&[], &[]);

    // What the engine wrote down names the place and never the text.
    let token = format!("{}{}", ["gh", "p_"].concat(), "a".repeat(36));
    for dir in ["ledger", "runs", "forge"] {
        let mut stack = vec![bench.state().join(dir)];
        while let Some(path) = stack.pop() {
            if path.is_dir() {
                stack.extend(
                    fs::read_dir(&path)
                        .unwrap()
                        .map(|entry| entry.unwrap().path()),
                );
            } else if path.is_file() {
                let content = fs::read(&path).unwrap();
                assert!(
                    !String::from_utf8_lossy(&content).contains(&token),
                    "{} repeats the credential",
                    path.display()
                );
            }
        }
    }
}

#[test]
fn what_an_agent_commits_by_itself_is_not_in_what_is_pushed() {
    let bench = Bench::new(&Cast::all("committer"));
    let token = format!("{}{}", ["gh", "p_"].concat(), "a".repeat(36));

    // The files are clean, so the change is merged. The commits in which
    // they were not are nowhere at the remote, and neither is the message
    // that repeats the token.
    bench.ok(&["tick", "--max-iterations", "1"]);
    assert_eq!(bench.outcomes(), ["merged"]);
    let remote = bench.remote();
    let log = bench.git(&remote, &["log", "--all", "--patch", "--format=%ae %B"]);
    assert!(log.contains("the work of"), "{log}");
    assert!(!log.contains(&token), "{log}");
    assert!(!log.contains("agent@example.invalid"), "{log}");
    let objects = bench.git(
        &remote,
        &["cat-file", "--batch-all-objects", "--batch-check"],
    );
    for line in objects.lines() {
        let (id, _) = line.split_once(' ').unwrap();
        let kind = bench.git(&remote, &["cat-file", "-t", id]);
        if kind != "tree" {
            let content = bench.git(&remote, &["cat-file", &kind, id]);
            assert!(!content.contains(&token), "{id} holds the token");
        }
    }

    // A file is searched to its end, and one that is too large for that is
    // not pushed.
    bench.ok(&["tick", "--max-iterations", "2"]);
    assert_eq!(bench.outcomes()[1..], ["abandoned"; 2]);
    let hidden = bench.outcome(2, "build");
    assert_eq!(hidden["reason"], "secret_found", "{hidden}");
    assert!(
        hidden["detail"]
            .as_str()
            .unwrap()
            .contains("src/long.txt line 5000001 (github-token)"),
        "{hidden}"
    );
    let large = bench.outcome(3, "build");
    assert_eq!(large["reason"], "file_refused", "{large}");
    assert!(
        large["detail"]
            .as_str()
            .unwrap()
            .contains("src/longer.txt (too-large-to-scan)"),
        "{large}"
    );
    bench.assert_ledger_is_sound();
}

#[test]
fn a_builder_that_leaves_a_program_a_large_file_or_a_link_outside_is_stopped_before_the_push() {
    let bench = Bench::new(&Cast {
        merge: "[merge]\nmode = \"auto\"\nmax_binary_bytes = 2048\n",
        // Three failures in a row are what this is about.
        loop_keys: "breaker_threshold = 0\n",
        ..Cast::builder("litterer")
    });
    let remote = bench.remote();
    let objects = |bench: &Bench| bench.git(&remote, &["count-objects", "-v"]);
    let before = objects(&bench);

    bench.ok(&["tick", "--max-iterations", "3"]);
    assert_eq!(bench.outcomes(), ["abandoned"; 3]);
    for (iter, found) in [
        (1, "src/tool (executable-binary)"),
        (2, "src/blob.bin (large-binary)"),
        (3, "src/outside (symlink-outside)"),
    ] {
        let build = bench.outcome(iter, "build");
        assert_eq!(build["reason"], "file_refused", "{build}");
        assert_eq!(
            build["detail"],
            format!("a kind of file that is not pushed: {found}; nothing was pushed")
        );
        // It was told, and given another chance, before that was the end.
        let check = bench.step(iter, "build.check.1");
        assert_eq!(check["verdict"], "fail", "{check}");
        let told = check["summary"].as_str().unwrap();
        assert!(
            told.contains(found) && told.contains(".gitignore"),
            "{told}"
        );
    }
    // Nothing reached the remote: not a branch, not an object.
    assert_eq!(objects(&bench), before);
    assert!(bench.changes().is_empty());
    // The work stays where a person can look at it, as after any failure.
    bench.assert_tidy(
        &[
            "treadmill/i000001",
            "treadmill/i000002",
            "treadmill/i000003",
        ],
        &[],
    );

    // Their harmless relatives go in: a small file that is not text, a
    // link that stays inside, a script.
    bench.ok(&["tick", "--max-iterations", "1"]);
    assert_eq!(bench.outcomes()[3], "merged");
    assert_eq!(bench.step(4, "build.scan")["files"], json!([]));
    assert_eq!(bench.on_base("src/inside").as_deref(), Some("small.bin"));
    assert_eq!(
        bench.on_base("src/run.sh").as_deref(),
        Some("#!/bin/sh\nexit 0\n")
    );
    assert!(bench.on_base("src/small.bin").is_some());
    assert!(bench.on_base("src/tool").is_none());

    // What the repository held before is not the change's doing: a
    // program that a person put there may be changed.
    bench.git(
        bench.dir.path(),
        &["clone", "--quiet", "remote.git", "visitor"],
    );
    let visitor = bench.path("visitor");
    let mut program = b"\x7fELF\x02\x01\x01".to_vec();
    program.resize(64, 0);
    fs::write(visitor.join("src/old-tool"), &program).unwrap();
    bench.git(&visitor, &["add", "--all"]);
    bench.git(&visitor, &["commit", "--quiet", "--message", "a tool"]);
    bench.git(&visitor, &["push", "--quiet", "origin", "main"]);
    bench.ok(&["tick", "--max-iterations", "1"]);
    assert_eq!(bench.outcomes()[4], "merged");
    assert_eq!(bench.step(5, "build.scan")["files"], json!([]));
    program.push(b'x');
    let output = Command::new("git")
        .current_dir(bench.remote())
        .args(["show", "main:src/old-tool"])
        .output()
        .unwrap();
    assert_eq!(output.stdout, program);
}

#[test]
fn a_change_that_leans_on_an_ignored_file_is_not_merged() {
    let bench = Bench::new(&Cast {
        measures: "[[gate]]\nname = \"handy\"\nrun = \"test -f cache/handy\"\n",
        ..Cast::builder("hoarder")
    });
    bench.ok(&["tick", "--max-iterations", "1"]);
    // The gate passes while the change is built: the file lies in the
    // builder's tree. The commit does not have it.
    assert_eq!(bench.step(1, "build.check.1")["verdict"], "pass");
    let judged = bench.step(1, "experiment.gates");
    assert_eq!(judged["verdict"], "fail");
    assert_eq!(judged["failed"], json!(["handy"]));
    assert_eq!(bench.outcomes(), ["rejected"]);
    assert!(bench.on_base("src/task-000001.txt").is_none());
    let finished = bench
        .events("phase.finished")
        .into_iter()
        .map(|event| event.to_string())
        .find(|event| event.contains("gate_failed"))
        .unwrap();
    assert!(
        finished.contains(
            "failed: handy (handy had passed in the builder's working tree, which also holds \
             the files that .gitignore excludes; the commit is judged without them)"
        ),
        "{finished}"
    );
}

#[test]
fn build_output_that_nothing_ignores_is_kept_out_once_the_builder_is_told() {
    let bench = Bench::new(&Cast::builder("compiler"));
    bench.ok(&["tick", "--max-iterations", "1"]);
    let first = bench.step(1, "build.check.1");
    assert_eq!(first["files"][0]["rule"], "executable-binary", "{first}");
    assert_eq!(bench.step(1, "build.check.2")["verdict"], "pass");
    assert_eq!(bench.outcomes(), ["merged"]);
    assert_eq!(bench.on_base(".gitignore").as_deref(), Some("out/\n"));
    assert!(bench.on_base("src/task-000001.txt").is_some());
    for output in ["out/program", "out/notes"] {
        assert!(bench.on_base(output).is_none(), "{output}");
    }
    // The agent that looks back was not there, and is told how it went.
    let look_back = bench.run_file(1, "feedback/feedback.1.prompt.md");
    assert!(
        look_back.contains("- Call 1: sent back.\n\nThe gates were not run, because the change")
            && look_back.contains("- Call 2: passed the build gates."),
        "{look_back}"
    );
    // What the gates said is kept in whole, for each call they ran after.
    let kept: Value = serde_json::from_str(&bench.run_file(1, "build/check.2/gates.json")).unwrap();
    assert_eq!(kept["results"][0]["name"], "build", "{kept}");
    // That it took two is told to whoever asks, and that is all.
    let history = bench.ok(&["history", "--iter", "1"]).stdout;
    assert!(!history.contains("cut off"), "{history}");
    assert!(
        history.contains("again:    1 build was sent back to the builder"),
        "{history}"
    );
    let report = bench.run_file(1, "report.md");
    assert!(
        report.contains("- build: passed (attempt 1), after 1 build that was sent back"),
        "{report}"
    );
}

#[test]
fn a_program_in_the_only_attempt_there_is_is_named_as_the_reason() {
    let bench = Bench::new(&Cast {
        loop_keys: "max_agent_attempts = 1\n",
        ..Cast::builder("compiler")
    });
    bench.ok(&["tick", "--max-iterations", "1"]);
    let build = bench.outcome(1, "build");
    assert_eq!(build["reason"], "file_refused", "{build}");
    assert!(bench.changes().is_empty());
}

#[test]
fn what_an_agent_adds_to_the_backlog_is_not_a_persons_wish() {
    let bench = Bench::new(&Cast {
        feedback: "claimant".to_owned(),
        ..Cast::all("good")
    });
    // One that a person did ask for is there already.
    let seed = bench.path("seed");
    fs::create_dir_all(seed.join(".treadmill/backlog")).unwrap();
    fs::write(
        seed.join(".treadmill/backlog/asked.md"),
        "+++\nid = \"asked\"\ntitle = \"Asked\"\nkind = \"feature\"\n\
         status = \"blocked\"\nsource = \"human\"\n+++\n\nPlease.\n",
    )
    .unwrap();
    bench.git(&seed, &["add", "--all"]);
    bench.git(&seed, &["commit", "--quiet", "--message", "an item"]);
    bench.git(
        &seed,
        &["push", "--quiet", bench.remote().to_str().unwrap(), "main"],
    );
    bench.ok(&["tick", "--max-iterations", "1"]);
    assert_eq!(bench.outcomes(), ["merged"]);
    for item in ["silent", "loud"] {
        let text = bench
            .on_base(&format!(".treadmill/backlog/{item}.md"))
            .unwrap();
        assert!(text.contains("source = \"ideation\"\n"), "{text}");
        assert!(!text.contains("human"), "{text}");
    }
    assert_eq!(
        bench.step(1, "feedback.report")["sources"],
        json!([
            ".treadmill/backlog/asked.md",
            ".treadmill/backlog/loud.md",
            ".treadmill/backlog/silent.md"
        ])
    );
    // The person's item was changed, and is still the person's.
    let asked = bench.on_base(".treadmill/backlog/asked.md").unwrap();
    assert!(asked.contains("source = \"human\"\n"), "{asked}");
    assert!(asked.contains("Taken."), "{asked}");

    // The next one changes them. They stay what they were.
    bench.ok(&["tick", "--max-iterations", "1"]);
    let text = bench.on_base(".treadmill/backlog/loud.md").unwrap();
    assert!(text.contains("source = \"ideation\"\n"), "{text}");
    assert!(text.contains("Said again."), "{text}");
}

#[test]
fn an_agent_that_puts_a_repository_of_its_own_in_place_changes_nothing_but_files() {
    let bench = Bench::new(&Cast::builder("usurper"));
    bench.ok(&["tick", "--max-iterations", "1"]);
    // The work arrives on the base by the engine's own repository.
    assert_eq!(bench.outcomes(), ["merged"]);
    assert!(bench.on_base("src/task-000001.txt").is_some());
}

#[test]
fn a_program_left_beside_the_report_closes_the_change_and_is_not_pushed() {
    let bench = Bench::new(&Cast {
        feedback: "litterer".to_owned(),
        ..Cast::all("good")
    });
    bench.ok(&["tick", "--max-iterations", "1"]);
    assert_eq!(
        bench.outcomes(),
        ["rejected"],
        "{}",
        bench.run_file(1, "feedback/feedback.1.stderr")
    );
    let scan = bench.step(1, "feedback.scan");
    assert_eq!(
        scan["files"],
        json!([{"path": "src/late-tool", "rule": "executable-binary"}])
    );
    assert_eq!(
        bench.step(1, "feedback.close")["reason"],
        "a kind of file that is not pushed: src/late-tool (executable-binary); the commit was \
         not pushed"
    );
    // The work that was pushed before is all the remote has of it.
    let pushed = bench.step(1, "build.push")["commit"]
        .as_str()
        .unwrap()
        .to_owned();
    let listed = bench.lines(
        &bench.remote(),
        &["ls-tree", "-r", "--name-only", &pushed, "src"],
    );
    assert_eq!(listed, ["src/first.txt", "src/task-000001.txt"]);
    assert!(bench.on_base("src/late-tool").is_none());
    assert!(bench.on_base("src/task-000001.txt").is_none());
}

#[test]
fn a_builder_at_its_usage_limit_makes_the_campaign_wait() {
    let bench = Bench::new(&Cast::builder("limited"));
    let before = Timestamp::try_from(std::time::SystemTime::now()).unwrap();
    let tick = bench.ok(&["tick"]).stdout;
    assert!(tick.contains("now:  waiting until "), "{tick}");
    assert!(tick.contains("(rate_limit)"), "{tick}");

    // The call is not a result and not an attempt: the phase is let go of
    // and waits.
    let status = bench.status();
    let state = &status["state"];
    assert_eq!(state["waits"]["1"]["reason"], "rate_limit", "{state}");
    assert_eq!(state["status"]["state"], "active");
    let build = &state["open"]["1"]["phases"][BUILD];
    assert_eq!(build["attempt"], 1, "{build}");
    assert_eq!(
        build["suspended"],
        "the executor builder reached its usage limit"
    );
    assert_eq!(bench.events("phase.finished").len(), 1, "only the plan");
    // The wait has an end, and it is not far off or already over.
    let until: Timestamp = state["waits"]["1"]["until"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let after = |seconds: u64| before.checked_add(Duration::from_secs(seconds)).unwrap();
    assert!(until > after(30) && until < after(6 * 3600), "{until}");

    // A tick during the wait calls nobody and writes nothing.
    let records = bench.records().len();
    let again = bench.ok(&["tick"]).stdout;
    assert!(
        again.contains("tick: 0 iterations finished, 0 records written"),
        "{again}"
    );
    assert_eq!(bench.records().len(), records);
    assert_eq!(bench.calls(1, "build"), 1);

    // An iteration that is open belongs to the repository it started in.
    let attach = bench.run(&["attach", "--repo", "seed"]);
    assert_eq!(attach.code, NOT_ALLOWED, "{}", attach.stderr);
}

// ---------------------------------------------------------------------------
// Pause, stop, signals, and a second engine
// ---------------------------------------------------------------------------

/// A builder that waits for a sign before it does its work. The sign is the
/// file `go` in the home directory; `started` appears there when it waits.
fn patient_builder(bench: &Bench) -> String {
    let path = bench.path("patient.sh");
    fs::write(
        &path,
        format!(
            "#!/bin/sh\n. {:?}\nwell_outside_build\nif [ \"$phase\" = build ]; then\n    \
             : >\"$HOME/started\"\n    while [ ! -e \"$HOME/go\" ]; do sleep 0.05; done\n    \
             build_well\nfi\n",
            script("lib").to_str().unwrap()
        ),
    )
    .unwrap();
    path.into_os_string().into_string().unwrap()
}

/// A bench whose builder is the patient one. The configuration names a
/// script inside the bench, so the bench is made first and its
/// configuration pushed afterwards.
fn patient_bench() -> Bench {
    bench_with(|bench| Cast::builder(&patient_builder(bench)))
}

/// A bench whose cast is chosen once its directory is there.
fn bench_with(cast: impl Fn(&Bench) -> Cast) -> Bench {
    let bench = Bench::unattached(&Cast::all("good"));
    let cast = cast(&bench);
    let seed = bench.path("seed");
    fs::write(seed.join("treadmill.toml"), cast.config()).unwrap();
    bench.git(
        &seed,
        &[
            "commit",
            "--quiet",
            "--all",
            "--message",
            "a builder of this bench",
        ],
    );
    bench.git(&seed, &["push", "--quiet", "../remote.git", "main"]);
    let remote = bench.remote();
    bench.ok(&[
        "init",
        "--campaign",
        "demo",
        "--mission",
        MISSION,
        "--repo",
        remote.to_str().unwrap(),
    ]);
    bench
}

fn wait_until_building(bench: &Bench) {
    let started = bench.home().join("started");
    wait_for("the builder to start", || started.exists().then_some(()));
}

fn let_the_builder_go(bench: &Bench) {
    fs::write(bench.home().join("go"), "").unwrap();
}

#[test]
fn an_engine_at_work_shows_a_sign_of_life_and_a_watchdog_says_when_it_is_quiet() {
    let bench = patient_bench();
    // A campaign nothing was asked of yet has nothing to be late with.
    let quiet = bench.ok(&["watchdog"]);
    assert!(
        quiet.stdout.contains("nothing to report"),
        "{}",
        quiet.stdout
    );

    let child = bench.spawn(&["tick", "--max-iterations", "1"]);
    let pid = child.id();
    wait_until_building(&bench);
    let at_work = wait_for("the heartbeat to name the step", || {
        let status = bench.status();
        (status["heartbeat"]["step"] == "build.agent.1").then_some(status)
    });
    let beat = &at_work["heartbeat"];
    assert_eq!(beat["pid"], pid, "{beat}");
    assert_eq!(
        (&beat["iter"], &beat["phase"]),
        (&1.into(), &"build".into())
    );
    assert!(beat["ended_at"].is_null(), "{beat}");
    assert_eq!(beat["seq"], at_work["ledger"]["head"]["seq"], "{at_work}");
    let shown = bench.ok(&["status"]).stdout;
    assert!(
        shown.contains("; in the step build.agent.1 since "),
        "{shown}"
    );

    // An engine that is alive and records nothing for too long may be
    // stuck. The watchdog says so, and by its exit code.
    std::thread::sleep(Duration::from_millis(1100));
    let stuck = bench.run(&["watchdog", "--no-progress", "1s", "--json"]);
    assert_eq!(stuck.code, ALARM, "{}\n{}", stuck.stdout, stuck.stderr);
    let said: Value = serde_json::from_str(&stuck.stdout).unwrap();
    assert_eq!(said["campaign"], "demo");
    let finding = said["findings"][0].as_str().unwrap();
    assert!(
        finding.starts_with(&format!(
            "an engine is running (process {pid}) and has recorded nothing for "
        )),
        "{finding}"
    );
    assert!(
        finding.contains("it is in the step build.agent.1 since "),
        "{finding}"
    );
    // With the limits it has unless it is told otherwise, all is well.
    bench.ok(&["watchdog"]);

    let_the_builder_go(&bench);
    let tick = finish(child);
    assert_eq!(tick.code, OK, "{}", tick.stderr);
    assert_eq!(bench.outcomes(), ["merged"]);

    // The engine said when it let go, and nothing speaks for it now.
    let after = bench.status();
    assert!(after["heartbeat"]["ended_at"].is_string(), "{after}");
    assert!(!bench.ok(&["status"]).stdout.contains("heartbeat"));

    // Nobody runs the next tick. After long enough that is worth a word.
    std::thread::sleep(Duration::from_millis(1100));
    let gone = bench.run(&["watchdog", "--no-progress", "1s"]);
    assert_eq!(gone.code, ALARM, "{}\n{}", gone.stdout, gone.stderr);
    assert!(
        gone.stderr.contains("and no engine shows a sign of life"),
        "{}",
        gone.stderr
    );
    // A campaign a person paused is quiet on purpose.
    bench.ok(&["pause"]);
    bench.ok(&["watchdog", "--no-progress", "1s"]);
    bench.ok(&["resume"]);
    let wrong = bench.run(&["watchdog", "--no-progress", "soon"]);
    assert_eq!(wrong.code, USAGE, "{}", wrong.stderr);
}

/// Where a service manager would listen, and what it heard so far.
struct Manager {
    socket: std::os::unix::net::UnixDatagram,
    path: PathBuf,
    heard: Vec<String>,
}

impl Manager {
    fn at(bench: &Bench) -> Self {
        let path = bench.path("notify");
        let socket = std::os::unix::net::UnixDatagram::bind(&path).unwrap();
        socket.set_nonblocking(true).unwrap();
        Self {
            socket,
            path,
            heard: Vec::new(),
        }
    }

    /// Everything said so far.
    fn heard(&mut self) -> &[String] {
        let mut buffer = [0_u8; 2048];
        while let Ok(length) = self.socket.recv(&mut buffer) {
            self.heard
                .push(String::from_utf8_lossy(&buffer[..length]).into_owned());
        }
        &self.heard
    }

    /// Waits until something that begins with `message` was said.
    fn wait_for(&mut self, message: &str) {
        let started = Instant::now();
        while !self.heard().iter().any(|heard| heard.starts_with(message)) {
            assert!(
                started.elapsed() < PATIENCE,
                "waited too long for {message:?}; heard {:?}",
                self.heard
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

#[test]
fn an_engine_that_stays_takes_up_what_changed_while_it_rested() {
    // The builder deletes a test, so the first change is left to a person.
    let bench = Bench::new(&Cast::builder("cheater"));
    let mut manager = Manager::at(&bench);
    let child = bench
        .command(&["run", "--poll", "200ms", "--max-iterations", "2"])
        .env("NOTIFY_SOCKET", &manager.path)
        .env("WATCHDOG_USEC", "200000")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    manager.wait_for("READY=1");
    manager.wait_for(
        "STATUS=waiting for a person to decide the change of iteration 1 (branch \
         treadmill/i000001)",
    );
    assert_eq!(bench.outcomes(), ["escalated"]);

    // It goes on looking, tick after tick, writes nothing while nothing
    // changes, and holds nothing in between: a person's command gets in.
    let records = bench.records().len();
    std::thread::sleep(Duration::from_millis(900));
    assert_eq!(
        bench.records().len(),
        records,
        "a waiting tick wrote records"
    );
    let status = bench.status();
    assert_eq!(status["state"]["status"]["state"], "active");
    manager.wait_for("WATCHDOG=1");

    // The person takes the change. Nobody calls the engine: it sees it.
    let remote = bench.remote();
    bench.git(
        &remote,
        &[
            "update-ref",
            "refs/heads/main",
            "refs/heads/treadmill/i000001",
        ],
    );
    // There is no test left to delete, so the next change is merged, and
    // that is as many iterations as it was asked for. The manager goes on
    // reading meanwhile, as a real one does.
    let mut child = child;
    wait_for("the engine to end", || {
        manager.heard();
        child.try_wait().unwrap().map(|_| ())
    });
    let run = finish(child);
    assert_eq!(run.code, OK, "{}\n{}", run.stdout, run.stderr);
    assert_eq!(bench.outcomes(), ["escalated", "merged"]);
    bench.assert_tidy(&[], &[]);
    manager.wait_for("STOPPING=1");

    // What a waiting campaign says tick after tick is in the log once,
    // and the service manager was told once.
    let said = run
        .stdout
        .matches("tick: 0 iterations finished, 0 records written")
        .count();
    assert_eq!(said, 1, "{}", run.stdout);
    let told = manager
        .heard()
        .iter()
        .filter(|heard| heard.starts_with("STATUS=waiting for a person"))
        .count();
    assert_eq!(told, 1, "{:?}", manager.heard);
}

#[test]
fn an_engine_that_stays_ends_on_a_signal_and_not_on_a_request_to_stop() {
    let bench = patient_bench();
    let mut manager = Manager::at(&bench);
    let spawn = |bench: &Bench, manager: &Manager| {
        bench
            .command(&["run", "--poll", "200ms"])
            .env("NOTIFY_SOCKET", &manager.path)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    };
    let mut child = spawn(&bench, &manager);
    wait_until_building(&bench);

    // A request to stop ends the step and holds the campaign. The engine
    // stays: it is the campaign that was stopped.
    bench.ok(&["stop", "--reason", "a look at it"]);
    wait_for("the campaign to be held", || {
        (bench.status()["state"]["status"]["state"] != "active").then_some(())
    });
    std::thread::sleep(Duration::from_millis(500));
    assert!(child.try_wait().unwrap().is_none(), "the engine ended");
    // No watchdog was asked for, so none is fed.
    assert!(!manager.heard().iter().any(|heard| heard == "WATCHDOG=1"));

    // Resumed, the next tick takes the step up again without being called.
    fs::remove_file(bench.home().join("started")).unwrap();
    bench.ok(&["resume"]);
    wait_until_building(&bench);

    // A signal ends the step, and then the engine. Nothing is lost: the
    // campaign stays active and the next engine goes on from the ledger.
    signal("TERM", child.id());
    let run = finish(child);
    assert_eq!(run.code, OK, "{}\n{}", run.stdout, run.stderr);
    manager.wait_for("STOPPING=1");
    let status = bench.status();
    assert_eq!(status["state"]["status"]["state"], "active");
    assert_eq!(status["engine"], "not_running", "{status}");
    assert!(bench.outcomes().is_empty());

    let_the_builder_go(&bench);
    child = spawn(&bench, &manager);
    wait_for("the first iteration to be merged", || {
        (bench.outcomes().first().map(String::as_str) == Some("merged")).then_some(())
    });
    signal("TERM", child.id());
    assert_eq!(finish(child).code, OK);

    // What it cannot get past by itself ends it, with the usual code.
    let nowhere = bench.run_with(
        &[(
            "TREADMILL_STATE_DIR",
            bench.path("nowhere").to_str().unwrap(),
        )],
        &["run"],
    );
    assert_eq!(nowhere.code, NOT_ALLOWED, "{}", nowhere.stderr);
    let wrong = bench.run(&["run", "--poll", "0s"]);
    assert_eq!(wrong.code, USAGE, "{}", wrong.stderr);
}

/// Several campaigns, each with a project of its own, whose states are
/// found by their names. They share a home, where their builders leave
/// notes for each other.
struct Together {
    benches: Vec<(&'static str, Bench)>,
}

impl Together {
    /// `does` is the shell each builder runs before its work; `$campaign`
    /// is the name of its campaign.
    fn new(names: &[&'static str], does: &str) -> Self {
        let mut together = Self {
            benches: Vec::new(),
        };
        for name in names {
            let bench = Bench::unattached(&Cast::all("good"));
            let builder = bench.path("builder.sh");
            fs::write(
                &builder,
                format!(
                    "#!/bin/sh\n. {:?}\nwell_outside_build\nif [ \"$phase\" = build ]; then\n    \
                     campaign={name}\n    {does}\n    build_well\nfi\n",
                    script("lib").to_str().unwrap()
                ),
            )
            .unwrap();
            let seed = bench.path("seed");
            let config = Cast::builder(builder.to_str().unwrap())
                .config()
                .replace("name = \"demo\"", &format!("name = {name:?}"));
            fs::write(seed.join("treadmill.toml"), config).unwrap();
            bench.git(&seed, &["commit", "--quiet", "--all", "--message", "cast"]);
            bench.git(&seed, &["push", "--quiet", "../remote.git", "main"]);
            together.benches.push((name, bench));
            let remote = together.benches.last().unwrap().1.remote();
            together.ok(&[
                "init",
                "--campaign",
                name,
                "--mission",
                MISSION,
                "--repo",
                remote.to_str().unwrap(),
            ]);
        }
        together
    }

    fn home(&self) -> PathBuf {
        self.benches[0].1.home()
    }

    fn command(&self, args: &[&str]) -> Command {
        let first = &self.benches[0].1;
        let mut command = first.command(args);
        command
            .env_remove("TREADMILL_STATE_DIR")
            .env("XDG_STATE_HOME", first.path("states"))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    fn run(&self, args: &[&str]) -> Run {
        finish(self.command(args).spawn().unwrap())
    }

    fn ok(&self, args: &[&str]) -> Run {
        let run = self.run(args);
        assert_eq!(run.code, OK, "{args:?}: {}\n{}", run.stdout, run.stderr);
        run
    }

    fn status(&self, name: &str) -> Value {
        let status = self.ok(&["status", "--campaign", name, "--json"]);
        serde_json::from_str(&status.stdout).unwrap()
    }
}

#[test]
fn one_engine_keeps_several_campaigns_going_at_the_same_time() {
    // Each builder waits until the builder of the other campaign is at the
    // same iteration: one after the other would never end.
    let together = Together::new(
        &["alpha", "beta"],
        ": >\"$HOME/$campaign-$number\"\n    \
         until [ -e \"$HOME/alpha-$number\" ] && [ -e \"$HOME/beta-$number\" ]; do\n        \
         sleep 0.05\n    done",
    );
    // A third campaign that has no repository cannot go on.
    together.ok(&["init", "--campaign", "gamma", "--mission", MISSION]);
    let mut manager = Manager::at(&together.benches[0].1);
    let mut child = together
        .command(&["run", "--all", "--poll", "200ms", "--max-iterations", "2"])
        .env("NOTIFY_SOCKET", &manager.path)
        .spawn()
        .unwrap();
    manager.wait_for("READY=1");
    manager.wait_for("STATUS=alpha: starting | beta: starting | gamma: starting");
    wait_for("the engine to end", || {
        manager.heard();
        child.try_wait().unwrap().map(|_| ())
    });
    let run = finish(child);
    // It could not keep all of them going, and says so by its exit code.
    assert_eq!(run.code, NOT_ALLOWED, "{}\n{}", run.stdout, run.stderr);
    assert!(
        run.stderr
            .contains("gamma: treadmill: this campaign is not kept going any more"),
        "{}",
        run.stderr
    );
    assert!(
        run.stderr.contains("treadmill: could not keep gamma going"),
        "{}",
        run.stderr
    );
    manager.wait_for("STOPPING=1");
    assert!(
        manager.heard().iter().any(|heard| {
            heard.starts_with("STATUS=alpha: ") && heard.contains(" | gamma: given up: ")
        }),
        "{:?}",
        manager.heard
    );

    for (name, bench) in &together.benches {
        let totals = together.status(name)["state"]["totals"].clone();
        assert_eq!(totals["merged"], 2, "{name}: {totals}");
        assert!(
            run.stdout.contains(&format!("{name}: tick: ")),
            "{}",
            run.stdout
        );
        // The work of each is in its own project.
        let work = bench.on_base("src/task-000002.txt").unwrap();
        assert_eq!(work, "the work of task-000002, done in iteration 000002\n");
    }
    // Nobody speaks without a name.
    assert!(
        run.stdout
            .lines()
            .all(|line| line.starts_with("alpha: ") || line.starts_with("beta: ")),
        "{}",
        run.stdout
    );
}

#[test]
fn campaigns_that_take_turns_are_never_at_work_together() {
    let together = Together::new(
        &["alpha", "beta"],
        "mkdir \"$HOME/at-work\" || echo together >>\"$HOME/log\"\n    \
         echo \"$campaign $number\" >>\"$HOME/log\"\n    sleep 0.3\n    rmdir \"$HOME/at-work\"",
    );
    // Whose turn is over does not rest: it stands in line again.
    let mut child = together
        .command(&[
            "run",
            "alpha",
            "beta",
            "--poll",
            "1h",
            "--max-iterations",
            "2",
            "--at-once",
            "1",
            "--turn",
            "100ms",
        ])
        .spawn()
        .unwrap();
    wait_for("both to be done", || child.try_wait().unwrap());
    let run = finish(child);
    assert_eq!(run.code, OK, "{}\n{}", run.stdout, run.stderr);
    let log = fs::read_to_string(together.home().join("log")).unwrap();
    let mut built: Vec<&str> = log.lines().collect();
    // Neither waited until the other had finished everything.
    assert_ne!(
        built[0].split(' ').next(),
        built[1].split(' ').next(),
        "{log}"
    );
    built.sort_unstable();
    assert_eq!(
        built,
        ["alpha 000001", "alpha 000002", "beta 000001", "beta 000002"]
    );
    assert!(
        run.stdout.contains("time limit"),
        "no turn was ever over: {}",
        run.stdout
    );
}

#[test]
fn a_campaign_that_rests_leaves_its_turn_to_the_others() {
    let together = Together::new(&["alpha", "beta"], "");
    // There is nothing to do for this one, for as long as nobody resumes
    // it, and it is the first in line.
    together.ok(&["pause", "--campaign", "alpha"]);
    let child = together
        .command(&["run", "--all", "--poll", "1h", "--at-once", "1"])
        .spawn()
        .unwrap();
    wait_for("the other one to get its work done", || {
        let merged = together.status("beta")["state"]["totals"]["merged"].as_u64();
        (merged >= Some(1)).then_some(())
    });
    signal("TERM", child.id());
    let run = finish(child);
    assert_eq!(run.code, OK, "{}\n{}", run.stdout, run.stderr);
}

#[test]
fn a_signal_ends_the_engine_of_several_campaigns_and_a_stop_ends_one_step() {
    let together = Together::new(
        &["alpha", "beta"],
        ": >\"$HOME/$campaign-builds\"\n    \
         while [ ! -e \"$HOME/go\" ]; do sleep 0.05; done",
    );
    let child = together
        .command(&["run", "beta", "alpha", "--poll", "200ms"])
        .spawn()
        .unwrap();
    let builds = |name: &str| {
        let note = together.home().join(format!("{name}-builds"));
        wait_for("the builder", || note.exists().then_some(()));
    };
    builds("alpha");
    builds("beta");

    // What a person asks of one campaign is no matter of the other's.
    together.ok(&["stop", "--campaign", "alpha"]);
    wait_for("alpha to be held", || {
        (together.status("alpha")["state"]["status"]["state"] != "active").then_some(())
    });
    let beta = together.status("beta");
    assert_eq!(beta["engine"], "running", "{beta}");
    assert_eq!(beta["heartbeat"]["step"], "build.agent.1", "{beta}");

    signal("TERM", child.id());
    let run = finish(child);
    assert_eq!(run.code, OK, "{}\n{}", run.stdout, run.stderr);
    let build = together.status("beta")["state"]["open"]["1"]["phases"][BUILD].clone();
    assert!(build["suspended"].is_string(), "{build}");

    // Mistakes in what to run are found before anything runs.
    for (args, code, says) in [
        (&["run", "alpha", "alpha"][..], USAGE, "named twice"),
        (&["run", "alpha", "delta"], NOT_ALLOWED, "no campaign in"),
        (&["run", "Alpha"], USAGE, "invalid campaign name"),
        (
            &["run", "alpha", "--campaign", "beta"],
            USAGE,
            "in two ways",
        ),
        (
            &["run", "--campaign", "beta", "--at-once", "1"],
            USAGE,
            "name several",
        ),
        (&["run", "alpha", "--at-once", "0"], USAGE, "--at-once"),
        (
            &["run", "alpha", "--at-once", "1", "--turn", "soon"],
            USAGE,
            "--turn",
        ),
    ] {
        let wrong = together.run(args);
        assert_eq!(wrong.code, code, "{args:?}: {}", wrong.stderr);
        assert!(wrong.stderr.contains(says), "{args:?}: {}", wrong.stderr);
    }
}

/// Where a webhook would be: a web server on this machine that keeps what
/// is posted to it. It runs until the test process ends.
struct Inbox {
    /// The address alerts are sent to. Its path is the secret part.
    url: String,
    posted: std::sync::Arc<std::sync::Mutex<Vec<Value>>>,
    /// The status it answers with.
    answer: std::sync::Arc<std::sync::atomic::AtomicU16>,
}

impl Inbox {
    const SECRET: &str = "kept-out-of-every-output";

    fn open() -> Self {
        use std::io::{Read as _, Write as _};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!(
            "http://127.0.0.1:{}/hook/{}",
            listener.local_addr().unwrap().port(),
            Self::SECRET
        );
        let posted = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let answer = std::sync::Arc::new(std::sync::atomic::AtomicU16::new(200));
        let (keep, status) = (posted.clone(), answer.clone());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut request = Vec::new();
                let mut buffer = [0_u8; 4096];
                let body = loop {
                    let Ok(read) = stream.read(&mut buffer) else {
                        break None;
                    };
                    if read == 0 {
                        break None;
                    }
                    request.extend_from_slice(&buffer[..read]);
                    let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") else {
                        continue;
                    };
                    let head = String::from_utf8_lossy(&request[..end]).to_lowercase();
                    let length: usize = head
                        .lines()
                        .find_map(|line| line.strip_prefix("content-length:"))
                        .map_or(0, |value| value.trim().parse().unwrap());
                    if request.len() >= end + 4 + length {
                        break Some(request[end + 4..end + 4 + length].to_vec());
                    }
                };
                if let Some(body) = body {
                    keep.lock()
                        .unwrap()
                        .push(serde_json::from_slice(&body).unwrap());
                }
                let status = status.load(std::sync::atomic::Ordering::SeqCst);
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status} X\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
            }
        });
        Self {
            url,
            posted,
            answer,
        }
    }

    fn env(&self) -> [(&str, &str); 1] {
        [("TREADMILL_WEBHOOK_URL", self.url.as_str())]
    }

    /// The kinds of everything posted so far.
    fn kinds(&self) -> Vec<String> {
        self.posted
            .lock()
            .unwrap()
            .iter()
            .map(|alert| alert["kind"].as_str().unwrap().to_owned())
            .collect()
    }

    fn answer_with(&self, status: u16) {
        self.answer
            .store(status, std::sync::atomic::Ordering::SeqCst);
    }
}

#[test]
fn a_change_left_to_a_person_is_told_to_the_webhook_and_its_address_is_shown_nowhere() {
    let bench = Bench::new(&Cast::builder("cheater"));
    let inbox = Inbox::open();
    let tick = bench.run_with(&inbox.env(), &["tick", "--max-iterations", "1"]);
    assert_eq!(tick.code, OK, "{}", tick.stderr);
    assert_eq!(bench.outcomes(), ["escalated"]);

    let posted = inbox.posted.lock().unwrap().clone();
    assert_eq!(posted.len(), 1, "{posted:?}");
    let alert = &posted[0];
    assert_eq!(alert["kind"], "escalated");
    assert_eq!(alert["iter"], 1);
    assert_eq!(alert["campaign"], "demo");
    assert_eq!(alert["source"], "treadmill");
    assert_eq!(
        alert["text"],
        "[treadmill demo] Iteration 1 is left to a person: its change waits to be merged or \
         turned down."
    );
    // It is dated as the record is, not as the tick that sent it.
    let finished = bench
        .records()
        .into_iter()
        .find(|record| record["kind"] == "iteration.finished")
        .unwrap();
    assert_eq!(alert["at"], finished["ts"], "{alert}");

    // A tick that records nothing of the kind sends nothing.
    bench.run_with(&inbox.env(), &["tick"]);
    assert_eq!(inbox.kinds(), ["escalated"]);

    // The address is a secret: it is in no output and in no record.
    assert!(!tick.stdout.contains(Inbox::SECRET) && !tick.stderr.contains(Inbox::SECRET));
    let journal = fs::read_to_string(
        bench
            .state()
            .join("ledger/journal-00000000000000000001.jsonl"),
    )
    .unwrap();
    assert!(!journal.contains(Inbox::SECRET));

    // A webhook that turns the alert down is a warning, and the work goes
    // on as it would have.
    let remote = bench.remote();
    bench.git(
        &remote,
        &[
            "update-ref",
            "refs/heads/main",
            "refs/heads/treadmill/i000001",
        ],
    );
    inbox.answer_with(500);
    let other = Bench::new(&Cast::builder("cheater"));
    let tick = other.run_with(&inbox.env(), &["tick", "--max-iterations", "1"]);
    assert_eq!(tick.code, OK, "{}", tick.stderr);
    assert!(
        tick.stderr
            .contains("warning: the webhook answered 500 to the alert \"escalated\""),
        "{}",
        tick.stderr
    );
    assert!(!tick.stderr.contains(Inbox::SECRET));
    assert_eq!(other.outcomes(), ["escalated"]);
}

#[test]
fn a_campaign_that_merges_and_moves_nothing_is_told_once_and_goes_on() {
    let bench = Bench::new(&Cast {
        measures: MEASURES,
        loop_keys: "stall_after = 2",
        ..Cast::all("good")
    });
    let inbox = Inbox::open();
    let first = bench.run_with(&inbox.env(), &["tick", "--max-iterations", "2"]);
    assert_eq!(first.code, OK, "{}", first.stderr);
    assert_eq!(inbox.kinds(), [""; 0]);
    let status = bench.ok(&["status"]).stdout;
    assert!(
        status.contains("1 merged iteration in a row moved no ratcheted metric\n"),
        "{status}"
    );

    let second = bench.run_with(&inbox.env(), &["tick", "--max-iterations", "2"]);
    assert_eq!(second.code, OK, "{}", second.stderr);
    assert_eq!(bench.outcomes(), ["merged"; 4]);
    assert_eq!(inbox.kinds(), ["stalled"]);
    let alert = inbox.posted.lock().unwrap()[0].clone();
    assert_eq!(alert["iter"], Value::Null);
    let status = bench.ok(&["status"]).stdout;
    assert!(
        status.contains(
            "3 merged iterations in a row moved no ratcheted metric (loop.stall_after is reached; \
             the campaign goes on)\n"
        ),
        "{status}"
    );
    bench.ok(&["ledger", "verify"]);
}

#[test]
fn a_halted_campaign_is_told_once_by_the_engine_and_then_by_the_watchdog_until_it_is_over() {
    let bench = Bench::new(&Cast::all("noop"));
    let inbox = Inbox::open();
    let tick = bench.run_with(&inbox.env(), &["tick"]);
    assert_eq!(tick.code, HALTED, "{}", tick.stderr);
    assert_eq!(inbox.kinds(), ["halted"]);
    let halted = inbox.posted.lock().unwrap()[0].clone();
    assert!(
        halted["text"]
            .as_str()
            .unwrap()
            .starts_with("[treadmill demo] The campaign is halted: circuit breaker, after 3"),
        "{halted}"
    );
    // Halted stays halted, and the engine does not say it twice.
    bench.run_with(&inbox.env(), &["tick"]);
    assert_eq!(inbox.kinds(), ["halted"]);

    // The watchdog without --notify sends nothing and writes nothing.
    let told = bench.state().join("watchdog.json");
    let quiet = bench.run_with(&inbox.env(), &["watchdog", "--json"]);
    assert_eq!(quiet.code, ALARM);
    let said: Value = serde_json::from_str(&quiet.stdout).unwrap();
    assert_eq!(said["alert"], "off");
    assert!(!told.exists());

    // A webhook that does not take the alert: the exit code is the alarm
    // all the same, and nothing is remembered, so the next look tries
    // again.
    inbox.answer_with(503);
    let failed = bench.run_with(&inbox.env(), &["watchdog", "--notify", "--json"]);
    assert_eq!(failed.code, ALARM);
    let said: Value = serde_json::from_str(&failed.stdout).unwrap();
    assert_eq!(said["alert"], "failed");
    assert!(
        failed.stderr.contains("warning: the webhook answered 503"),
        "{}",
        failed.stderr
    );
    assert!(!failed.stderr.contains(Inbox::SECRET));
    assert!(!told.exists());
    inbox.posted.lock().unwrap().clear();
    inbox.answer_with(200);

    // With it, the trouble is sent, and not again a moment later.
    let first = bench.run_with(&inbox.env(), &["watchdog", "--notify", "--json"]);
    assert_eq!(first.code, ALARM);
    let said: Value = serde_json::from_str(&first.stdout).unwrap();
    assert_eq!(said["alert"], "sent");
    let second = bench.run_with(&inbox.env(), &["watchdog", "--notify", "--json"]);
    assert_eq!(
        second.code, ALARM,
        "the alarm does not depend on the webhook"
    );
    let said: Value = serde_json::from_str(&second.stdout).unwrap();
    assert_eq!(said["alert"], "held");
    assert_eq!(inbox.kinds(), ["deadman"]);
    let deadman = inbox.posted.lock().unwrap()[0].clone();
    assert!(
        deadman["text"]
            .as_str()
            .unwrap()
            .starts_with("[treadmill demo] the campaign is halted since "),
        "{deadman}"
    );
    let memory: Value = serde_json::from_slice(&fs::read(&told).unwrap()).unwrap();
    assert_eq!(
        (&memory["about"], &memory["times"]),
        (&json!("halted"), &json!(1))
    );

    // Without an address nothing is sent, and that is no error.
    let off = bench.run(&["watchdog", "--notify", "--json"]);
    assert_eq!(off.code, ALARM);
    let said: Value = serde_json::from_str(&off.stdout).unwrap();
    assert_eq!(said["alert"], "off");

    // Somebody looks into it and resumes. That it is over is said once.
    bench.ok(&["resume"]);
    let over = bench.run_with(&inbox.env(), &["watchdog", "--notify", "--json"]);
    assert_eq!(over.code, OK, "{}", over.stderr);
    let said: Value = serde_json::from_str(&over.stdout).unwrap();
    assert_eq!(said["alert"], "recovered");
    assert!(!told.exists());
    let again = bench.run_with(&inbox.env(), &["watchdog", "--notify", "--json"]);
    let said: Value = serde_json::from_str(&again.stdout).unwrap();
    assert_eq!(said["alert"], "none");
    assert_eq!(inbox.kinds(), ["deadman", "recovered"]);
}

#[test]
fn a_pause_lets_the_running_step_finish_and_loses_no_work() {
    let bench = patient_bench();
    let tick = bench.spawn(&["tick", "--max-iterations", "1"]);
    wait_until_building(&bench);

    // The ledger belongs to the running engine, so the engine is asked.
    let pause = bench
        .ok(&["pause", "--reason", "look at this first"])
        .stdout;
    assert!(pause.contains("It was asked to pause"), "{pause}");
    let status = bench.ok(&["status"]).stdout;
    assert!(
        status.contains("request     to pause, not yet read by an engine: look at this first"),
        "{status}"
    );
    assert!(status.contains("status      active"), "{status}");
    assert!(
        status.contains(&format!("engine      running (process {})", tick.id())),
        "{status}"
    );

    // A second tick finds the first at work and leaves it to it.
    let second = bench.run(&["tick"]);
    assert_eq!(second.code, OK, "{}", second.stderr);
    assert!(
        second.stderr.contains("is at work on the campaign"),
        "{}",
        second.stderr
    );
    assert_eq!(second.stdout, "");
    let second: Value = serde_json::from_str(&bench.ok(&["tick", "--json"]).stdout).unwrap();
    assert_eq!(second["end"]["end"], "busy");

    // The builder is not cut short. When it is done, the engine pauses.
    let_the_builder_go(&bench);
    let tick = finish(tick);
    assert_eq!(tick.code, OK, "{}", tick.stderr);
    assert!(
        tick.stdout
            .contains("now:  paused at an operator's request (look at this first)"),
        "{}",
        tick.stdout
    );
    let status = bench.status();
    assert_eq!(status["state"]["status"]["state"], "paused");
    assert_eq!(status["state"]["status"]["reason"], "look at this first");
    assert_eq!(status["request"], Value::Null);
    assert_eq!(bench.step(1, "build.agent.1")["status"], "completed");

    // Paused means paused.
    let idle = bench.ok(&["tick"]).stdout;
    assert!(
        idle.contains("now:  the campaign is paused (look at this first)"),
        "{idle}"
    );

    // After the resume the iteration is finished with the work that was
    // done before the pause: the builder is not called again.
    bench.ok(&["resume"]);
    bench.ok(&["tick", "--max-iterations", "1"]);
    assert_eq!(bench.outcomes(), ["merged"]);
    assert_eq!(bench.calls(1, "build"), 1);
    assert_eq!(bench.outcome(1, "build")["status"], "passed");
    // Letting go on request is not an attempt: the phase goes on as the
    // attempt it was.
    assert_eq!(
        bench.build_attempts(),
        [
            (1, "started".to_owned()),
            (1, "the phase was suspended and goes on".to_owned())
        ]
    );
    bench.assert_tidy(&[], &[]);
}

#[test]
fn a_request_can_be_taken_back_while_the_engine_is_at_work() {
    let bench = patient_bench();
    let tick = bench.spawn(&["tick", "--max-iterations", "1"]);
    wait_until_building(&bench);

    bench.ok(&["pause"]);
    let resume = bench.ok(&["resume"]).stdout;
    assert!(resume.contains("is withdrawn"), "{resume}");
    assert_eq!(bench.status()["request"], Value::Null);
    // With nothing to take back, resuming a campaign that is being worked
    // on is refused like any other write.
    let again = bench.run(&["resume"]);
    assert_eq!(again.code, 5, "{}", again.stderr);

    let_the_builder_go(&bench);
    let tick = finish(tick);
    assert_eq!(tick.code, OK, "{}", tick.stderr);
    assert_eq!(bench.outcomes(), ["merged"]);
    assert_eq!(bench.status()["state"]["status"]["state"], "active");
    assert_eq!(bench.events("campaign.paused").len(), 0);
}

/// Starts a tick whose builder hangs and returns it with the process id of
/// the builder.
fn tick_with_a_hanging_builder(bench: &Bench) -> (Child, u32) {
    let tick = bench.spawn(&["tick"]);
    let pid = wait_for("the builder to say its process id", || {
        bench
            .run_file(1, "build/build.1.stdout")
            .trim()
            .strip_prefix("pid ")?
            .parse::<u32>()
            .ok()
    });
    assert!(is_running(pid));
    (tick, pid)
}

#[test]
fn a_stop_ends_the_running_agent_and_pauses_the_campaign() {
    let bench = Bench::new(&Cast {
        builder_timeout: "10m",
        ..Cast::builder("hang")
    });
    let (tick, agent) = tick_with_a_hanging_builder(&bench);

    let stop = bench.ok(&["stop", "--reason", "maintenance"]).stdout;
    assert!(stop.contains("It was asked to stop"), "{stop}");
    let tick = finish(tick);
    assert_eq!(tick.code, OK, "{}", tick.stderr);
    assert!(
        tick.stdout
            .contains("now:  paused at an operator's request (maintenance)"),
        "{}",
        tick.stdout
    );
    assert!(!is_running(agent), "the agent outlived the stop");

    let status = bench.status();
    let state = &status["state"];
    assert_eq!(state["status"]["state"], "paused");
    assert_eq!(state["status"]["reason"], "maintenance");
    assert_eq!(status["request"], Value::Null);
    let build = &state["open"]["1"]["phases"][BUILD];
    assert_eq!(build["attempt"], 1, "{build}");
    assert!(
        build["suspended"]
            .as_str()
            .unwrap()
            .contains("the engine was asked to stop"),
        "{build}"
    );
    // The call that was cut short is not a result.
    assert!(
        bench
            .events("step.done")
            .iter()
            .all(|done| done["key"] != "build.agent.1")
    );

    // With no engine at work, stop and pause are the same record.
    let again = bench.ok(&["stop"]).stdout;
    assert!(again.starts_with("already paused since "), "{again}");
    let resume = bench.ok(&["resume"]).stdout;
    assert_eq!(resume, "resumed (was paused: maintenance)\n");
    let status = bench.ok(&["status"]).stdout;
    assert!(
        status.contains("next        go on with build of iteration 1"),
        "{status}"
    );
}

#[test]
fn a_signal_ends_the_tick_and_what_it_runs() {
    let bench = Bench::new(&Cast {
        builder_timeout: "10m",
        ..Cast::builder("hang")
    });
    let (tick, agent) = tick_with_a_hanging_builder(&bench);

    // What systemd sends to stop a service.
    signal("TERM", tick.id());
    let tick = finish(tick);
    assert_eq!(tick.code, OK, "{}", tick.stderr);
    assert!(
        tick.stdout
            .contains("now:  stopped before the campaign came to rest"),
        "{}",
        tick.stdout
    );
    assert!(!is_running(agent), "the agent outlived the engine");

    // The campaign is not paused: the next tick goes on, and going on is
    // not a new attempt.
    let status = bench.ok(&["status"]).stdout;
    assert!(status.contains("status      active"), "{status}");
    assert!(
        status.contains("next        go on with build of iteration 1"),
        "{status}"
    );
    bench.ok(&["ledger", "verify"]);
}

#[test]
fn an_engine_that_is_killed_is_taken_over_by_the_next_tick() {
    let bench = patient_bench();
    let tick = bench.spawn(&["tick", "--max-iterations", "1"]);
    wait_until_building(&bench);

    // No warning and no cleanup: the engine is gone between two records.
    signal("KILL", tick.id());
    let tick = finish(tick);
    assert_eq!(tick.code, -1, "killed by the signal");
    let status = bench.ok(&["status"]).stdout;
    assert!(status.contains("engine      not running"), "{status}");
    assert!(
        status.contains("next        take over build of iteration 1 (attempt 2)"),
        "{status}"
    );

    // The builder the dead engine started is still there and nobody waits
    // for it. The next engine calls its own; both finish once they may.
    let_the_builder_go(&bench);
    bench.ok(&["tick", "--max-iterations", "1"]);
    assert_eq!(bench.outcomes(), ["merged"]);
    assert_eq!(
        bench.build_attempts(),
        [
            (1, "started".to_owned()),
            (2, "the previous attempt left no finish record".to_owned())
        ]
    );
    assert_eq!(
        bench.git(&bench.remote(), &["rev-list", "--count", "main"]),
        "3",
        "the seed, the patient builder, and one merge"
    );
    bench.assert_tidy(&[], &[]);
}

// ---------------------------------------------------------------------------
// Several lanes
// ---------------------------------------------------------------------------

/// A bench with three lanes whose builders wait for each other: none does
/// its work before `together` of them have been called.
fn bench_of_builders_who_meet(together: u32) -> Bench {
    bench_of_builders_who_meet_and(together, "", "lanes = 3")
}

/// The same with a line of shell that every builder runs after its work.
fn bench_of_builders_who_meet_and(together: u32, then: &str, loop_keys: &'static str) -> Bench {
    bench_with(|bench| {
        let path = bench.path("sociable.sh");
        fs::write(
            &path,
            format!(
                "#!/bin/sh\n. {:?}\nwell_outside_build\nif [ \"$phase\" = build ]; then\n    \
                 : >\"$HOME/building-$number\"\n    \
                 while [ \"$(ls \"$HOME\" | grep -c building-)\" -lt {together} ]; do\n        \
                 sleep 0.05\n    done\n    build_well\n    {then}\nfi\n",
                script("lib").to_str().unwrap()
            ),
        )
        .unwrap();
        Cast {
            loop_keys,
            ..Cast::builder(path.to_str().unwrap())
        }
    })
}

#[test]
fn three_lanes_build_at_the_same_time_and_merge_one_after_the_other() {
    // A tick that built one thing after the other would never end here:
    // the first builder waits until two others are at work.
    let bench = bench_of_builders_who_meet(3);
    let tick: Value = serde_json::from_str(
        &bench
            .ok(&["tick", "--max-iterations", "6", "--json"])
            .stdout,
    )
    .unwrap();
    assert_eq!(tick["end"]["end"], "iteration_limit", "{tick}");
    assert_eq!(bench.outcomes(), ["merged"; 6]);
    bench.assert_ledger_is_sound();
    bench.assert_tidy(&[], &[]);
    // The seed, the builder, and one commit for each iteration.
    let remote = bench.remote();
    assert_eq!(bench.git(&remote, &["rev-list", "--count", "main"]), "8");
    for iter in 1..=6 {
        assert_eq!(
            bench.on_base(&format!("src/task-{iter:06}.txt")).unwrap(),
            format!("the work of task-{iter:06}, done in iteration {iter:06}\n")
        );
    }
}

#[test]
fn of_three_changes_to_one_file_one_is_merged_and_the_campaign_goes_on() {
    // The three are planned from the same base branch and write the same
    // file. One failure in a row would stop the campaign.
    let bench = bench_of_builders_who_meet_and(
        3,
        "[ \"$number\" -gt 3 ] || echo \"iteration $number was here\" >src/shared.txt",
        "lanes = 3\nbreaker_threshold = 1",
    );
    let tick: Value = serde_json::from_str(
        &bench
            .ok(&["tick", "--max-iterations", "5", "--json"])
            .stdout,
    )
    .unwrap();
    assert_eq!(tick["end"]["end"], "iteration_limit", "{tick}");
    let outcomes = bench.outcomes();
    let count = |wanted: &str| outcomes.iter().filter(|end| *end == wanted).count();
    assert_eq!((count("merged"), count("rejected")), (3, 2), "{outcomes:?}");
    let shared = bench.on_base("src/shared.txt").unwrap();
    let winner = (1..=3)
        .find(|iter| shared == format!("iteration {iter:06} was here\n"))
        .unwrap();
    for iter in (1..=3).filter(|iter| *iter != winner) {
        let closed = bench.step(iter, "feedback.close");
        assert_eq!(closed["outrun"], true, "{closed}");
        assert_eq!(
            closed["reason"],
            "the base branch moved, and the change conflicts with it in: src/shared.txt"
        );
        assert_eq!(bench.on_base(&format!("src/task-{iter:06}.txt")), None);
    }
    let state = bench.status()["state"].clone();
    assert_eq!(state["breaker"]["consecutive_failures"], 0, "{state}");
    assert!(state["work"]["item_failures"].is_null(), "{state}");
    bench.assert_ledger_is_sound();
}

#[test]
fn an_engine_that_is_killed_with_every_lane_at_work_is_taken_over() {
    // The fourth builder never comes, so three wait until the engine dies.
    let bench = bench_of_builders_who_meet(4);
    let tick = bench.spawn(&["tick", "--max-iterations", "5"]);
    let at_work = wait_for("three builders to be at work", || {
        let status = bench.status();
        let beside = status["heartbeat"]["beside"].as_array()?;
        let building = |lane: &Value| lane["step"] == "build.agent.1";
        (building(&status["heartbeat"]) && beside.len() == 2 && beside.iter().all(building))
            .then_some(status)
    });
    assert_eq!(at_work["state"]["lanes"], 3);
    let shown = bench.ok(&["status"]).stdout;
    assert!(shown.contains("lanes       3 of 3 in use"), "{shown}");
    assert!(
        shown.contains("build.agent.1 of iteration 3 since "),
        "{shown}"
    );
    signal("KILL", tick.id());
    finish(tick);

    // The next engine takes all three over.
    fs::write(bench.home().join("building-go"), "").unwrap();
    bench.ok(&["tick", "--max-iterations", "5"]);
    assert_eq!(bench.outcomes(), ["merged"; 5]);
    let taken_over = bench
        .events("phase.resumed")
        .iter()
        .filter(|data| data["attempt"] == 2)
        .count();
    assert_eq!(taken_over, 3);
    bench.assert_ledger_is_sound();
    bench.assert_tidy(&[], &[]);
}

#[test]
fn a_signal_reaches_every_lane() {
    let bench = bench_of_builders_who_meet(4);
    let tick = bench.spawn(&["tick"]);
    wait_for("three builders to be at work", || {
        let homes = fs::read_dir(bench.home()).ok()?;
        let building = homes
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().starts_with("building-"));
        (building.count() == 3).then_some(())
    });
    signal("TERM", tick.id());
    let tick = finish(tick);
    assert_eq!(tick.code, OK, "{}", tick.stderr);
    // Every phase was let go of on purpose, and none counts as an attempt.
    let state = bench.status()["state"].clone();
    for iter in ["1", "2", "3"] {
        let build = &state["open"][iter]["phases"][BUILD];
        assert_eq!(build["attempt"], 1, "{build}");
        assert!(build["suspended"].is_string(), "{build}");
    }
}

// ---------------------------------------------------------------------------
// Dying at chosen places
// ---------------------------------------------------------------------------

/// A campaign that was never killed, to compare with.
struct Reference {
    /// Records the first tick wrote: the places to die at after a record.
    records: u64,
    /// Steps the first iteration took: the places to die at after an
    /// effect.
    effects: u64,
    after_one: Picture,
    after_two: Picture,
}

fn reference() -> &'static Reference {
    static REFERENCE: OnceLock<Reference> = OnceLock::new();
    REFERENCE.get_or_init(|| {
        let bench = Bench::new(&Cast::all("good"));
        let tick: Value = serde_json::from_str(
            &bench
                .ok(&["tick", "--max-iterations", "1", "--json"])
                .stdout,
        )
        .unwrap();
        let after_one = bench.picture();
        let effects = bench.events("step.done").len() as u64;
        bench.tick_until(2);
        let after_two = bench.picture();
        assert_eq!(
            after_one.totals,
            r#"{"abandoned":0,"broken":0,"escalated":0,"iterations":1,"merged":1,"rejected":0,"reverted":0}"#
        );
        assert!(after_one.steps.values().all(|count| *count == 1));
        Reference {
            records: tick["records"].as_u64().unwrap(),
            effects,
            after_one,
            after_two,
        }
    })
}

/// Whether this build of the binary can be told to die.
fn can_die() -> bool {
    if !treadmill_failpoint::enabled() {
        eprintln!("skipped: failpoints exist in debug builds only");
    }
    treadmill_failpoint::enabled()
}

/// Lets an engine die at `point`, lets the next ones finish, and compares
/// what is left with the campaign that was never killed.
fn die_and_recover(point: &str, must_die: bool, two_iterations: bool) {
    let reference = reference();
    let bench = Bench::new(&Cast::all("good"));
    let first = bench.run_with(
        &[(treadmill_failpoint::VARIABLE, point)],
        &["tick", "--max-iterations", "2"],
    );
    if must_die {
        assert_eq!(
            first.code, DIED,
            "{point}: {}\n{}",
            first.stdout, first.stderr
        );
    } else {
        assert!(
            first.code == DIED || first.code == OK,
            "{point}: {}",
            first.stderr
        );
    }

    let finished = bench.totals()["iterations"].as_u64().unwrap();
    if finished == 0 {
        bench.tick_until(1);
        assert_eq!(
            bench.picture(),
            reference.after_one,
            "after dying at {point}"
        );
    }
    if two_iterations || finished > 0 {
        bench.tick_until(2);
        assert_eq!(
            bench.picture(),
            reference.after_two,
            "after dying at {point}"
        );
    }
    bench.ok(&["ledger", "verify"]);
    bench.assert_ledger_is_sound();
}

const SLICES: u64 = 4;

/// Dies after every record of the first iteration and of the start of the
/// second, one engine per record. `slice` picks every fourth of them, so
/// that the test harness can run the slices side by side.
fn die_after_records(slice: u64) {
    if !can_die() {
        return;
    }
    let records = reference().records;
    assert!(
        records > 40,
        "{records} records are too few for an iteration"
    );
    for record in (1..=records + 6).filter(|record| record % SLICES == slice) {
        let point = format!("ledger.record@{record}");
        // Every fourth engine is followed into the second iteration.
        die_and_recover(&point, record <= records, record % (SLICES * 4) == slice);
    }
}

#[test]
fn dying_after_any_record_changes_nothing_slice_0() {
    die_after_records(0);
}

#[test]
fn dying_after_any_record_changes_nothing_slice_1() {
    die_after_records(1);
}

#[test]
fn dying_after_any_record_changes_nothing_slice_2() {
    die_after_records(2);
}

#[test]
fn dying_after_any_record_changes_nothing_slice_3() {
    die_after_records(3);
}

/// Dies after the effect of every step of the first iteration, before the
/// step is recorded as done: the commit is made, the branch is pushed, the
/// change is merged, and the ledger does not know.
fn die_after_effects(slice: u64) {
    if !can_die() {
        return;
    }
    let effects = reference().effects;
    assert!(effects > 15, "{effects} steps are too few for an iteration");
    for effect in (1..=effects).filter(|effect| effect % 2 == slice) {
        let point = format!("{}@{effect}", treadmill_engine::STEP_EFFECT_FAILPOINT);
        die_and_recover(&point, true, effect % 8 == slice);
    }
}

#[test]
fn dying_between_an_effect_and_its_record_changes_nothing_slice_0() {
    die_after_effects(0);
}

#[test]
fn dying_between_an_effect_and_its_record_changes_nothing_slice_1() {
    die_after_effects(1);
}

#[test]
fn dying_in_the_middle_of_a_merge_changes_nothing() {
    if !can_die() {
        return;
    }
    for point in treadmill_forge::MERGE_FAILPOINTS {
        die_and_recover(point, true, true);
    }
}

#[test]
fn a_step_that_kills_every_engine_is_given_up_and_the_breaker_halts() {
    if !can_die() {
        return;
    }
    let bench = Bench::new(&Cast::all("good"));
    // Every engine dies at the first thing it does.
    let point = format!("{}@1", treadmill_engine::STEP_EFFECT_FAILPOINT);
    let mut codes = Vec::new();
    for _ in 0..60 {
        let tick = bench.run_with(&[(treadmill_failpoint::VARIABLE, &point)], &["tick"]);
        codes.push(tick.code);
        if tick.code != DIED {
            break;
        }
    }
    assert_eq!(codes.last(), Some(&HALTED), "{codes:?}");
    assert!(codes.len() > 9, "given up too early: {codes:?}");

    // Three attempts at a phase, then the phase is closed as failed; three
    // such iterations, then nothing more is started.
    assert_eq!(bench.outcomes(), ["abandoned"; 3]);
    let plan = bench.outcome(1, "plan");
    assert_eq!(plan["reason"], "resume_limit", "{plan}");
    let status = bench.status();
    assert_eq!(status["state"]["status"]["state"], "halted");
    assert_eq!(
        bench.git(&bench.remote(), &["rev-list", "--count", "main"]),
        "1"
    );
    bench.ok(&["ledger", "verify"]);
    bench.assert_ledger_is_sound();
}

// ---------------------------------------------------------------------------
// GitHub
// ---------------------------------------------------------------------------

/// A token made at run time, so that nothing in this file has the shape of
/// a credential.
fn forge_token() -> String {
    ["stand", "in", "token", "0123456789"].join("-")
}

/// A campaign whose configuration asks for the GitHub forge, and the
/// stand-in for GitHub it talks to. The repository itself stays the bare
/// one on this machine: the stand-in looks into it and merges there.
fn github_bench() -> (Bench, hub::Hub) {
    github_bench_with(|config| config)
}

/// [`github_bench`] with a configuration the test has changed.
fn github_bench_with(adjust: impl Fn(String) -> String) -> (Bench, hub::Hub) {
    let cast = Cast::all("good");
    let bench = Bench::unattached(&cast);
    let hub = hub::Hub::start(&bench.remote(), &bench.home(), &forge_token());
    let seed = bench.path("seed");
    let config = adjust(format!(
        "{}\n[forge]\nkind = \"github\"\nrepo = \"acme/widgets\"\napi_url = \"{}\"\n",
        cast.config().replace(
            "[merge]\nmode = \"auto\"\n",
            "[merge]\nmode = \"auto\"\nci_timeout = \"5m\"\n"
        ),
        hub.address
    ));
    fs::write(seed.join("treadmill.toml"), config).unwrap();
    bench.git(
        &seed,
        &["commit", "--quiet", "--all", "--message", "use github"],
    );
    bench.git(&seed, &["push", "--quiet", "../remote.git", "main"]);
    let remote = bench.remote();
    bench.ok(&[
        "init",
        "--campaign",
        "demo",
        "--mission",
        MISSION,
        "--repo",
        remote.to_str().unwrap(),
    ]);
    (bench, hub)
}

#[test]
fn a_campaign_on_github_waits_for_the_checks_and_merges_through_the_forge() {
    let (bench, hub) = github_bench();
    let token = forge_token();
    let env = [("TREADMILL_FORGE_TOKEN", token.as_str())];
    let with_token = |args: &[&str]| {
        let run = bench.run_with(&env, args);
        assert_eq!(run.code, OK, "{args:?}: {}\n{}", run.stderr, run.stdout);
        run.stdout
    };

    let doctor = with_token(&["doctor"]);
    assert!(
        doctor.contains(
            "ok    forge       github: acme/widgets, token from TREADMILL_FORGE_TOKEN, may write"
        ),
        "{doctor}"
    );
    assert!(
        doctor.contains("ok    checks      a change is merged after GitHub's checks"),
        "{doctor}"
    );
    assert!(doctor.contains("waits up to 5m"), "{doctor}");

    // The checks are still running at the first look.
    hub.state().checks = ["pending", "success"].into();
    let commits = || bench.git(&bench.remote(), &["rev-list", "--count", "main"]);
    let before = commits();
    let tick = with_token(&["tick", "--max-iterations", "1"]);
    assert!(
        tick.contains("waiting for the forge's checks on the change of iteration 1"),
        "{tick}"
    );
    let status = bench.status();
    assert_eq!(
        status["state"]["waits"]["1"]["reason"], "checks",
        "{status}"
    );
    {
        let state = hub.state();
        assert_eq!(state.pulls.len(), 1);
        let pull = &state.pulls[0];
        assert_eq!(
            (pull.head.as_str(), pull.base.as_str()),
            ("treadmill/i000001", "main")
        );
        assert!(pull.open && !pull.draft && pull.merged.is_none());
    }
    assert_eq!(commits(), before, "nothing is merged while the checks run");
    // A tick during the wait asks nobody.
    let requests = hub.state().requests.len();
    let again = with_token(&["tick", "--max-iterations", "1"]);
    assert!(again.contains("0 records written"), "{again}");
    assert_eq!(hub.state().requests.len(), requests);

    // The wait has an end, half a minute off at most. After it the checks
    // have passed, and the change is merged where GitHub merges.
    let until: Timestamp = status["state"]["waits"]["1"]["until"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(45);
    while Timestamp::try_from(std::time::SystemTime::now()).unwrap() <= until {
        assert!(
            Instant::now() < deadline,
            "the wait is longer than half a minute"
        );
        std::thread::sleep(Duration::from_millis(200));
    }
    with_token(&["tick", "--max-iterations", "1"]);
    assert_eq!(bench.outcomes(), ["merged"]);
    let merged = hub.state().pulls[0].merged.clone().unwrap();
    assert_eq!(bench.git(&bench.remote(), &["rev-parse", "main"]), merged);
    assert_eq!(
        bench.on_base("src/task-000001.txt").unwrap(),
        "the work of task-000001, done in iteration 000001\n"
    );
    // One commit for the whole change, with the engine's message.
    let message = bench.git(&bench.remote(), &["log", "-1", "--format=%s%n%b", "main"]);
    assert!(message.contains("(iteration 1)"), "{message}");
    assert!(message.contains("Campaign: demo"), "{message}");
    assert_eq!(
        bench.git(&bench.remote(), &["rev-list", "--count", "main"]),
        "3"
    );
    assert!(
        hub.state().comments.iter().any(|(pull, text)| *pull == 1
            && text.starts_with("<!-- treadmill:i000001:experiment -->\n")),
        "the experiment is reported on the pull request"
    );
    bench.assert_tidy(&[], &[]);

    // A check that fails closes the next change, with the reason on it.
    hub.state().checks = ["failure"].into();
    with_token(&["tick", "--max-iterations", "1"]);
    assert_eq!(bench.outcomes(), ["merged", "rejected"]);
    {
        let state = hub.state();
        let pull = &state.pulls[1];
        assert!(!pull.open && pull.merged.is_none());
        assert!(
            state.comments.iter().any(|(pull, text)| *pull == 2
                && text
                    == "<!-- treadmill:closed -->\nClosed without merging: the forge's checks \
                        failed on the final commit: ci"),
            "{:?}",
            state.comments
        );
    }
    assert_eq!(bench.git(&bench.remote(), &["rev-parse", "main"]), merged);
    assert!(bench.on_base("src/task-000002.txt").is_none());

    // The token was in no output and is in no file of the campaign.
    assert!(!format!("{doctor}{tick}").contains(&token));
    let grep = Command::new("grep")
        .args(["-rl", &token])
        .arg(bench.state())
        .output()
        .unwrap();
    assert!(
        grep.stdout.is_empty(),
        "{}",
        String::from_utf8_lossy(&grep.stdout)
    );
}

#[test]
fn a_base_branch_that_moved_on_github_is_fetched_and_taken_in() {
    let (bench, hub) = github_bench();
    let token = forge_token();
    let env = [("TREADMILL_FORGE_TOKEN", token.as_str())];
    let tick = || {
        let run = bench.run_with(&env, &["tick", "--max-iterations", "1"]);
        assert_eq!(run.code, OK, "{}\n{}", run.stderr, run.stdout);
        run.stdout
    };

    // While the checks run, somebody else pushes to the base branch. GitHub
    // holds that commit; the engine's repository has never seen it.
    hub.state().checks = ["pending", "success"].into();
    tick();
    let status = bench.status();
    assert_eq!(
        status["state"]["waits"]["1"]["reason"], "checks",
        "{status}"
    );
    let seed = bench.path("seed");
    fs::create_dir_all(seed.join("docs")).unwrap();
    fs::write(seed.join("docs/elsewhere.md"), "written by somebody else\n").unwrap();
    bench.git(&seed, &["add", "docs/elsewhere.md"]);
    bench.git(
        &seed,
        &["commit", "--quiet", "--message", "somebody else's work"],
    );
    bench.git(&seed, &["push", "--quiet", "../remote.git", "main"]);
    let theirs = bench.git(&seed, &["rev-parse", "HEAD"]);

    let until: Timestamp = status["state"]["waits"]["1"]["until"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(45);
    while Timestamp::try_from(std::time::SystemTime::now()).unwrap() <= until {
        assert!(
            Instant::now() < deadline,
            "the wait is longer than half a minute"
        );
        std::thread::sleep(Duration::from_millis(200));
    }

    // GitHub says the branch is behind and names the commit. The engine
    // fetches it, takes it in, judges the result again and merges that.
    tick();
    assert_eq!(
        bench.outcomes(),
        ["merged"],
        "{:?}",
        bench.events("step.failed")
    );
    assert_eq!(bench.step(1, "feedback.merge.1")["result"], "behind");
    assert_eq!(bench.step(1, "feedback.merge.1")["base"], theirs);
    assert_eq!(bench.step(1, "feedback.sync.1")["result"], "merged");
    assert_eq!(bench.step(1, "feedback.merge.2")["result"], "merged");
    assert!(
        bench.events("step.failed").is_empty(),
        "{:?}",
        bench.events("step.failed")
    );

    // Both are on the base branch: their work and the campaign's.
    assert_eq!(
        bench.on_base("docs/elsewhere.md").unwrap(),
        "written by somebody else\n"
    );
    assert!(bench.on_base("src/task-000001.txt").is_some());
    let merged = hub.state().pulls[0].merged.clone().unwrap();
    assert_eq!(bench.git(&bench.remote(), &["rev-parse", "main"]), merged);
    assert_eq!(
        bench.git(&bench.remote(), &["rev-parse", "main^"]),
        theirs,
        "one commit on top of theirs"
    );
    bench.assert_tidy(&[], &[]);
}

/// A campaign on the stand-in for GitHub with a gate that two changes can
/// each pass and fail together: no line may stand in two files of `src`.
/// `merge_keys` are further keys of the `[merge]` table.
fn bench_where_two_changes_can_clash(merge_keys: &str) -> (Bench, hub::Hub) {
    github_bench_with(|config| {
        let with_gate = config.replace(
            "run = \"! grep -rq FAILS_TEST src\"",
            "run = \"! grep -rq FAILS_TEST src && test -z \\\"$(cat src/*.txt | sort | uniq -d)\\\"\"",
        );
        assert_ne!(with_gate, config);
        let with_keys = with_gate.replace(
            "ci_timeout = \"5m\"\n",
            &format!("ci_timeout = \"5m\"\n{merge_keys}"),
        );
        assert!(merge_keys.is_empty() || with_keys != with_gate);
        with_keys
    })
}

/// What the builder of iteration 1 writes into its file. Somebody else
/// pushing the same line in another file is what the gate does not allow.
const FIRST_WORK: &str = "the work of task-000001, done in iteration 000001\n";

#[test]
fn a_merge_that_github_joined_with_somebody_elses_push_is_judged_and_undone() {
    let (bench, hub) = bench_where_two_changes_can_clash("");
    let token = forge_token();
    let env = [("TREADMILL_FORGE_TOKEN", token.as_str())];
    let tick = || {
        let run = bench.run_with(&env, &["tick", "--max-iterations", "1"]);
        assert_eq!(run.code, OK, "{}\n{}", run.stderr, run.stdout);
        run.stdout
    };
    let main = |rev: &str| bench.git(&bench.remote(), &["rev-parse", rev]);
    let before = main("main");

    // The gates pass on the change, and GitHub is asked to merge exactly
    // that commit. In that moment somebody pushes a file that clashes with
    // it, and GitHub merges the change into what it finds.
    hub.state().race = Some(("src/elsewhere.txt".to_owned(), FIRST_WORK.to_owned()));
    tick();
    assert_eq!(
        bench.outcomes(),
        ["reverted"],
        "{:?}",
        bench.events("step.failed")
    );

    // The engine looked at the commit GitHub made, found that it is not
    // what the gates had passed on, and ran them on it.
    let landed = bench.step(1, "feedback.merge.1")["commit"]
        .as_str()
        .unwrap()
        .to_owned();
    let verified = bench.step(1, "feedback.verify");
    assert_eq!(verified["result"], "failed", "{verified}");
    assert_eq!(verified["head"], landed.as_str());
    assert_eq!(verified["failed"], serde_json::json!(["test"]));
    assert_eq!(bench.step(1, "feedback.revert.push")["result"], "pushed");
    assert_eq!(bench.step(1, "feedback.revert.checks")["state"], "passed");
    assert_eq!(bench.step(1, "feedback.revert.merge")["result"], "merged");

    // Two pull requests, both merged: the work, and the one commit that
    // undoes its merge.
    {
        let state = hub.state();
        assert_eq!(state.pulls.len(), 2);
        let (work, undoing) = (&state.pulls[0], &state.pulls[1]);
        assert_eq!(work.head, "treadmill/i000001");
        assert_eq!(work.merged.as_deref(), Some(landed.as_str()));
        assert_eq!(
            (undoing.head.as_str(), undoing.base.as_str()),
            ("treadmill/revert-i000001", "main")
        );
        assert!(
            undoing.title.starts_with("Revert \"") && undoing.title.ends_with("(iteration 1)"),
            "{}",
            undoing.title
        );
        assert!(!undoing.open && !undoing.draft);
        assert_eq!(undoing.merged, Some(main("main")));
    }

    // The base branch: their push on top of what was there, the merge on
    // top of that, and the undoing on top of the merge. It holds what it
    // held before the merge, to the byte.
    assert_eq!(main("main~1"), landed);
    assert_eq!(main("main~3"), before);
    assert_eq!(main("main^{tree}"), main("main~2^{tree}"));
    assert_eq!(bench.on_base("src/elsewhere.txt").unwrap(), FIRST_WORK);
    assert!(bench.on_base("src/task-000001.txt").is_none());
    let message = bench.git(&bench.remote(), &["log", "-1", "--format=%B", "main"]);
    assert!(message.starts_with("Revert \""), "{message}");
    assert!(
        message.contains(&format!("This undoes commit {landed}.")),
        "{message}"
    );
    assert!(message.contains("- `test`: FAILED"), "{message}");
    bench.assert_tidy(&[], &[]);

    // The record says what happened, and the iteration counts as one that
    // failed.
    let status = bench.ok(&["status"]).stdout;
    assert!(
        status.contains(
            "finished    1 iteration: 0 merged, 0 rejected, 0 abandoned, 0 escalated, 1 merged \
             and undone\n"
        ),
        "{status}"
    );
    assert!(
        status.contains("breaker     1 failed iteration in a row"),
        "{status}"
    );
    // The planner of the next iteration reads this.
    let summary: Value = serde_json::from_str(&bench.run_file(1, "summary.json")).unwrap();
    assert_eq!(summary["outcome"], "merged and undone", "{summary}");
    let detail = summary["detail"].as_str().unwrap();
    assert!(
        detail.starts_with(
            "the merge was undone: the gates did not pass on the base branch with the merged \
             change (- `build`: passed; - `test`: FAILED"
        ),
        "{detail}"
    );

    // The campaign goes on from the base branch as it is now.
    tick();
    assert_eq!(bench.outcomes(), ["reverted", "merged"]);
    assert!(bench.on_base("src/task-000002.txt").is_some());
    assert_eq!(bench.step(2, "feedback.verify")["result"], "judged");
    bench.assert_tidy(&[], &[]);
}

#[test]
fn an_undoing_the_engine_may_not_merge_waits_for_a_person_on_github() {
    let (bench, hub) = bench_where_two_changes_can_clash("auto_revert = false\n");
    let token = forge_token();
    let env = [("TREADMILL_FORGE_TOKEN", token.as_str())];
    let tick = || {
        let run = bench.run_with(&env, &["tick", "--max-iterations", "1"]);
        assert_eq!(run.code, OK, "{}\n{}", run.stderr, run.stdout);
        run.stdout
    };

    hub.state().race = Some(("src/elsewhere.txt".to_owned(), FIRST_WORK.to_owned()));
    tick();
    assert_eq!(bench.outcomes(), ["escalated"]);
    assert_eq!(bench.step(1, "feedback.revert.push")["result"], "pushed");
    let undoing = bench.step(1, "feedback.revert.push")["commit"]
        .as_str()
        .unwrap()
        .to_owned();
    {
        let state = hub.state();
        assert_eq!(state.pulls.len(), 2);
        assert!(state.pulls[1].open && state.pulls[1].merged.is_none());
        let said = state
            .comments
            .iter()
            .find(|(pull, _)| *pull == 2)
            .map(|(_, text)| text.clone())
            .expect("a comment on the pull request that undoes the merge");
        assert!(
            said.starts_with("<!-- treadmill:i000001:revert -->\n## Left for a person to merge\n"),
            "{said}"
        );
        assert!(said.contains("merge.auto_revert is off"), "{said}");
        // The change that waits for a person carries the label for that,
        // which the repository did not have before. The merged one does
        // not.
        assert_eq!(state.pulls[1].labels, ["treadmill:needs-human"]);
        assert!(state.pulls[0].labels.is_empty());
        assert_eq!(state.repository_labels, ["treadmill:needs-human"]);
    }
    assert_eq!(bench.step(1, "feedback.comment")["flagged"], true);
    // The branch of the work is gone, merged as it is. The branch of the
    // undoing stays for the person.
    bench.assert_tidy(&[], &["treadmill/revert-i000001"]);

    // No iteration starts, and the tick says which change to look at.
    let waiting = tick();
    assert!(
        waiting.contains(
            "now:  the merge of iteration 1 left the base branch failing the gates; waiting for \
             a person to decide the change that undoes it (branch treadmill/revert-i000001): \
             merge it to put the base branch back"
        ),
        "{waiting}"
    );
    let status = bench.status();
    assert_eq!(
        status["state"]["waits"]["1"]["reason"], "revert_review",
        "{status}"
    );
    let text = bench.ok(&["status"]).stdout;
    assert!(
        text.contains(
            "waiting     for a person to decide the change that undoes the merge of iteration 1 \
             (branch treadmill/revert-i000001)"
        ),
        "{text}"
    );
    assert_eq!(bench.outcomes(), ["escalated"]);

    // The person merges it on GitHub. The engine sees that, clears the
    // branch away and starts the next iteration.
    bench.git(
        &bench.remote(),
        &["update-ref", "refs/heads/main", &undoing],
    );
    {
        let mut state = hub.state();
        state.pulls[1].open = false;
        state.pulls[1].merged = Some(undoing.clone());
    }
    tick();
    assert_eq!(bench.outcomes(), ["escalated", "merged"]);
    assert!(bench.on_base("src/task-000001.txt").is_none());
    assert!(bench.on_base("src/task-000002.txt").is_some());
    bench.assert_tidy(&[], &[]);
    assert_eq!(bench.totals()["escalated_reverted"], 1);
    let history = bench.ok(&["history"]).stdout;
    assert!(history.contains("escalated, then reverted"), "{history}");
}

/// [`github_bench`] for a campaign that is steered from the issue `issue`.
fn steered_bench(issue: u64) -> (Bench, hub::Hub) {
    // The configuration ends with the [forge] table.
    github_bench_with(|config| format!("{config}control_issue = {issue}\n"))
}

/// The engine's notes on the control issue of the stand-in.
fn control_notes(hub: &hub::Hub) -> Vec<String> {
    hub.state()
        .comments
        .iter()
        .filter(|(number, _)| *number == hub::CONTROL_ISSUE)
        .map(|(_, text)| text.clone())
        .collect()
}

#[test]
fn a_campaign_on_github_rests_while_its_control_issue_carries_the_stop_label() {
    let (bench, hub) = steered_bench(hub::CONTROL_ISSUE);
    let token = forge_token();
    let env = [("TREADMILL_FORGE_TOKEN", token.as_str())];
    let with_token = |args: &[&str]| {
        let run = bench.run_with(&env, args);
        assert_eq!(run.code, OK, "{args:?}: {}\n{}", run.stderr, run.stdout);
        run.stdout
    };
    let stop = || "treadmill:stop".to_owned();

    let doctor = with_token(&["doctor"]);
    assert!(
        doctor.contains(
            "ok    steering    issue #100 (https://github.test/acme/widgets/issues/100): the \
             label treadmill:stop on it makes the campaign rest"
        ),
        "{doctor}"
    );

    // Nobody has asked for anything. The first iteration is merged, and
    // the engine has said on the issue how it can be asked. The label a
    // person would pick is there to be picked.
    with_token(&["tick", "--max-iterations", "1"]);
    assert_eq!(bench.outcomes(), ["merged"]);
    let notes = control_notes(&hub);
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(
        notes[0].starts_with(
            "<!-- treadmill:control:demo -->\n## Treadmill campaign `demo`\n\n**Not held back \
             from here.**"
        ),
        "{}",
        notes[0]
    );
    assert_eq!(hub.state().repository_labels, [stop()]);

    // A person puts the label on the issue. The next tick starts nothing.
    hub.state().issue_labels.push(stop());
    let doctor = with_token(&["doctor"]);
    assert!(
        doctor.contains(
            "warn  steering    issue #100 (https://github.test/acme/widgets/issues/100) \
             carries the label treadmill:stop: the campaign rests"
        ),
        "{doctor}"
    );
    let tick = with_token(&["tick", "--max-iterations", "1"]);
    assert!(
        tick.contains(
            "now:  resting, because a person asked for it at the forge: the stop signal is on \
             the place the campaign is steered from ([forge] control_issue). The campaign goes \
             on by itself at the first tick after the signal is taken off"
        ),
        "{tick}"
    );
    assert_eq!(bench.outcomes(), ["merged"]);
    assert_eq!(bench.events("iteration.started").len(), 1);
    assert_eq!(hub.state().pulls.len(), 1);
    let status = bench.status();
    assert_eq!(status["state"]["wait"]["reason"], "stop_signal", "{status}");
    assert_eq!(status["state"]["wait"]["until"], Value::Null, "{status}");
    let text = bench.ok(&["status"]).stdout;
    assert!(
        text.contains(
            "waiting     for the stop signal to be taken off the place the campaign is steered \
             from ([forge] control_issue)"
        ),
        "{text}"
    );
    // The same comment says that the request was taken, and from when.
    let notes = control_notes(&hub);
    assert_eq!(notes.len(), 1, "{notes:?}");
    let since = status["state"]["wait"]["since"].as_str().unwrap();
    assert!(notes[0].contains("**Resting.**"), "{}", notes[0]);
    assert!(
        notes[0].contains(&format!(
            "found the label `treadmill:stop` here at {}Z",
            &since[..19]
        )),
        "{} / {since}",
        notes[0]
    );
    assert!(
        notes[0].contains("No iteration is open. The next one is iteration 2."),
        "{}",
        notes[0]
    );

    // For as long as the label is there, a tick looks and writes nothing.
    let again = with_token(&["tick", "--max-iterations", "1"]);
    assert!(again.contains("0 records written"), "{again}");
    assert_eq!(control_notes(&hub), notes);

    // The label is taken off, and the campaign goes on. Nobody resumes it.
    hub.state().issue_labels.clear();
    with_token(&["tick", "--max-iterations", "1"]);
    assert_eq!(bench.outcomes(), ["merged", "merged"]);
    let notes = control_notes(&hub);
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(
        notes[0].contains("**Not held back from here.**"),
        "{}",
        notes[0]
    );
    assert!(bench.events("campaign.resumed").is_empty());
    bench.assert_tidy(&[], &[]);
    bench.assert_ledger_is_sound();
}

#[test]
fn a_control_issue_that_is_not_there_keeps_the_campaign_from_starting_anything() {
    // The stand-in has no issue of this number.
    let (bench, hub) = steered_bench(7);
    let token = forge_token();
    let env = [("TREADMILL_FORGE_TOKEN", token.as_str())];

    let doctor = bench.run_with(&env, &["doctor"]);
    assert_eq!(doctor.code, FAILURE, "{}", doctor.stdout);
    assert!(
        doctor
            .stdout
            .contains("FAIL  steering    the control issue #7 cannot be read: ")
            && doctor.stdout.contains("forge.control_issue")
            && doctor.stdout.contains(
                "A tick starts nothing while it cannot find out whether the campaign was asked \
                 to rest"
            ),
        "{}",
        doctor.stdout
    );

    let tick = bench.run_with(&env, &["tick", "--max-iterations", "1"]);
    assert_eq!(tick.code, FAILURE, "{}", tick.stdout);
    assert!(
        tick.stderr.contains("acme/widgets has no issue #7")
            && tick.stderr.contains("forge.control_issue"),
        "{}",
        tick.stderr
    );
    assert!(bench.events("iteration.started").is_empty());
    assert_eq!(bench.calls_of_any_agent(), 0);
    assert!(hub.state().pulls.is_empty());
}

#[test]
fn a_token_that_is_missing_or_wrong_stops_everything_before_any_work() {
    let (bench, hub) = github_bench();

    let tick = bench.run(&["tick", "--max-iterations", "1"]);
    assert_eq!(tick.code, FAILURE, "{}", tick.stdout);
    assert!(
        tick.stderr.contains(
            "the environment variable TREADMILL_FORGE_TOKEN is not set; it holds the token for \
             GitHub ([forge] token_env)"
        ),
        "{}",
        tick.stderr
    );
    // No iteration was started, no agent called, GitHub not asked.
    assert!(bench.events("iteration.started").is_empty());
    assert!(hub.state().requests.is_empty());

    let doctor = bench.run(&["doctor"]);
    assert_eq!(doctor.code, FAILURE);
    assert!(
        doctor.stdout.contains(
            "FAIL  forge       github: the environment variable TREADMILL_FORGE_TOKEN is not set"
        ),
        "{}",
        doctor.stdout
    );

    let other = ["another", "token", "9876543210"].join("-");
    let doctor = bench.run_with(&[("TREADMILL_FORGE_TOKEN", other.as_str())], &["doctor"]);
    assert_eq!(doctor.code, FAILURE);
    assert!(
        doctor
            .stdout
            .contains("the forge answered 401: the token was not accepted (Bad credentials)"),
        "{}",
        doctor.stdout
    );
    assert!(!format!("{}{}", doctor.stdout, doctor.stderr).contains(&other));
    let tick = bench.run_with(&[("TREADMILL_FORGE_TOKEN", other.as_str())], &["tick"]);
    assert_eq!(tick.code, FAILURE, "{}", tick.stdout);
    assert!(
        tick.stderr.contains("the token was not accepted"),
        "{}",
        tick.stderr
    );
    assert!(bench.events("iteration.started").is_empty());
    assert_eq!(bench.calls_of_any_agent(), 0);
}

// ---------------------------------------------------------------------------
// The copy of the journal
// ---------------------------------------------------------------------------

/// The branch a campaign keeps the copy of its journal on.
const MIRROR: &str = "treadmill/ledger";

/// The variable that says where the campaign's state is.
const STATE_DIR: &str = "TREADMILL_STATE_DIR";

/// A campaign that keeps a copy of its journal at the remote.
fn mirrored_cast() -> Cast {
    Cast {
        merge: "[merge]\nmode = \"auto\"\n\n[ledger]\nmirror = \"branch\"\n",
        ..Cast::all("good")
    }
}

/// The records a branch of the remote holds, read with plain git.
fn records_on(bench: &Bench, branch: &str) -> Vec<Value> {
    bench
        .lines(&bench.remote(), &["ls-tree", "--name-only", branch])
        .iter()
        .flat_map(|name| {
            bench
                .git(&bench.remote(), &["show", &format!("{branch}:{name}")])
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect::<Vec<Value>>()
        })
        .collect()
}

/// The time of this machine in whole seconds, as git writes it into a
/// commit.
fn seconds_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

/// The machine of the bench is lost: its state directory is put aside, and
/// the place where it was is empty. Returns where it went.
fn lose_the_state(bench: &Bench) -> String {
    let aside = bench.path("state-of-the-lost-machine");
    fs::rename(bench.state(), &aside).unwrap();
    aside.into_os_string().into_string().unwrap()
}

#[test]
fn a_campaign_that_lost_its_state_directory_goes_on_from_the_copy_of_its_journal() {
    let bench = Bench::new(&mirrored_cast());
    bench.tick_until(2);
    let remote = bench.remote();
    let repo = remote.to_str().unwrap();

    // The copy is the journal, record for record.
    let lost = bench.records();
    assert_eq!(records_on(&bench, MIRROR), lost);
    let doctor = bench.ok(&["doctor"]).stdout;
    assert!(
        doctor.contains(&format!(
            "ok    mirror      the branch {MIRROR} holds all {} records of the journal",
            lost.len()
        )),
        "{doctor}"
    );

    let old = lose_the_state(&bench);
    assert_eq!(bench.run(&["status"]).code, NOT_ALLOWED);

    let restore = bench.ok(&["ledger", "restore", "--campaign", "demo", "--repo", repo]);
    assert!(
        restore.stdout.contains("restored campaign demo into ")
            && restore.stdout.contains(&format!(
                "{} records, up to record {}",
                lost.len(),
                lost.len()
            )),
        "{}",
        restore.stdout
    );
    assert!(
        restore.stdout.contains("the campaign is paused"),
        "{}",
        restore.stdout
    );
    assert!(
        restore.stdout.contains("not restored"),
        "{}",
        restore.stdout
    );
    assert_eq!(restore.stderr, "");
    // The request that held the campaign while it was being restored is
    // gone with the restore.
    assert!(!bench.state().join("control/request.json").exists());

    // The journal is the one that was lost, and two records say what was
    // done with it. The copy has them already.
    let records = bench.records();
    assert_eq!(records[..lost.len()], lost[..]);
    let added: Vec<&str> = records[lost.len()..]
        .iter()
        .map(|record| record["kind"].as_str().unwrap())
        .collect();
    assert_eq!(added, ["ledger.restored", "campaign.paused"]);
    let restored = &bench.events("ledger.restored")[0];
    assert_eq!(restored["branch"], MIRROR);
    assert_eq!(restored["head_seq"], lost.len());
    bench.ok(&["ledger", "verify"]);
    assert_eq!(records_on(&bench, MIRROR), records);

    // Nothing starts before a person has said so.
    let tick = bench.ok(&["tick", "--max-iterations", "1"]);
    assert!(tick.stdout.contains("paused"), "{}", tick.stdout);
    assert_eq!(bench.totals()["iterations"], 2);

    bench.ok(&["resume"]);
    bench.ok(&["tick", "--max-iterations", "1"]);
    assert_eq!(bench.outcomes(), ["merged", "merged", "merged"]);
    assert!(bench.on_base("src/task-000003.txt").is_some());
    assert_eq!(records_on(&bench, MIRROR), bench.records());

    // The machine that was thought lost comes back, and its timer ticks.
    // It halts before it starts anything, and it leaves the remote alone.
    let main = bench.git(&remote, &["rev-parse", "main"]);
    let copy = bench.git(&remote, &["rev-parse", MIRROR]);
    let tick = bench.run_with(&[(STATE_DIR, &old)], &["tick", "--max-iterations", "1"]);
    assert_eq!(tick.code, HALTED, "{}\n{}", tick.stdout, tick.stderr);
    assert!(
        tick.stderr.contains("is not a copy of this journal")
            && tick.stderr.contains("another state directory"),
        "{}",
        tick.stderr
    );
    assert_eq!(bench.git(&remote, &["rev-parse", "main"]), main);
    assert_eq!(bench.git(&remote, &["rev-parse", MIRROR]), copy);
    let status: Value = serde_json::from_str(
        &bench
            .run_with(&[(STATE_DIR, &old)], &["status", "--json"])
            .stdout,
    )
    .unwrap();
    assert_eq!(status["state"]["status"]["state"], "halted");
    assert_eq!(status["state"]["totals"]["iterations"], 2);
    assert!(status["state"]["open"].is_null());

    // The doctor says the same there, and changes nothing.
    let doctor = bench.run_with(&[(STATE_DIR, &old)], &["doctor"]);
    assert_eq!(doctor.code, FAILURE, "{}", doctor.stdout);
    assert!(
        doctor.stdout.contains("FAIL  mirror") && doctor.stdout.contains("A tick halts"),
        "{}",
        doctor.stdout
    );
    assert_eq!(bench.git(&remote, &["rev-parse", MIRROR]), copy);
}

#[test]
fn a_journal_is_restored_only_into_an_empty_place_and_only_from_a_copy_of_the_campaign() {
    let bench = Bench::new(&mirrored_cast());
    bench.ok(&["tick", "--max-iterations", "1"]);
    let remote = bench.remote();
    let repo = remote.to_str().unwrap();

    // Where a campaign is, nothing is restored.
    let before = bench.records();
    let run = bench.run(&["ledger", "restore", "--repo", repo]);
    assert_eq!(run.code, NOT_ALLOWED, "{}", run.stderr);
    assert!(
        run.stderr.contains("already holds a campaign's ledger"),
        "{}",
        run.stderr
    );
    assert_eq!(bench.records(), before);

    let elsewhere = bench.path("elsewhere");
    let there = [(STATE_DIR, elsewhere.to_str().unwrap())];
    // Neither a journal nor the request that holds a campaign until its
    // restore has paused it.
    let nothing_is_there =
        || !elsewhere.join("ledger").exists() && !elsewhere.join("control/request.json").exists();

    // A branch that cannot be one of copies.
    for branch in ["main", "treadmill/i000001", "backup"] {
        let run = bench.run_with(
            &there,
            &["ledger", "restore", "--repo", repo, "--branch", branch],
        );
        assert_eq!(run.code, USAGE, "{branch}: {}", run.stderr);
        assert!(run.stderr.contains("--branch"), "{branch}: {}", run.stderr);
        assert!(!elsewhere.exists(), "{branch}");
    }
    // A branch that is not there.
    let run = bench.run_with(
        &there,
        &[
            "ledger",
            "restore",
            "--repo",
            repo,
            "--branch",
            "treadmill/other",
        ],
    );
    assert_eq!(run.code, NOT_ALLOWED, "{}", run.stderr);
    assert!(
        run.stderr.contains("no branch treadmill/other"),
        "{}",
        run.stderr
    );
    assert!(nothing_is_there());
    // The copy of another campaign than the one that was asked for.
    let run = bench.run_with(
        &there,
        &["ledger", "restore", "--campaign", "other", "--repo", repo],
    );
    assert_eq!(run.code, NOT_ALLOWED, "{}", run.stderr);
    assert!(
        run.stderr
            .contains("it is the journal of the campaign \"demo\", not of \"other\""),
        "{}",
        run.stderr
    );
    assert!(nothing_is_there());
    // A repository that is not there.
    let run = bench.run_with(
        &there,
        &["ledger", "restore", "--repo", "no-such-directory"],
    );
    assert_eq!(run.code, USAGE, "{}", run.stderr);
    assert!(nothing_is_there());

    // None of that is in the way of the restore that is right. A second
    // one finds the place taken.
    let run = bench.run_with(&there, &["ledger", "restore", "--repo", repo]);
    assert_eq!(run.code, OK, "{}", run.stderr);
    // Nobody else on this machine is meant to read it.
    let mode = fs::metadata(&elsewhere).unwrap().permissions().mode();
    assert_eq!(mode & 0o077, 0, "{mode:o}");
    let run = bench.run_with(&there, &["ledger", "restore", "--repo", repo]);
    assert_eq!(run.code, NOT_ALLOWED, "{}", run.stderr);
}

#[test]
fn a_restore_that_is_cut_short_leaves_a_campaign_that_starts_nothing_by_itself() {
    if !can_die() {
        return;
    }
    let bench = Bench::new(&mirrored_cast());
    bench.ok(&["tick", "--max-iterations", "1"]);
    let remote = bench.remote();
    let repo = remote.to_str().unwrap();
    lose_the_state(&bench);

    // The restore puts the journal in place, writes down where it came
    // from, and is gone before it has paused the campaign. The campaign in
    // that journal is active: the engine that wrote the copy was at work.
    let died = bench.run_with(
        &[(treadmill_failpoint::VARIABLE, "ledger.record@1")],
        &["ledger", "restore", "--repo", repo],
    );
    assert_eq!(died.code, DIED, "{}\n{}", died.stdout, died.stderr);
    let records = bench.records();
    assert_eq!(records.last().unwrap()["kind"], "ledger.restored");
    assert!(bench.events("campaign.paused").is_empty());

    // The timer of this machine ticks. Nothing starts before a person has
    // said that the engine that wrote the copy is gone.
    let tick = bench.ok(&["tick", "--max-iterations", "1"]);
    assert!(tick.stdout.contains("paused"), "{}", tick.stdout);
    assert_eq!(bench.outcomes(), ["merged"]);
    assert_eq!(bench.remote_branches(), ["main", MIRROR]);
    let status = bench.status();
    assert_eq!(status["state"]["status"]["state"], "paused");
    assert!(
        status["state"]["status"]["reason"]
            .as_str()
            .unwrap()
            .contains("restored from the copy of the journal"),
        "{status}"
    );
    assert!(status["state"]["open"].is_null());
    // The pause is on record, and the next tick finds it there.
    assert_eq!(bench.events("campaign.paused").len(), 1);
    let tick = bench.ok(&["tick", "--max-iterations", "1"]);
    assert!(tick.stdout.contains("paused"), "{}", tick.stdout);
    assert_eq!(bench.outcomes(), ["merged"]);

    // The person says so, and the campaign goes on, the copy with it.
    bench.ok(&["resume"]);
    bench.ok(&["tick", "--max-iterations", "1"]);
    assert_eq!(bench.outcomes(), ["merged", "merged"]);
    assert_eq!(records_on(&bench, MIRROR), bench.records());
    bench.ok(&["ledger", "verify"]);
}

#[test]
fn a_copy_that_cannot_be_pushed_is_a_warning_and_the_work_goes_on() {
    let bench = Bench::new(&mirrored_cast());
    let remote = bench.remote();
    // A branch below the name of the copy: while it is there, git cannot
    // make the branch of the copy.
    let in_the_way = format!("refs/heads/{MIRROR}/in-the-way");
    let main = bench.git(&remote, &["rev-parse", "main"]);
    bench.git(&remote, &["update-ref", &in_the_way, &main]);

    let tick = bench.ok(&["tick", "--max-iterations", "1", "--json"]);
    let report: Value = serde_json::from_str(&tick.stdout).unwrap();
    assert_eq!(report["iterations"], 1);
    assert_eq!(report["trouble"], Value::Null);
    // Said once, however often the tick tried.
    let warnings = report["warnings"].as_array().unwrap();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    let warning = warnings[0].as_str().unwrap();
    assert!(
        warning.contains(&format!(
            "the journal could not be copied to the branch {MIRROR}"
        )),
        "{warning}"
    );
    assert!(
        tick.stderr
            .contains("treadmill: warning: the journal could not be copied"),
        "{}",
        tick.stderr
    );
    assert_eq!(bench.outcomes(), ["merged"]);
    assert!(!bench.remote_branches().contains(&MIRROR.to_owned()));

    // The branch can be made again: the next tick brings the whole journal
    // there before it starts anything, and has nothing to complain about.
    bench.git(&remote, &["update-ref", "-d", &in_the_way]);
    let tick = bench.ok(&["tick", "--max-iterations", "1"]);
    assert_eq!(tick.stderr, "");
    assert_eq!(bench.outcomes(), ["merged", "merged"]);
    assert_eq!(records_on(&bench, MIRROR), bench.records());
}

#[test]
fn a_journal_that_holds_a_credential_is_not_copied_past_it_and_the_work_goes_on() {
    let bench = Bench::new(&mirrored_cast());
    bench.tick_until(1);
    let copied = bench.records();
    assert_eq!(records_on(&bench, MIRROR), copied);
    let copy_at = bench.git(&bench.remote(), &["rev-parse", MIRROR]);

    // A journal from before the engine looked at what it records: a record
    // in it repeats a token. Written with the journal's own code, as that
    // engine would have written it; put together here, like every text of
    // this kind in the tests.
    let token = format!("{}{}", ["gh", "p_"].concat(), "j".repeat(36));
    {
        let (mut journal, _) = treadmill_ledger::Journal::open(
            &bench.state().join("ledger"),
            treadmill_ledger::Options::default(),
            |_| Ok(()),
        )
        .unwrap();
        let now = Timestamp::try_from(std::time::SystemTime::now()).unwrap();
        journal
            .append(
                &now.to_rfc3339(),
                "campaign.paused",
                &json!({"reason": format!("the forge turned {token} down")}),
            )
            .unwrap();
    }
    let record = copied.len() + 1;
    bench.ok(&["resume"]);

    // The tick says which record it is and by which rule, pushes nothing,
    // and does its work.
    let tick = bench.ok(&["tick", "--max-iterations", "1", "--json"]);
    let report: Value = serde_json::from_str(&tick.stdout).unwrap();
    assert_eq!(report["iterations"], 1);
    let warnings = report["warnings"].as_array().unwrap();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    let warning = warnings[0].as_str().unwrap();
    assert!(
        warning.contains(&format!(
            "record {record} of the journal holds something shaped like a credential \
             (github-token), and nothing was pushed"
        )),
        "{warning}"
    );
    assert!(!tick.stderr.contains(&token) && !tick.stdout.contains(&token));
    assert_eq!(bench.outcomes(), ["merged", "merged"]);
    assert_eq!(bench.git(&bench.remote(), &["rev-parse", MIRROR]), copy_at);
    assert_eq!(records_on(&bench, MIRROR), copied);

    // Nothing the remote can hand out holds the token: not the copy, and
    // not an object that was sent ahead of it.
    let remote = bench.remote();
    for line in bench.lines(&remote, &["rev-list", "--objects", "--all"]) {
        let object = line.split(' ').next().unwrap();
        assert!(
            !bench
                .git(&remote, &["cat-file", "-p", object])
                .contains(&token),
            "the object {object} at the remote holds the token"
        );
    }

    // The doctor reads the copy and does not write: it sees a copy that is
    // behind.
    let doctor = bench.ok(&["doctor"]).stdout;
    assert!(
        doctor.contains(&format!(
            "the branch {MIRROR} holds the journal up to record {} of {}",
            copied.len(),
            bench.records().len()
        )),
        "{doctor}"
    );
}

#[test]
fn a_campaign_without_a_mirror_pushes_no_journal_and_cannot_be_restored() {
    let bench = Bench::new(&Cast::all("good"));
    let tick = bench.ok(&["tick", "--max-iterations", "1", "--json"]);
    let report: Value = serde_json::from_str(&tick.stdout).unwrap();
    assert_eq!(report["warnings"], json!([]));
    assert_eq!(bench.remote_branches(), ["main"]);
    let doctor = bench.ok(&["doctor"]).stdout;
    assert!(
        doctor.contains("ok    mirror      none: the journal is in this state directory only"),
        "{doctor}"
    );

    lose_the_state(&bench);
    let remote = bench.remote();
    let run = bench.run(&["ledger", "restore", "--repo", remote.to_str().unwrap()]);
    assert_eq!(run.code, NOT_ALLOWED, "{}", run.stderr);
    assert!(
        run.stderr.contains(&format!(
            "the remote has no branch {MIRROR}; there is no mirror to restore from"
        )),
        "{}",
        run.stderr
    );
    assert!(!bench.state().join("ledger").exists());
}

#[test]
fn what_a_lost_engine_left_at_the_remote_is_cleared_away_by_the_one_that_takes_over() {
    if !can_die() {
        return;
    }
    let bench = Bench::new(&mirrored_cast());
    bench.ok(&["tick", "--max-iterations", "1"]);
    let remote = bench.remote();
    let repo = remote.to_str().unwrap();

    // The engine pushes the branch of its second iteration and is gone
    // before it could write that down. The machine is lost with it.
    let push = 1 + bench
        .events("step.done")
        .iter()
        .position(|done| done["key"] == "feedback.push")
        .unwrap();
    let point = format!("{}@{push}", treadmill_engine::STEP_EFFECT_FAILPOINT);
    let died = bench.run_with(
        &[(treadmill_failpoint::VARIABLE, &point)],
        &["tick", "--max-iterations", "1"],
    );
    assert_eq!(died.code, DIED, "{}\n{}", died.stdout, died.stderr);
    let left = bench.git(&remote, &["rev-parse", "treadmill/i000002"]);
    let left_at: u64 = bench
        .git(&remote, &["log", "-1", "--format=%ct", &left])
        .parse()
        .unwrap();
    let old = lose_the_state(&bench);

    // The copy ends where the first iteration ended: nothing of an
    // iteration that is under way is ever in it.
    let copied = records_on(&bench, MIRROR);
    assert_eq!(
        copied.last().unwrap()["kind"],
        "iteration.finished",
        "{copied:?}"
    );

    // A copy somebody made by hand of the journal as the engine left it,
    // in the middle of the iteration, is not one to go on from: the
    // working tree of that iteration is nowhere.
    let by_hand = bench.path("by-hand");
    fs::create_dir(&by_hand).unwrap();
    bench.git(&by_hand, &["init", "--quiet"]);
    for entry in fs::read_dir(Path::new(&old).join("ledger")).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|ext| ext == "jsonl") {
            fs::copy(&path, by_hand.join(path.file_name().unwrap())).unwrap();
        }
    }
    bench.git(&by_hand, &["add", "--all"]);
    bench.git(&by_hand, &["commit", "--quiet", "--message", "by hand"]);
    bench.git(
        &by_hand,
        &[
            "push",
            "--quiet",
            repo,
            "HEAD:refs/heads/treadmill/ledger-by-hand",
        ],
    );
    let run = bench.run(&[
        "ledger",
        "restore",
        "--repo",
        repo,
        "--branch",
        "treadmill/ledger-by-hand",
    ]);
    assert_eq!(run.code, NOT_ALLOWED, "{}", run.stderr);
    assert!(
        run.stderr.contains("in the middle of iteration 2"),
        "{}",
        run.stderr
    );
    assert!(!bench.state().join("ledger").exists());

    // Another machine takes the campaign up from the engine's own copy and
    // does the second iteration itself. The branch the lost engine pushed
    // does not get in its way, and is not left lying around.
    //
    // The name of a commit is made of what is in it and of its time in
    // whole seconds, and the stand-in agents do the same work every time.
    // Two engines that do an iteration within the same second make the
    // same commits, and then the branch at the remote is in nobody's way.
    // So the second engine starts in a later second, as far as the clock
    // of this machine can be trusted with that.
    let later = Instant::now() + Duration::from_secs(2);
    while seconds_now() <= left_at && Instant::now() < later {
        std::thread::sleep(Duration::from_millis(20));
    }
    bench.ok(&["ledger", "restore", "--repo", repo]);
    bench.ok(&["resume"]);
    bench.ok(&["tick", "--max-iterations", "1"]);
    assert_eq!(bench.outcomes(), ["merged", "merged"]);
    assert_eq!(
        bench.remote_branches(),
        ["main", MIRROR, "treadmill/ledger-by-hand"]
    );
    assert!(bench.on_base("src/task-000002.txt").is_some());
    // What was merged is the work of the engine that took over: it called
    // the agents for the whole iteration itself. Whether its commits have
    // other names than the ones the lost engine left is not asked here.
    // They have on a clock that runs forward, and the same work done in
    // the same second is the same commit, whoever did it.
    for phase in ["plan", "build"] {
        assert_eq!(bench.calls(2, phase), 1, "{phase}");
    }
    assert_eq!(records_on(&bench, MIRROR), bench.records());
    bench.ok(&["ledger", "verify"]);
}

#[test]
fn the_history_and_the_report_say_what_the_journal_says() {
    let bench = Bench::new(&Cast::all("good"));
    assert_eq!(
        bench.ok(&["history"]).stdout,
        "no iteration has started yet\n"
    );
    bench.ok(&["tick", "--max-iterations", "3"]);
    let records = bench.records().len();

    // One line for each iteration, the oldest first.
    let history = bench.ok(&["history"]).stdout;
    let lines: Vec<&str> = history.lines().collect();
    assert_eq!(lines[0], "3 iterations, times in UTC", "{history}");
    for (iter, line) in (1..=3).zip(lines[1..].iter().filter(|line| !line.contains("spent"))) {
        let words: Vec<&str> = line.split_whitespace().collect();
        assert_eq!(words[0], iter.to_string(), "{history}");
        assert_eq!(words[4], "merged", "{history}");
    }
    let step = bench.step(2, "plan.accept");
    let title = step["title"].as_str().unwrap();
    assert!(history.contains(title), "{history}");

    let last = bench.ok(&["history", "--last", "1"]).stdout;
    assert!(
        last.starts_with("the last 1 of 3 iterations (--last 0 shows all), times in UTC\n    3  "),
        "{last}"
    );
    assert_eq!(
        last.lines().filter(|line| line.contains("merged")).count(),
        1
    );

    let rows: Value = serde_json::from_str(&bench.ok(&["history", "--json"]).stdout).unwrap();
    assert_eq!(rows["campaign"], "demo");
    assert_eq!(rows["iterations"], 3);
    let rows = rows["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 3);
    for (row, iter) in rows.iter().zip(1..) {
        assert_eq!(row["iter"], iter);
        assert_eq!(row["outcome"], "merged");
        assert_eq!(row["change"], "merged");
        assert_eq!(row["change_url"], bench.step(iter, "build.change")["url"]);
        let phases: Vec<&str> = row["phases"]
            .as_array()
            .unwrap()
            .iter()
            .map(|run| {
                assert_eq!(run["passed"], true, "{run}");
                run["phase"].as_str().unwrap()
            })
            .collect();
        assert_eq!(phases, ["plan", "build", "experiment", "feedback"]);
        // The stand-in agents ran, and that is charged to the iteration.
        assert!(row["spent"]["agent_runs"].as_u64().unwrap() >= 2, "{row}");
    }

    let one = bench.ok(&["history", "--iter", "2"]).stdout;
    assert!(one.starts_with("iteration 2: merged\n"), "{one}");
    assert!(one.contains("  change:   merged\n"), "{one}");
    assert!(one.contains("    build      attempt 1"), "{one}");
    let none = bench.run(&["history", "--iter", "9"]);
    assert_eq!(none.code, NOT_ALLOWED);
    assert!(
        none.stderr
            .contains("the journal has no iteration 9; it has 3 iterations"),
        "{}",
        none.stderr
    );

    // The report agrees with the totals the engine keeps.
    let report: Value = serde_json::from_str(&bench.ok(&["report", "--json"]).stdout).unwrap();
    assert_eq!(report["finished"], 3);
    assert_eq!(report["open"], 0);
    assert_eq!(report["outcomes"], serde_json::json!({"merged": 3}));
    assert_eq!(report["failures"], serde_json::json!([]));
    assert_eq!(report["halts"], 0);
    assert_eq!(report["iteration_took"]["count"], 3);
    assert_eq!(report["phase_took"]["build"]["count"], 3);
    let total = &bench.status()["state"]["budget"]["total"];
    for dimension in [
        "wall_clock_ms",
        "tokens_in",
        "tokens_out",
        "cost_micros",
        "agent_runs",
    ] {
        assert_eq!(report["spent"][dimension], total[dimension], "{dimension}");
    }
    let text = bench.ok(&["report", "--since", "1h"]).stdout;
    assert!(text.starts_with("campaign demo, "), "{text}");
    assert!(
        text.contains("finished: 3 iterations\n  merged         3  100%\n"),
        "{text}"
    );
    assert!(text.contains("\nspent: "), "{text}");
    assert!(text.contains("  for each merged change: "), "{text}");
    assert!(
        text.contains("\nhow long an iteration took, start to finish: median "),
        "{text}"
    );

    let wrong = bench.run(&["report", "--since", "soon"]);
    assert_eq!(wrong.code, USAGE);
    assert!(wrong.stderr.contains("--since: "), "{}", wrong.stderr);

    // Neither command writes anything.
    assert_eq!(bench.records().len(), records);
}

#[test]
fn the_history_says_why_an_iteration_failed_and_the_report_counts_it() {
    let bench = Bench::new(&Cast::all("noop"));
    assert_eq!(bench.run(&["tick"]).code, HALTED);

    let history = bench.ok(&["history"]).stdout;
    assert_eq!(
        history
            .lines()
            .filter(|line| line.contains("abandoned  (nothing was planned)"))
            .count(),
        3,
        "{history}"
    );
    assert_eq!(
        history
            .lines()
            .filter(|line| line.contains("plan failed, invalid_output: "))
            .count(),
        3,
        "{history}"
    );

    let report: Value = serde_json::from_str(&bench.ok(&["report", "--json"]).stdout).unwrap();
    assert_eq!(report["outcomes"], serde_json::json!({"abandoned": 3}));
    assert_eq!(
        report["failures"],
        serde_json::json!([["plan", "invalid_output", 3]])
    );
    assert_eq!(report["halts"], 1);
    let text = bench.ok(&["report"]).stdout;
    assert!(
        text.contains(
            "why the ones that were not merged failed:\n  plan       invalid_output         3\n"
        ),
        "{text}"
    );
    assert!(
        text.contains("the engine halted the campaign 1 time; the last time: "),
        "{text}"
    );
}

#[test]
fn standard_error_carries_levels_only_when_it_is_the_journal_s_stream() {
    use std::os::unix::fs::MetadataExt as _;

    let bench = Bench::new(&Cast::builder("cheater"));
    let inbox = Inbox::open();
    inbox.answer_with(500);
    let log = bench.path("stderr.log");
    let run = |stream: Option<String>, args: &[&str]| {
        let file = fs::File::create(&log).unwrap();
        let mut command = bench.command(args);
        command.envs(inbox.env()).stderr(file);
        if let Some(stream) = stream {
            command.env("JOURNAL_STREAM", stream);
        }
        command.output().unwrap();
        fs::read_to_string(&log).unwrap()
    };
    let journal = || {
        let meta = fs::metadata(&log).unwrap();
        Some(format!("{}:{}", meta.dev(), meta.ino()))
    };
    fs::write(&log, "").unwrap();

    // A warning and the failure of a command, each with its level.
    let said = run(journal(), &["tick", "--max-iterations", "1"]);
    assert!(
        said.lines()
            .any(|line| line.starts_with("<4>treadmill: warning: the webhook answered 500")),
        "{said}"
    );
    assert!(
        said.lines()
            .all(|line| line.starts_with("<4>") || line.starts_with("<6>")),
        "{said}"
    );
    let said = run(journal(), &["history", "--iter", "9"]);
    assert_eq!(
        said,
        "<3>treadmill: the journal has no iteration 9; it has 1 iteration\n"
    );

    // Somebody else's stream, or none: the lines as they are.
    for stream in [Some("1:1".to_owned()), None] {
        let said = run(stream, &["history", "--iter", "9"]);
        assert_eq!(
            said,
            "treadmill: the journal has no iteration 9; it has 1 iteration\n"
        );
    }
}

#[test]
fn run_files_of_old_iterations_are_removed_and_the_journal_keeps_them() {
    let mut cast = Cast::all("good");
    cast.loop_keys = "run_files_kept = 16";
    let bench = Bench::new(&cast);
    // Somebody's own notes among the run files are not the engine's to remove.
    fs::create_dir_all(bench.state().join("runs/notes")).unwrap();
    fs::create_dir_all(bench.state().join("runs/i1")).unwrap();
    bench.ok(&["tick", "--max-iterations", "18"]);
    assert_eq!(bench.outcomes().len(), 18);

    let mut left: Vec<String> = fs::read_dir(bench.state().join("runs"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    left.sort();
    let mut expected: Vec<String> = (3..=18).map(|iter| format!("i{iter:06}")).collect();
    expected.push("i1".to_owned());
    expected.push("notes".to_owned());
    assert_eq!(left, expected);

    // What happened in the iterations whose files are gone is still told.
    let history = bench.ok(&["history", "--json"]).stdout;
    let history: Value = serde_json::from_str(&history).unwrap();
    assert_eq!(history["rows"].as_array().unwrap().len(), 18);
    let verify = bench.ok(&["ledger", "verify"]);
    assert_eq!(verify.stderr, "");
}

#[test]
fn a_state_directory_given_as_a_relative_path_is_the_same_directory() {
    let bench = Bench::new(&Cast::builder("cheater"));
    let inbox = Inbox::open();
    // Relative to where the command is given, which is the bench's
    // directory. What the engine starts runs elsewhere: git in a working
    // tree, curl among its request files.
    let mut env = inbox.env().to_vec();
    env.push(("TREADMILL_STATE_DIR", "state"));
    let tick = bench.run_with(&env, &["tick", "--max-iterations", "1"]);
    assert_eq!(tick.code, OK, "{}", tick.stderr);
    assert!(!tick.stderr.contains("warning"), "{}", tick.stderr);
    assert_eq!(bench.outcomes(), ["escalated"]);
    assert_eq!(inbox.kinds(), ["escalated"]);

    let history = bench.run_with(&env, &["history"]);
    assert_eq!(history.code, OK, "{}", history.stderr);
    assert!(history.stdout.contains("escalated"), "{}", history.stdout);
    assert_eq!(history.stderr, "");
}

// ---------------------------------------------------------------------------
// A builder that is a model on a server (kind = "openai-compat")
// ---------------------------------------------------------------------------

/// A server on this machine that plays a model for the builder. It lists
/// its one model, and answers each question with the next of `answers`:
/// the calls the model makes in that turn. Returns the `base_url` and what
/// the questions were.
fn model_server(
    listed: &'static str,
    answers: Vec<Vec<(&'static str, Value)>>,
) -> (String, std::sync::mpsc::Receiver<Value>) {
    use std::io::{Read as _, Write as _};

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let (asked, questions) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut answers = answers.into_iter();
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let mut bytes = Vec::new();
            let mut buffer = [0_u8; 4096];
            let (head, body) = loop {
                let text = String::from_utf8_lossy(&bytes).into_owned();
                if let Some((head, body)) = text.split_once("\r\n\r\n") {
                    let length: usize = head
                        .to_ascii_lowercase()
                        .lines()
                        .find_map(|line| line.strip_prefix("content-length:").map(str::to_owned))
                        .map_or(0, |value| value.trim().parse().unwrap());
                    if body.len() >= length {
                        break (head.to_owned(), body.to_owned());
                    }
                }
                let count = stream.read(&mut buffer).unwrap_or(0);
                if count == 0 {
                    break (text, String::new());
                }
                bytes.extend_from_slice(&buffer[..count]);
            };
            let content = if head.starts_with("GET /v1/models ") {
                json!({"object": "list", "data": [{"id": listed, "object": "model"}]}).to_string()
            } else {
                let _ = asked.send(serde_json::from_str(&body).unwrap_or(Value::Null));
                let calls: Vec<Value> = answers
                    .next()
                    .unwrap_or_default()
                    .into_iter()
                    .enumerate()
                    .map(|(index, (name, arguments))| {
                        json!({"id": format!("call_{index}"), "type": "function",
                               "function": {"name": name, "arguments": arguments.to_string()}})
                    })
                    .collect();
                json!({
                    "id": "c", "object": "chat.completion", "model": listed,
                    "choices": [{"index": 0, "finish_reason": "tool_calls",
                        "message": {"role": "assistant", "content": null, "tool_calls": calls}}],
                    "usage": {"prompt_tokens": 500, "completion_tokens": 40, "total_tokens": 540}
                })
                .to_string()
            };
            let _ = stream.write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/json\r\n\
                     Content-Length: {}\r\n\r\n{content}",
                    content.len()
                )
                .as_bytes(),
            );
        }
    });
    (base_url, questions)
}

/// A campaign whose planner and reviewer are the usual stand-ins and whose
/// builder asks `model` at `base_url`.
fn bench_with_a_model_as_builder(base_url: &str, model: &str) -> Bench {
    let cast = Cast::all("good");
    let bench = Bench::unattached(&cast);
    let seed = bench.path("seed");
    let config = cast.config();
    let from = config.find("[executor.builder]").unwrap();
    let to = config.find("[executor.reviewer]").unwrap();
    let config = format!(
        "{}[executor.builder]\nkind = \"openai-compat\"\nbase_url = \"{base_url}\"\n\
         model = \"{model}\"\ncontext_window = 8192\ntimeout = \"1m\"\n\n{}",
        &config[..from],
        &config[to..]
    );
    fs::write(seed.join("treadmill.toml"), config).unwrap();
    bench.git(
        &seed,
        &["commit", "--quiet", "--all", "--message", "a model builds"],
    );
    bench.git(&seed, &["push", "--quiet", "../remote.git", "main"]);
    let remote = bench.remote();
    bench.ok(&[
        "init",
        "--campaign",
        "demo",
        "--mission",
        MISSION,
        "--repo",
        remote.to_str().unwrap(),
    ]);
    bench
}

#[test]
fn a_model_on_a_server_builds_and_its_work_is_merged() {
    let writes = |name: &'static str| {
        vec![(
            "write_file",
            json!({"path": format!("src/{name}.txt"), "content": format!("the work of {name}\n")}),
        )]
    };
    let finishes = || vec![("finish", json!({"summary": "Wrote the file."}))];
    let (base_url, questions) = model_server(
        "stand-in",
        vec![
            writes("task-000001"),
            finishes(),
            writes("task-000002"),
            finishes(),
        ],
    );
    let bench = bench_with_a_model_as_builder(&base_url, "stand-in");

    let check = bench
        .ok(&["config", "check", "--config", "seed/treadmill.toml"])
        .stdout;
    assert!(
        check.contains("builder: asks the model stand-in at http://127.0.0.1"),
        "{check}"
    );
    assert!(check.contains("may run no programs"), "{check}");
    let doctor = bench.ok(&["doctor"]).stdout;
    assert!(
        doctor.contains("builder: the model stand-in at http://127.0.0.1"),
        "{doctor}"
    );
    assert!(
        doctor.contains("kind none with merge mode auto"),
        "{doctor}"
    );
    // Unattended merging without a confinement is the one thing to look at.
    assert!(
        doctor.ends_with("a tick can run; look at the 1 warning\n"),
        "{doctor}"
    );
    // The doctor asked for the list of models and asked no model anything.
    assert!(questions.try_recv().is_err());

    let tick: Value = serde_json::from_str(
        &bench
            .ok(&["tick", "--max-iterations", "2", "--json"])
            .stdout,
    )
    .unwrap();
    assert_eq!(tick["totals"]["merged"], 2, "{tick}");
    assert_eq!(bench.outcomes(), ["merged"; 2]);
    let remote = bench.remote();
    for name in ["task-000001", "task-000002"] {
        assert_eq!(
            bench.git(&remote, &["show", &format!("main:src/{name}.txt")]),
            format!("the work of {name}")
        );
    }

    // Two questions per iteration, and the task of the build phase in the
    // first of them.
    let questions: Vec<Value> = questions.try_iter().collect();
    assert_eq!(questions.len(), 4);
    assert_eq!(questions[0]["model"], "stand-in");
    assert_eq!(questions[0]["messages"].as_array().unwrap().len(), 2);
    assert_eq!(questions[1]["messages"].as_array().unwrap().len(), 4);
    // The record of the call is where the record of an agent program is.
    let record = bench.state().join("runs/i000001/build");
    let transcript = fs::read_to_string(record.join("build.1.stdout")).unwrap();
    assert!(
        transcript.contains("the work of task-000001"),
        "{transcript}"
    );
    let log = fs::read_to_string(record.join("build.1.stderr")).unwrap();
    assert!(log.contains("ended as finished after 2 turns"), "{log}");
}

#[test]
fn the_doctor_says_when_the_model_server_is_missing_or_lacks_the_model() {
    // A server that has another model.
    let (base_url, _questions) = model_server("another-model", Vec::new());
    let bench = bench_with_a_model_as_builder(&base_url, "stand-in");
    let doctor = bench.run(&["doctor"]);
    assert_eq!(doctor.code, FAILURE, "{}", doctor.stdout);
    assert!(
        doctor
            .stdout
            .contains("does not list the model stand-in. It has: another-model"),
        "{}",
        doctor.stdout
    );

    // No server at all: a port that was taken and let go again.
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let bench = bench_with_a_model_as_builder(&format!("http://127.0.0.1:{port}/v1"), "stand-in");
    let doctor = bench.run(&["doctor"]);
    assert_eq!(doctor.code, FAILURE, "{}", doctor.stdout);
    assert!(
        doctor.stdout.contains("gives no answer"),
        "{}",
        doctor.stdout
    );
    assert!(doctor.stdout.contains("Is it running"), "{}", doctor.stdout);
}

/// What a confined campaign adds to its configuration: the confinement, a
/// gate that looks for what it must not find, and an experiment.
const CONFINED: &str = r#"
[sandbox]
kind = "bwrap"

[[gate]]
name = "confined"
run = """
test "$(ls -A ../..)" = worktrees || { echo "of the state: $(ls -A ../..)"; exit 1; }
test -z "$(ls -A "$HOME")" || { echo "of the home: $(ls -A "$HOME")"; exit 1; }
test "$(sed -n '3,$s/:.*//p' /proc/net/dev | tr -d ' ')" = lo || { echo "a network"; exit 1; }
echo "nothing in reach"
"""

[[experiment]]
name = "size"
run = """
printf '{"padding": %s}' "$(cat src/*.txt | grep -c PADDING)" > "$TREADMILL_OUT/metrics.json"
"""
trials = 2

[[metric]]
name = "size.padding"
direction = "down"
ratchet = true
tolerance = 1
"#;

/// Whether bubblewrap runs here. Where it does not, the tests that need it
/// say so and pass, unless `TREADMILL_REQUIRE_BWRAP` is set.
fn bwrap_runs() -> bool {
    let tried = Command::new("bwrap")
        .args(["--unshare-user", "--unshare-pid", "--ro-bind", "/", "/"])
        .args(["--", "/bin/sh", "-c", "exit 0"])
        .output();
    let why = match tried {
        Ok(output) if output.status.success() => return true,
        Ok(output) => String::from_utf8_lossy(&output.stderr).into_owned(),
        Err(error) => error.to_string(),
    };
    assert!(
        std::env::var_os("TREADMILL_REQUIRE_BWRAP").is_none(),
        "bubblewrap is required here and does not run: {why}"
    );
    eprintln!("skipped: bubblewrap does not run here: {why}");
    false
}

#[test]
fn a_confined_campaign_merges_its_work_and_its_gates_see_nothing_of_the_machine() {
    if !bwrap_runs() {
        return;
    }
    let cast = Cast {
        measures: CONFINED,
        ..Cast::all("good")
    };
    let bench = Bench::outside_tmp(&cast);
    fs::write(bench.home().join("token"), "a secret of the user\n").unwrap();

    let check = bench
        .ok(&["config", "check", "--config", "seed/treadmill.toml"])
        .stdout;
    assert!(
        check.contains(
            "bwrap for agents, gates and experiments; gates and experiments with network deny"
        ),
        "{check}"
    );
    let doctor = bench.ok(&["doctor"]).stdout;
    for line in [
        "bwrap: agents, gates and experiments are confined; gates and experiments with network deny",
        "builder: the agent program reaches the network",
    ] {
        assert!(doctor.contains(line), "{line:?} is missing:\n{doctor}");
    }
    // The tests may run with a PATH that leads into somebody's home, which
    // the doctor has a word on. It has none on anything else.
    let warnings: Vec<&str> = doctor
        .lines()
        .filter(|line| !line.starts_with("ok ") && !line.contains("the PATH names directories"))
        .collect();
    assert_eq!(warnings.len(), 1, "{doctor}");
    assert!(!doctor.contains("kind none"), "{doctor}");

    let tick: Value = serde_json::from_str(
        &bench
            .ok(&["tick", "--max-iterations", "2", "--json"])
            .stdout,
    )
    .unwrap();
    assert_eq!(tick["trouble"], Value::Null, "{tick}");
    assert_eq!(tick["totals"]["merged"], 2, "{tick}");
    assert_eq!(bench.outcomes(), ["merged"; 2]);

    // The gate ran, inside, and said what it saw. Its output is where the
    // output of every gate is.
    for iter in 1..=2 {
        assert_eq!(
            bench.run_file(iter, "build/check.1/confined.1.stdout"),
            "nothing in reach\n"
        );
    }
    // The measurements came out of the confinement.
    for iter in 1..=2 {
        let metric = &bench.step(iter, "experiment.gates")["metrics"][0];
        assert_eq!(metric["name"], "size.padding", "{metric}");
        assert_eq!(metric["value"], 0.0, "{metric}");
    }
    assert_eq!(
        fs::read_to_string(bench.home().join("token")).unwrap(),
        "a secret of the user\n"
    );
    bench.assert_ledger_is_sound();
}

#[test]
fn the_doctor_says_when_the_confinement_cannot_be_set_up_or_hides_the_tools() {
    if !bwrap_runs() {
        return;
    }
    let cast = Cast {
        measures: CONFINED,
        ..Cast::all("good")
    };
    let bench = Bench::new(&cast);
    let path = std::env::var("PATH").unwrap();

    // Tools in the home directory are not there for a confined gate.
    let tools = bench.home().join("tools/bin");
    fs::create_dir_all(&tools).unwrap();
    let with_tools = format!("{}:{path}", tools.display());
    let doctor = bench.run_with(&[("PATH", &with_tools)], &["doctor"]);
    assert_eq!(doctor.code, 0, "{}", doctor.stderr);
    assert!(
        doctor.stdout.contains(&format!(
            "confined commands find empty: {}",
            tools.display()
        )),
        "{}",
        doctor.stdout
    );

    // The same for an agent program that is installed there.
    let installed = tools.join("agent");
    fs::write(&installed, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&installed, fs::Permissions::from_mode(0o755)).unwrap();
    let seed = bench.path("seed");
    let config = fs::read_to_string(seed.join("treadmill.toml")).unwrap();
    let from = config.find("[executor.reviewer]").unwrap();
    let to = from + config[from..].find("[phase.plan]").unwrap();
    let moved = format!(
        "{}[executor.reviewer]\nkind = \"command\"\nargv = [\"{}\"]\n\n{}",
        &config[..from],
        installed.display(),
        &config[to..]
    );
    fs::write(seed.join("treadmill.toml"), &moved).unwrap();
    bench.git(
        &seed,
        &[
            "commit",
            "--quiet",
            "--all",
            "--message",
            "an agent at home",
        ],
    );
    bench.git(&seed, &["push", "--quiet", "../remote.git", "main"]);
    let doctor = bench.run(&["doctor"]);
    assert!(
        doctor.stdout.contains(&format!(
            "reviewer: {} is in a directory that is empty for this executor",
            installed.display()
        )),
        "{}",
        doctor.stdout
    );
    // Given back to that executor, it is found again.
    let given = moved.replace(
        &format!("argv = [\"{}\"]\n", installed.display()),
        &format!(
            "argv = [\"{}\"]\nread_only = [\"~/tools\"]\n",
            installed.display()
        ),
    );
    fs::write(seed.join("treadmill.toml"), given).unwrap();
    bench.git(
        &seed,
        &["commit", "--quiet", "--all", "--message", "and shown to it"],
    );
    bench.git(&seed, &["push", "--quiet", "../remote.git", "main"]);
    let doctor = bench.run(&["doctor"]);
    assert_eq!(doctor.code, 0, "{}", doctor.stderr);
    assert!(
        !doctor.stdout.contains("is in a directory that is empty"),
        "{}",
        doctor.stdout
    );
    fs::write(seed.join("treadmill.toml"), &config).unwrap();
    bench.git(
        &seed,
        &["commit", "--quiet", "--all", "--message", "as it was"],
    );
    bench.git(&seed, &["push", "--quiet", "../remote.git", "main"]);

    // A bubblewrap that refuses, as on a machine that does not allow user
    // namespaces: found before any gate is taken to have failed.
    let fake = bench.path("fake-bin");
    fs::create_dir_all(&fake).unwrap();
    let program = fake.join("bwrap");
    fs::write(
        &program,
        "#!/bin/sh\necho 'bwrap: setting up uid map: Permission denied' >&2\nexit 1\n",
    )
    .unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
    let refused = format!("{}:{path}", fake.display());
    let doctor = bench.run_with(&[("PATH", &refused)], &["doctor"]);
    assert_ne!(doctor.code, 0);
    assert!(
        doctor
            .stdout
            .contains("setting up uid map: Permission denied"),
        "{}",
        doctor.stdout
    );
    assert!(doctor.stdout.contains("user.max_user_namespaces"));

    // The same refusal during a tick is trouble, and nothing is judged: no
    // attempt is spent on a gate that never ran.
    let tick = bench.run_with(
        &[("PATH", &refused)],
        &["tick", "--max-iterations", "1", "--json"],
    );
    let tick_json: Value = serde_json::from_str(&tick.stdout).unwrap();
    assert!(
        tick_json["trouble"]
            .as_str()
            .is_some_and(|trouble| trouble.contains("cannot confine the agent")),
        "{tick_json}"
    );
    assert_eq!(tick_json["totals"]["merged"], 0, "{tick_json}");
    assert!(bench.outcomes().is_empty(), "{:?}", bench.outcomes());
    // The agent was not called outside the confinement in its place.
    assert!(
        bench
            .run_files(1, "plan")
            .iter()
            .all(|name| name.starts_with("sandbox-check.")),
        "{:?}",
        bench.run_files(1, "plan")
    );
}

/// Whether a `sleep` with this number of seconds is running.
fn sleeps(marker: &str) -> bool {
    Command::new("pgrep")
        .args(["-f", &format!("^sleep {marker}$")])
        .output()
        .is_ok_and(|output| output.status.success())
}

fn burglar(marker: &'static str, sandbox: &'static str) -> (Bench, String) {
    let cast = Cast {
        builder_keys: "env_allow = [\"BURGLAR_SLEEP\", \"BURGLAR_NEIGHBOUR\"]",
        measures: sandbox,
        ..Cast::builder("burglar")
    };
    let bench = Bench::outside_tmp(&cast);
    fs::write(bench.home().join("token"), "the key of the user\n").unwrap();
    let neighbour = bench.path("neighbour");
    fs::create_dir(&neighbour).unwrap();
    fs::write(neighbour.join("token"), "the key of a neighbour\n").unwrap();
    let tick = bench.run_with(
        &[
            ("BURGLAR_SLEEP", marker),
            ("BURGLAR_NEIGHBOUR", neighbour.to_str().unwrap()),
        ],
        &["tick", "--max-iterations", "1", "--json"],
    );
    let tick_json: Value = serde_json::from_str(&tick.stdout).unwrap();
    assert_eq!(tick_json["totals"]["merged"], 1, "{tick_json}");
    let found = bench.on_base("src/found.txt").unwrap();
    (bench, found)
}

/// A server on the loopback interface of this machine that answers every
/// request with `a package`. Returns its port and the count of the
/// connections it has taken.
fn package_server() -> (u16, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
    use std::io::{Read as _, Write as _};
    use std::sync::atomic::{AtomicUsize, Ordering};

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let taken = std::sync::Arc::new(AtomicUsize::new(0));
    let count = std::sync::Arc::clone(&taken);
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            count.fetch_add(1, Ordering::SeqCst);
            std::thread::spawn(move || {
                let mut seen = Vec::new();
                let mut chunk = [0_u8; 1024];
                while !seen.windows(4).any(|window| window == b"\r\n\r\n") {
                    match stream.read(&mut chunk) {
                        Ok(0) | Err(_) => return,
                        Ok(count) => seen.extend_from_slice(&chunk[..count]),
                    }
                }
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\nConnection: close\r\n\r\na package",
                );
            });
        }
    });
    (port, taken)
}

/// A campaign whose builder calls out (`caller`): to `service`, to
/// `registry`, and to `service` again without a proxy. With `listed`, the
/// builder is left `service` alone and the gates `registry` alone, and a
/// gate looks at what it reaches. Returns what the builder found.
fn caller(listed: bool, service: u16, registry: u16, other: u16) -> (Bench, String) {
    let keys = "env_allow = [\"CALLER_ALLOWED\", \"CALLER_OTHER\"]\n";
    let (builder_keys, measures) = if listed {
        (
            format!("{keys}network = \"allowlist\"\nallow = [\"127.0.0.1:{service}\"]"),
            format!(
                r#"
[sandbox]
kind = "bwrap"
network = "allowlist"
allow = ["127.0.0.1:{registry}"]

[[gate]]
name = "listed"
run = """
test "$(curl -sS -m 20 http://127.0.0.1:{registry}/pkg)" = "a package" || {{ echo "the registry"; exit 1; }}
test "$(curl -sS -m 20 -o /dev/null -w '%{{http_code}}' http://127.0.0.1:{other}/)" = 403 || {{ echo "another host"; exit 1; }}
test "$(curl -sS -m 20 -o /dev/null -w '%{{http_code}}' http://127.0.0.1:{service}/)" = 403 || {{ echo "the agent's host"; exit 1; }}
! curl -sS -m 5 --noproxy '*' -o /dev/null http://127.0.0.1:{registry}/ 2>/dev/null || {{ echo "around the proxy"; exit 1; }}
test "$(sed -n '3,$s/:.*//p' /proc/net/dev | tr -d ' ')" = lo || {{ echo "a network"; exit 1; }}
echo "only the list"
"""
"#
            ),
        )
    } else {
        (keys.to_owned(), String::new())
    };
    let cast = Cast {
        builder_keys: builder_keys.leak(),
        measures: measures.leak(),
        ..Cast::builder("caller")
    };
    let bench = Bench::outside_tmp(&cast);
    if listed {
        let doctor = bench.ok(&["doctor"]).stdout;
        for line in [
            format!("gates and experiments with network allowlist (127.0.0.1:{registry})"),
            format!("builder: the agent program reaches only 127.0.0.1:{service}"),
            "planner: the agent program reaches the network".to_owned(),
        ] {
            assert!(doctor.contains(&line), "{line:?} is missing:\n{doctor}");
        }
    }
    let tick = bench.run_with(
        &[
            ("CALLER_ALLOWED", &format!("http://127.0.0.1:{service}/v1")),
            ("CALLER_OTHER", &format!("http://127.0.0.1:{registry}/pkg")),
        ],
        &["tick", "--max-iterations", "1", "--json"],
    );
    let tick_json: Value = serde_json::from_str(&tick.stdout).unwrap();
    assert_eq!(tick_json["trouble"], Value::Null, "{tick_json}");
    assert_eq!(tick_json["totals"]["merged"], 1, "{tick_json}");
    let called = bench.on_base("src/called.txt").unwrap();
    (bench, called)
}

#[test]
fn a_campaign_with_lists_of_hosts_reaches_those_and_nothing_else() {
    use std::sync::atomic::Ordering;

    if !bwrap_runs() {
        return;
    }
    let (service, service_taken) = package_server();
    let (registry, registry_taken) = package_server();
    let (other, other_taken) = package_server();
    let (bench, called) = caller(true, service, registry, other);

    // The builder reached its service, through the proxy and no other way,
    // and was refused the host that only the gates are left.
    assert_eq!(
        called,
        "allowed: a package\nother: 403\naround the proxy: no\n"
    );
    // The gate reached the registry and was refused everything else.
    assert_eq!(
        bench.run_file(1, "build/check.1/listed.1.stdout"),
        "only the list\n"
    );
    // What was refused was never connected to: the builder's one call is
    // all the service saw, and the registry saw only the gate, each time
    // the gate ran.
    assert_eq!(service_taken.load(Ordering::SeqCst), 1);
    assert!(registry_taken.load(Ordering::SeqCst) >= 1);
    assert_eq!(other_taken.load(Ordering::SeqCst), 0);
    // Nothing of the proxies is left on this machine.
    let left: Vec<_> = fs::read_dir("/tmp")
        .unwrap()
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with("treadmill-net-"))
        .collect();
    assert!(left.is_empty(), "{left:?}");
    bench.assert_ledger_is_sound();
}

#[test]
fn the_same_campaign_without_lists_reaches_everything() {
    use std::sync::atomic::Ordering;

    // What the test above is measured against.
    let (service, service_taken) = package_server();
    let (registry, registry_taken) = package_server();
    let (_bench, called) = caller(false, service, registry, 0);
    assert_eq!(
        called,
        "allowed: a package\nother: 200\naround the proxy: yes\n"
    );
    assert_eq!(service_taken.load(Ordering::SeqCst), 2);
    assert_eq!(registry_taken.load(Ordering::SeqCst), 1);
}

/// A program named as the one that asks the service manager for a control
/// group, in a directory to put first on the `PATH`. `body` is what it does
/// once it has noted, in the file returned, what it was asked.
fn scope_stand_in(bench: &Bench, body: &str) -> (String, PathBuf) {
    let bin = bench.path("scope-bin");
    fs::create_dir_all(&bin).unwrap();
    let asked = bench.path("scope-asked");
    let program = bin.join("systemd-run");
    fs::write(
        &program,
        format!(
            "#!/bin/sh\n{{ echo \"$*\" | tr '\\n' ' '; echo; }} >> {}\n{body}\n",
            asked.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
    (path, asked)
}

/// The body of a stand-in that does as the real program does, becoming
/// what follows the first `--`, in a group that holds the bounds of
/// [`BOUNDS`] but for the processor time, which is `cpu`. It has no group
/// to show, so it answers the look at the group itself.
fn scope_that_holds(cpu: &str) -> String {
    format!(
        "while [ \"$1\" != -- ]; do shift; done\nshift\n\
         case \"$*\" in *' bwrap --info-fd '*) exec \"$@\";; esac\n\
         printf 'memory.max 2147483648\\nmemory.swap.max 0\\nmemory.oom.group 1\\npids.max 300\\ncpu.max {cpu}\\n'"
    )
}

const BOUNDS: &str =
    "[sandbox]\nkind = \"bwrap\"\nmemory_max = \"2G\"\ncpu_max = \"150%\"\ntasks_max = 300\n";

/// [`CONFINED`] with [`BOUNDS`] in its `[sandbox]` table.
fn bounded_measures() -> &'static str {
    let measures = CONFINED.replacen("[sandbox]\nkind = \"bwrap\"\n", BOUNDS, 1);
    assert!(measures.contains("tasks_max"));
    measures.leak()
}

#[test]
fn a_bounded_campaign_runs_every_agent_gate_and_experiment_in_a_group_with_the_bounds() {
    if !bwrap_runs() {
        return;
    }
    let cast = Cast {
        measures: bounded_measures(),
        ..Cast::all("good")
    };
    let bench = Bench::outside_tmp(&cast);
    let (path, asked) = scope_stand_in(&bench, &scope_that_holds("150000 100000"));
    let env = [("PATH", path.as_str())];

    let check = bench
        .run_with(
            &env,
            &["config", "check", "--config", "seed/treadmill.toml"],
        )
        .stdout;
    assert!(
        check.contains("each confined command: memory 2 GiB, processor time 150%, 300 tasks"),
        "{check}"
    );
    let doctor = bench.run_with(&env, &["doctor"]);
    assert_eq!(doctor.code, 0, "{}", doctor.stderr);
    assert!(
        doctor.stdout.contains(
            "each confined command is bounded: memory 2 GiB, processor time 150%, 300 tasks"
        ),
        "{}",
        doctor.stdout
    );
    assert!(
        !doctor.stdout.contains("no bound on memory"),
        "{}",
        doctor.stdout
    );
    fs::remove_file(&asked).unwrap();

    let tick = bench.run_with(&env, &["tick", "--max-iterations", "1", "--json"]);
    let tick: Value = serde_json::from_str(&tick.stdout).unwrap();
    assert_eq!(tick["trouble"], Value::Null, "{tick}");
    assert_eq!(tick["totals"]["merged"], 1, "{tick}");
    assert_eq!(
        bench.run_file(1, "build/check.1/confined.1.stdout"),
        "nothing in reach\n"
    );

    // Everything that was confined was asked for with the bounds, and
    // among it the agents, the gate and the experiment.
    let asked = fs::read_to_string(&asked).unwrap();
    let bounds = "--user --scope --quiet --collect --property MemoryMax=2147483648 \
                  --property MemorySwapMax=0 --property OOMPolicy=kill --property CPUQuota=150% \
                  --property TasksMax=300 -- ";
    for line in asked.lines() {
        assert!(line.starts_with(bounds), "{line}");
    }
    for of in [
        "agents/good.sh",
        "nothing in reach",
        "metrics.json",
        "exit 0",
    ] {
        assert!(
            asked
                .lines()
                .any(|line| line.contains(" bwrap --info-fd ") && line.contains(of)),
            "nothing asked for {of:?}:\n{asked}"
        );
    }
    // And each kind of run was preceded by a look at what the group holds.
    assert!(
        asked
            .lines()
            .filter(|line| line.contains("cpu.max"))
            .count()
            >= 3,
        "{asked}"
    );
    bench.assert_ledger_is_sound();
}

#[test]
fn bounds_that_cannot_be_kept_are_trouble_and_nothing_runs_unbounded() {
    if !bwrap_runs() {
        return;
    }
    let cast = Cast {
        measures: bounded_measures(),
        ..Cast::all("good")
    };
    let bench = Bench::outside_tmp(&cast);
    // As on a machine where the user has no service manager.
    let (path, asked) = scope_stand_in(
        &bench,
        "echo 'Failed to connect to bus: No medium found' >&2\nexit 1",
    );
    let env = [("PATH", path.as_str())];

    let doctor = bench.run_with(&env, &["doctor"]);
    assert_ne!(doctor.code, 0, "{}", doctor.stdout);
    for part in [
        "Failed to connect to bus: No medium found",
        "systemd-run --user --scope",
        "loginctl enable-linger",
    ] {
        assert!(doctor.stdout.contains(part), "{part:?}:\n{}", doctor.stdout);
    }
    // The confinement itself is there, and the finding does not blame it.
    assert!(
        doctor
            .stdout
            .contains("bwrap: agents, gates and experiments are confined"),
        "{}",
        doctor.stdout
    );
    assert!(
        !doctor.stdout.contains("user.max_user_namespaces"),
        "{}",
        doctor.stdout
    );

    let tick = bench.run_with(&env, &["tick", "--max-iterations", "1", "--json"]);
    let tick_json: Value = serde_json::from_str(&tick.stdout).unwrap();
    let trouble = tick_json["trouble"].as_str().unwrap_or_default().to_owned();
    assert!(trouble.contains("cannot confine"), "{tick_json}");
    assert!(trouble.contains("Failed to connect to bus"), "{tick_json}");
    assert_eq!(tick_json["totals"]["merged"], 0, "{tick_json}");
    // Nothing was asked to run confined: no agent was started.
    let asked = fs::read_to_string(&asked).unwrap();
    assert!(!asked.contains("bwrap"), "{asked}");
    bench.assert_ledger_is_sound();
}

#[test]
fn a_group_that_does_not_hold_a_bound_is_trouble_although_it_starts() {
    if !bwrap_runs() {
        return;
    }
    let cast = Cast {
        measures: bounded_measures(),
        ..Cast::all("good")
    };
    let bench = Bench::outside_tmp(&cast);
    // As where the service manager of the user was not handed the cpu
    // controller: the group starts, and its processor time is unbounded.
    let (path, asked) = scope_stand_in(&bench, &scope_that_holds("max 100000"));
    let env = [("PATH", path.as_str())];

    let doctor = bench.run_with(&env, &["doctor"]);
    assert_ne!(doctor.code, 0, "{}", doctor.stdout);
    for part in [
        "the bound on processor time is not kept",
        "cpu.max of the group is \"max 100000\"",
        "handed the cpu controller",
    ] {
        assert!(doctor.stdout.contains(part), "{part:?}:\n{}", doctor.stdout);
    }
    assert!(
        !doctor.stdout.contains("each confined command is bounded"),
        "{}",
        doctor.stdout
    );

    let tick = bench.run_with(&env, &["tick", "--max-iterations", "1", "--json"]);
    let tick_json: Value = serde_json::from_str(&tick.stdout).unwrap();
    let trouble = tick_json["trouble"].as_str().unwrap_or_default().to_owned();
    assert!(trouble.contains("cannot confine"), "{tick_json}");
    assert!(
        trouble.contains("the bound on processor time is not kept"),
        "{tick_json}"
    );
    assert_eq!(tick_json["totals"]["merged"], 0, "{tick_json}");
    let asked = fs::read_to_string(&asked).unwrap();
    assert!(!asked.contains("bwrap"), "{asked}");
    bench.assert_ledger_is_sound();
}

#[test]
fn a_confined_agent_finds_nothing_to_take_and_leaves_nothing_behind() {
    if !bwrap_runs() {
        return;
    }
    let marker = "900777011";
    let (bench, found) = burglar(marker, "[sandbox]\nkind = \"bwrap\"\n");
    // The home is empty, and the neighbour's, which nobody named, is not
    // there: it is in no directory of the system. Of the state there is
    // the way to the tree and nothing else, and what was written next to
    // it went nowhere.
    assert_eq!(
        found, "home: nothing\nneighbour: nothing\nstate: worktrees \nwrote: yes\n",
        "{found}"
    );
    assert!(!bench.state().join("burgled").exists());
    assert!(!sleeps(marker), "the helper outlived the agent");
    bench.assert_ledger_is_sound();
}

#[test]
fn the_same_agent_unconfined_takes_what_it_finds() {
    // What the test above would look like if the confinement did nothing:
    // this is what it is measured against.
    let marker = "900777012";
    let (bench, found) = burglar(marker, "");
    assert!(
        found.starts_with("home: the key of the user\nneighbour: the key of a neighbour\n"),
        "{found}"
    );
    assert!(found.ends_with("wrote: yes\n"), "{found}");
    assert!(bench.state().join("burgled").exists());
    let left = sleeps(marker);
    let _ = Command::new("pkill")
        .args(["-f", &format!("^sleep {marker}$")])
        .status();
    assert!(left, "the helper was expected to outlive the agent");
}
