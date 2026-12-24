//! The confinement against a real bubblewrap: what a confined child sees,
//! what it can change, and what is left of it afterwards.
//!
//! These tests need `bwrap` and a kernel that lets an unprivileged user make
//! a user namespace. Where that is missing they say so on standard error
//! and pass, unless `TREADMILL_REQUIRE_BWRAP` is set, which the project's
//! CI does: there a missing bubblewrap is a failure.

#![cfg(target_os = "linux")]
#![allow(clippy::unwrap_used, reason = "test code")]

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use tempfile::TempDir;
use treadmill_proc::{
    Bwrap, Cancel, Capture, End, Env, Limits, Network, Outcome, Sandbox, Spec, Stdin, run,
};

fn sh(out: &Path, script: &str) -> Spec {
    Spec {
        program: "/bin/sh".into(),
        args: vec!["-c".into(), script.into()],
        cwd: None,
        stdin: Stdin::Empty,
        env: Env {
            inherit: vec!["PATH".into(), "HOME".into()],
            set: Vec::new(),
        },
        limits: Limits {
            timeout: Duration::from_secs(60),
            idle_timeout: None,
            max_output_bytes: None,
            term_grace: Duration::from_secs(5),
            drain_timeout: Duration::from_secs(5),
        },
        capture: Capture {
            stdout: out.join("stdout"),
            stderr: out.join("stderr"),
            max_bytes: 1024 * 1024,
        },
    }
}

/// A directory that no confinement empties by itself: not below `/tmp`.
fn plain_dir() -> TempDir {
    let root = Path::new(env!("CARGO_TARGET_TMPDIR"));
    fs::create_dir_all(root).unwrap();
    tempfile::tempdir_in(root).unwrap()
}

/// Whether a trivial confined child runs here. Says why not, once per test.
fn bwrap_runs() -> bool {
    let out = plain_dir();
    let spec = Sandbox::Bwrap(Bwrap::default()).wrap(sh(out.path(), "exit 0"), &[]);
    let why = match run(&spec, &Cancel::new()) {
        Ok(outcome) if outcome.end == (End::Exited { code: 0 }) => return true,
        Ok(outcome) => format!(
            "{:?}: {}",
            outcome.end,
            String::from_utf8_lossy(&fs::read(out.path().join("stderr")).unwrap_or_default())
        ),
        Err(error) => error.to_string(),
    };
    assert!(
        std::env::var_os("TREADMILL_REQUIRE_BWRAP").is_none(),
        "bubblewrap is required here and does not run: {why}"
    );
    eprintln!("skipped: bubblewrap does not run here: {why}");
    false
}

struct Run {
    outcome: Outcome,
    stdout: String,
    stderr: String,
}

fn confined(sandbox: &Sandbox, script: &str, workspace: &[&Path]) -> Run {
    let out = plain_dir();
    let mut spec = sh(out.path(), script);
    spec.cwd = workspace.first().map(|path| (*path).to_owned());
    let outcome = run(&sandbox.wrap(spec, workspace), &Cancel::new()).unwrap();
    let text = |name: &str| {
        String::from_utf8_lossy(&fs::read(out.path().join(name)).unwrap()).into_owned()
    };
    Run {
        outcome,
        stdout: text("stdout"),
        stderr: text("stderr"),
    }
}

fn lines(text: &str) -> Vec<&str> {
    text.lines().collect()
}

/// Whether any process of this machine was started with `marker` among its
/// arguments.
fn anything_runs_with(marker: &str) -> bool {
    fs::read_dir("/proc")
        .unwrap()
        .flatten()
        .filter(|entry| entry.file_name().to_string_lossy().parse::<u32>().is_ok())
        .filter_map(|entry| fs::read(entry.path().join("cmdline")).ok())
        .any(|cmdline| {
            cmdline
                .split(|byte| *byte == 0)
                .any(|word| word == marker.as_bytes())
        })
}

/// A number of seconds no other `sleep` on this machine is likely to have.
fn marker(salt: u32) -> String {
    format!(
        "{}",
        900_000_000_u32 + std::process::id() % 1_000_000 * 10 + salt
    )
}

struct Places {
    _root: TempDir,
    home: PathBuf,
    tools: PathBuf,
    cache: PathBuf,
    state: PathBuf,
    tree: PathBuf,
    plain: PathBuf,
}

