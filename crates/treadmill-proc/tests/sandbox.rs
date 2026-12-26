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
    Bounds, Bwrap, Cancel, Capture, End, Env, Limits, Network, Outcome, Sandbox, Spec, Stdin, run,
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
        confinement: None,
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
fn a_confined_child_cannot_change_which_repository_its_tree_belongs_to() {
    if !bwrap_runs() {
        return;
    }
    let places = places();
    let sandbox = Sandbox::Bwrap(sandbox_of(&places));
    let link = places.tree.join(".git");
    fs::write(&link, "gitdir: /the/repository\n").unwrap();
    let script = r#"
        try() { if "$@" 2>/dev/null; then echo "did $1"; else echo "failed $1"; fi; }
        cat .git
        try sh -c 'echo "gitdir: elsewhere" >.git'
        try rm -f .git
        try mv .git moved
        echo "gitdir: elsewhere" >other
        try mv -f other .git
        try ln -sf other .git
    "#;
    let run = confined(&sandbox, script, &[&places.tree]);
    assert_eq!(
        lines(&run.stdout),
        [
            "gitdir: /the/repository",
            "failed sh",
            "failed rm",
            "failed mv",
            "failed mv",
            "failed ln",
        ],
        "{}",
        run.stderr
    );
    assert_eq!(
        fs::read_to_string(&link).unwrap(),
        "gitdir: /the/repository\n"
    );

    // A repository of its own is the child's to use, as before.
    fs::remove_file(&link).unwrap();
    fs::create_dir(&link).unwrap();
    let run = confined(&sandbox, "echo x >.git/index", &[&places.tree]);
    assert_eq!(run.outcome.end, End::Exited { code: 0 }, "{}", run.stderr);
    assert!(link.join("index").is_file());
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

/// What a child leaves running can change what the child wrote until the
/// kernel has killed it. Whoever reads the working tree after the run must
/// not race with it: a file that was looked at could be a link to
/// somewhere else by the time it is opened.
#[test]
fn nothing_changes_the_working_tree_once_the_run_is_over() {
    if !bwrap_runs() {
        return;
    }
    let places = places();
    let sandbox = Sandbox::Bwrap(sandbox_of(&places));
    let counters = places.tree.join("counters");
    fs::create_dir(&counters).unwrap();
    // Enough of them that the kernel takes its time.
    let script = "for i in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21 22 23 24; do \
                  (while :; do echo x >> counters/$i; done) >/dev/null 2>&1 </dev/null & \
                  done; sleep 0.05";
    let written = || -> u64 {
        fs::read_dir(&counters)
            .unwrap()
            .map(|entry| entry.unwrap().metadata().unwrap().len())
            .sum()
    };
    let mut late = 0;
    for _ in 0..20 {
        let run = confined(&sandbox, script, &[&places.tree]);
        assert_eq!(run.outcome.end, End::Exited { code: 0 }, "{}", run.stderr);
        let at_the_end = written();
        std::thread::sleep(Duration::from_millis(20));
        late += u32::from(written() != at_the_end);
    }
    assert_eq!(
        late, 0,
        "of 20 runs were not over when they were said to be"
    );
}

#[test]
fn the_child_does_not_see_the_way_the_confinement_is_watched() {
    if !bwrap_runs() {
        return;
    }
    let places = places();
    let run = confined(
        &Sandbox::Bwrap(sandbox_of(&places)),
        "for fd in /proc/self/fd/*; do echo \"${fd##*/}\"; done | sort -n | tr '\\n' ' '; \
         test -e /proc/self/fd/9 && echo nine; true",
        &[&places.tree],
    );
    assert!(!run.stdout.contains('9'), "{}", run.stdout);
}

fn run_spec(spec: &Spec) -> Outcome {
    run(spec, &Cancel::new()).unwrap()
}

// ---------------------------------------------------------------------------
// Bounds. The first test needs only bubblewrap: a program of the test's own
// stands in for the one that asks for a control group. The others need the
// service manager of the user and say so where it is missing, unless
// `TREADMILL_REQUIRE_SCOPE` is set, which the project's CI does.
// ---------------------------------------------------------------------------

fn bounded(bounds: Bounds) -> Sandbox {
    Sandbox::Bwrap(Bwrap {
        bounds,
        ..Bwrap::default()
    })
}

#[test]
fn a_bounded_child_is_started_through_the_program_that_asks_for_its_group() {
    use std::os::unix::fs::PermissionsExt;

    if !bwrap_runs() {
        return;
    }
    let bench = plain_dir();
    let tree = bench.path().join("tree");
    fs::create_dir(&tree).unwrap();
    let asked = bench.path().join("asked");
    // Says what it was asked and where it was told the session is, then
    // becomes what follows the first `--`, as the real one does.
    let stand_in = bench.path().join("stand-in");
    fs::write(
        &stand_in,
        format!(
            "#!/bin/sh\n\
             {{ echo \"session ${{XDG_RUNTIME_DIR:-untold}}\"; \
             for word in \"$@\"; do [ \"$word\" = -- ] && break; echo \"$word\"; done; }} > {}\n\
             while [ \"$1\" != -- ]; do shift; done\nshift\nexec \"$@\"\n",
            asked.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&stand_in, fs::Permissions::from_mode(0o755)).unwrap();

    let sandbox = bounded(Bounds {
        program: stand_in.into(),
        tasks_max: Some(99),
        ..Bounds::default()
    });
    let out = plain_dir();
    let mut spec = sh(
        out.path(),
        "echo \"inside ${XDG_RUNTIME_DIR:-untold} ${DBUS_SESSION_BUS_ADDRESS:-untold}\"; \
         echo kept > kept.txt; exit 7",
    );
    spec.cwd = Some(tree.clone());
    spec.env
        .set
        .push(("XDG_RUNTIME_DIR".into(), "/the/session".into()));
    spec.env.set.push((
        "DBUS_SESSION_BUS_ADDRESS".into(),
        "unix:path=/the/session/bus".into(),
    ));
    let outcome = run_spec(&sandbox.wrap(spec, &[&tree]));

    // The one that asks knew the session and was asked for the bound.
    let asked = fs::read_to_string(&asked).unwrap();
    assert_eq!(
        lines(&asked),
        [
            "session /the/session",
            "--user",
            "--scope",
            "--quiet",
            "--collect",
            "--property",
            "TasksMax=99",
        ]
    );
    // The child ran confined, was not told the session, and its end is the
    // end of the run.
    assert_eq!(outcome.end, End::Exited { code: 7 });
    let stdout = fs::read_to_string(out.path().join("stdout")).unwrap();
    assert_eq!(stdout, "inside untold untold\n");
    assert_eq!(fs::read_to_string(tree.join("kept.txt")).unwrap(), "kept\n");
}

/// Whether a confined child runs here in a control group that holds
/// `bounds`. Says why not, once per test. Asks as the engine does before it
/// runs anything: a machine may give the group and not the bound, as where
/// the service manager of a user is not handed the `cpu` controller.
fn scope_holds(bounds: &Bounds) -> bool {
    if !bwrap_runs() {
        return false;
    }
    let out = plain_dir();
    let read = |name: &str| {
        String::from_utf8_lossy(&fs::read(out.path().join(name)).unwrap_or_default()).into_owned()
    };
    let probe = bounds.probe(sh(out.path(), "exit 0"));
    let why = match run(&probe, &Cancel::new()) {
        Ok(outcome) if outcome.end == (End::Exited { code: 0 }) => {
            match bounds.kept(&read("stdout")) {
                Ok(()) => return true,
                Err(why) => why,
            }
        }
        Ok(outcome) => format!("{:?}: {}", outcome.end, read("stderr")),
        Err(error) => error.to_string(),
    };
    assert!(
        std::env::var_os("TREADMILL_REQUIRE_SCOPE").is_none(),
        "a control group of the user's service manager is required here and cannot be had: {why}"
    );
    eprintln!("skipped: no control group can be had here: {why}");
    false
}

#[test]
fn a_bounded_child_cannot_start_more_tasks_than_it_was_given() {
    if !scope_holds(&Bounds {
        tasks_max: Some(20),
        ..Bounds::default()
    }) {
        return;
    }
    let tree = plain_dir();
    let many = "n=0; while [ $n -lt 60 ]; do sleep 20 & started=\"$started $!\"; n=$((n+1)); \
                done; echo started; kill $started; wait; exit 0";
    let roomy = bounded(Bounds {
        tasks_max: Some(400),
        ..Bounds::default()
    });
    let run = confined(&roomy, many, &[tree.path()]);
    assert_eq!(run.outcome.end, End::Exited { code: 0 }, "{}", run.stderr);
    assert_eq!(run.stdout, "started\n");

    let tight = bounded(Bounds {
        tasks_max: Some(20),
        ..Bounds::default()
    });
    let started = Instant::now();
    let run = confined(&tight, many, &[tree.path()]);
    assert_ne!(run.outcome.end, End::Exited { code: 0 }, "{}", run.stdout);
    assert_ne!(run.stdout, "started\n");
    assert!(run.stderr.to_lowercase().contains("fork"), "{}", run.stderr);
    // A bash tries for fifteen seconds before it gives up on a fork.
    assert!(started.elapsed() < Duration::from_secs(60));
}

#[test]
fn a_bounded_child_is_ended_when_it_takes_more_memory_than_it_was_given() {
    if !scope_holds(&Bounds {
        memory_max: Some(48 << 20),
        ..Bounds::default()
    }) {
        return;
    }
    let tree = plain_dir();
    // `tail` has to keep the one line it is reading until the line ends,
    // and the line is all there is.
    let hungry = "head -c 300000000 /dev/zero | tail -n 1 | wc -c";
    let roomy = bounded(Bounds {
        memory_max: Some(2 << 30),
        ..Bounds::default()
    });
    let run = confined(&roomy, hungry, &[tree.path()]);
    assert_eq!(run.outcome.end, End::Exited { code: 0 }, "{}", run.stderr);
    assert_eq!(run.stdout.trim(), "300000000");

    let tight = bounded(Bounds {
        memory_max: Some(48 << 20),
        ..Bounds::default()
    });
    let run = confined(&tight, hungry, &[tree.path()]);
    assert_eq!(
        run.outcome.end,
        End::Signaled { signal: 9 },
        "{}",
        run.stderr
    );

    // Nor does it end well where the script does not look at how the
    // hungry one ended. Several times, for what this is about is a race.
    let careless = format!("{hungry} >/dev/null; echo went on; exit 0");
    for _ in 0..5 {
        let run = confined(&tight, &careless, &[tree.path()]);
        assert_eq!(
            run.outcome.end,
            End::Signaled { signal: 9 },
            "{}",
            run.stderr
        );
        assert_eq!(run.stdout, "");
    }
}

#[test]
fn a_bounded_child_gets_no_more_processor_time_than_it_was_given() {
    if !scope_holds(&Bounds {
        cpu_percent: Some(20),
        ..Bounds::default()
    }) {
        return;
    }
    let tree = plain_dir();
    // Spins for three seconds by the clock, then says how much processor
    // time that took: `times` prints minutes and seconds for the shell and
    // for what it started.
    let spin =
        "end=$(($(date +%s) + 3)); while [ \"$(date +%s)\" -lt \"$end\" ]; do :; done; times";
    let seconds = |text: &str| -> f64 {
        text.split_whitespace()
            .map(|span| {
                let (minutes, rest) = span.split_once('m').unwrap();
                let seconds = rest.trim_end_matches('s').replace(',', ".");
                minutes.parse::<f64>().unwrap() * 60.0 + seconds.parse::<f64>().unwrap()
            })
            .sum()
    };
    let tight = bounded(Bounds {
        cpu_percent: Some(20),
        ..Bounds::default()
    });
    let run = confined(&tight, spin, &[tree.path()]);
    assert_eq!(run.outcome.end, End::Exited { code: 0 }, "{}", run.stderr);
    let used = seconds(&run.stdout);
    // A fifth of a processor for three to four seconds.
    assert!(used < 1.5, "used {used} seconds: {}", run.stdout);
    assert!(used > 0.2, "used {used} seconds: {}", run.stdout);
}