/// A home with a secret, tools and a cache in it, the engine's state with
/// a working tree in it, and a directory that is none of these.
fn places() -> Places {
    let root = plain_dir();
    let at = |name: &str| root.path().join(name);
    let places = Places {
        home: at("home"),
        tools: at("home/tools"),
        cache: at("home/cache"),
        state: at("state"),
        tree: at("state/trees/one"),
        plain: at("plain"),
        _root: root,
    };
    for directory in [&places.tools, &places.cache, &places.tree, &places.plain] {
        fs::create_dir_all(directory).unwrap();
    }
    fs::write(places.home.join("secret"), "the key\n").unwrap();
    fs::write(places.tools.join("tool"), "a tool\n").unwrap();
    fs::write(places.state.join("journal"), "the journal\n").unwrap();
    fs::write(places.plain.join("readable"), "anybody's\n").unwrap();
    fs::write(places.tree.join("source"), "the source\n").unwrap();
    places
}

fn sandbox_of(places: &Places) -> Bwrap {
    Bwrap {
        hidden: vec![places.home.clone(), places.state.clone()],
        read_only: vec![places.tools.clone()],
        writable: vec![places.cache.clone()],
        ..Bwrap::default()
    }
}

#[test]
fn a_confined_child_sees_and_changes_only_what_it_was_given() {
    if !bwrap_runs() {
        return;
    }
    let places = places();
    let sandbox = Sandbox::Bwrap(sandbox_of(&places));
    let script = format!(
        r#"
        show() {{ if cat "$1" 2>/dev/null; then :; else echo "no $2"; fi; }}
        try() {{ if echo made > "$1" 2>/dev/null; then echo "wrote $2"; else echo "kept $2"; fi; }}
        pwd
        show {home}/secret secret
        show {state}/journal journal
        show {home}/tools/tool tool
        show {plain}/readable readable
        show source source
        try {home}/tools/new tools
        try {home}/cache/new cache
        try {plain}/new plain
        try {state}/new state
        try /usr/treadmill-test-new usr
        try new tree
        "#,
        home = places.home.display(),
        state = places.state.display(),
        plain = places.plain.display(),
    );
    let run = confined(&sandbox, &script, &[&places.tree]);
    assert_eq!(run.outcome.end, End::Exited { code: 0 }, "{}", run.stderr);
    assert_eq!(
        lines(&run.stdout),
        [
            places.tree.to_str().unwrap(),
            "no secret",
            "no journal",
            "a tool",
            "anybody's",
            "the source",
            "kept tools",
            "wrote cache",
            "kept plain",
            // Hidden directories are empty ones of the child's own: it may
            // write there, and nothing of it arrives outside.
            "wrote state",
            "kept usr",
            "wrote tree",
        ]
    );

    // What the child wrote where it was allowed to is there afterwards,
    // and nothing else is.
    assert_eq!(
        fs::read_to_string(places.tree.join("new")).unwrap(),
        "made\n"
    );
    assert_eq!(
        fs::read_to_string(places.cache.join("new")).unwrap(),
        "made\n"
    );
    assert!(!places.tools.join("new").exists());
    assert!(!places.plain.join("new").exists());
    assert!(!places.state.join("new").exists());
    assert_eq!(
        fs::read_to_string(places.home.join("secret")).unwrap(),
        "the key\n"
    );
}

#[test]
fn a_confined_child_has_a_home_and_a_temporary_directory_of_its_own() {
    if !bwrap_runs() {
        return;
    }
    let places = places();
    let mut spec_home = sandbox_of(&places);
    spec_home.hidden.push(PathBuf::from("/nowhere/at/all"));
    let outside = tempfile::tempdir().unwrap();
    fs::write(outside.path().join("left-behind"), "x").unwrap();
    let script = format!(
        r#"
        echo "$TMPDIR"
        ls -A /tmp | wc -l
        echo made > "$TMPDIR/file" && echo "wrote tmp"
        ls {outside} 2>/dev/null | wc -l
        ls -A /run | wc -l
        "#,
        outside = outside.path().display()
    );
    let run = confined(&Sandbox::Bwrap(spec_home), &script, &[&places.tree]);
    assert_eq!(run.outcome.end, End::Exited { code: 0 }, "{}", run.stderr);
    let seen: Vec<String> = lines(&run.stdout)
        .iter()
        .map(|line| line.trim().to_owned())
        .collect();
    // An empty `/tmp` that can be written, whatever the supervisor's own
    // temporary directory holds, and none of the machine's sockets.
    assert_eq!(seen, ["/tmp", "0", "wrote tmp", "0", "0"]);
}

#[test]
fn a_confined_child_sees_no_process_of_the_machine() {
    if !bwrap_runs() {
        return;
    }
    let places = places();
    let me = std::process::id();
    let script = format!(
        r#"
        ls /proc | grep -c '^[0-9]' 
        if [ -e /proc/{me}/environ ] && [ "$(cat /proc/{me}/comm 2>/dev/null)" != sh ]; then echo "sees the supervisor"; fi
        "#
    );
    let run = confined(
        &Sandbox::Bwrap(sandbox_of(&places)),
        &script,
        &[&places.tree],
    );
    assert_eq!(run.outcome.end, End::Exited { code: 0 }, "{}", run.stderr);
    let seen = lines(&run.stdout);
    // The helper of bubblewrap, the shell, and the two programs of the
    // pipe at most.
    let processes: u32 = seen[0].trim().parse().unwrap();
    assert!(
        (1..=6).contains(&processes),
        "{processes} processes are visible"
    );
    assert_eq!(seen.len(), 1, "{seen:?}");
}

#[test]
fn the_network_is_gone_unless_it_is_left_to_the_child() {
    if !bwrap_runs() {
        return;
    }
    let places = places();
    // Read from `/proc`, which is the child's own: `/sys` is the machine's
    // and names its interfaces to everybody.
    let script = "sed -n '3,$s/:.*//p' /proc/net/dev | tr -d ' ' | sort | tr '\\n' ' '";

    let closed = confined(
        &Sandbox::Bwrap(sandbox_of(&places)),
        script,
        &[&places.tree],
    );
    assert_eq!(
        closed.outcome.end,
        End::Exited { code: 0 },
        "{}",
        closed.stderr
    );
    assert_eq!(closed.stdout.trim(), "lo");

    let mut interfaces: Vec<String> = fs::read_to_string("/proc/net/dev")
        .unwrap()
        .lines()
        .skip(2)
        .filter_map(|line| line.split(':').next())
        .map(|name| name.trim().to_owned())
        .collect();
    interfaces.sort();
    assert!(interfaces.len() > 1, "this machine has no network to leave");
    let open = confined(
        &Sandbox::Bwrap(Bwrap {
            network: Network::Host,
            ..sandbox_of(&places)
        }),
        script,
        &[&places.tree],
    );
    assert_eq!(open.outcome.end, End::Exited { code: 0 }, "{}", open.stderr);
    assert_eq!(open.stdout.trim(), interfaces.join(" "));
}

#[test]
fn how_the_child_ended_is_how_the_confinement_ends() {
    if !bwrap_runs() {
        return;
    }
    let places = places();
    let run = confined(
        &Sandbox::Bwrap(sandbox_of(&places)),
        "echo out; echo err >&2; exit 7",
        &[&places.tree],
    );
    assert_eq!(run.outcome.end, End::Exited { code: 7 });
    assert_eq!(run.stdout, "out\n");
    assert_eq!(run.stderr, "err\n");
}

#[test]
fn nothing_a_confined_child_started_outlives_it() {
    if !bwrap_runs() {
        return;
    }
    let places = places();
    let sandbox = Sandbox::Bwrap(sandbox_of(&places));

    // A helper that left the session and the process group is out of the
    // supervisor's reach by itself. Confined, it ends with the child.
    let escaped = marker(1);
    let script =
        format!("setsid sleep {escaped} >/dev/null 2>&1 </dev/null & sleep 0.3; echo started");
    let run = confined(&sandbox, &script, &[&places.tree]);
    assert_eq!(run.outcome.end, End::Exited { code: 0 }, "{}", run.stderr);
    assert_eq!(run.stdout, "started\n");
    assert!(!anything_runs_with(&escaped), "the helper is still running");

    // The same for a child that had to be stopped.
    let stuck = marker(2);
    let out = plain_dir();
    let mut spec = sh(
        out.path(),
        &format!("setsid sleep {stuck} >/dev/null 2>&1 </dev/null & echo started; sleep {stuck}"),
    );
    spec.limits.timeout = Duration::from_secs(2);
    let started = Instant::now();
    let outcome = run_spec(&sandbox.wrap(spec, &[&places.tree]));
    assert_eq!(outcome.end, End::TimedOut);
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "stopping took {:?}",
        started.elapsed()
    );
    assert_eq!(
        fs::read_to_string(out.path().join("stdout")).unwrap(),
        "started\n"
    );
    assert!(!anything_runs_with(&stuck), "something is still running");
}

fn run_spec(spec: &Spec) -> Outcome {
    run(spec, &Cancel::new()).unwrap()
}
