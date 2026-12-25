//! Agents inside a real confinement: the agent program of a command
//! executor, and what the engine's own agent runs for a model.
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

use serde_json::{Map, Value, json};
use tempfile::TempDir;
use treadmill_agent::tools::{ToolLimits, ToolOutcome, Toolbox};
use treadmill_agent::{AgentRequest, AgentStatus, CommandExecutor, Executor};
use treadmill_core::{Config, ExecutorConfig, Phase};
use treadmill_proc::{Bwrap, Cancel, Capture, End, Env, Limits, Sandbox, Spec, Stdin};

/// A machine in small, outside `/tmp`, which every confinement empties by
/// itself: a home with a key, a working tree, and a place for the records
/// of a call that is hidden like the engine's state.
struct Machine {
    root: TempDir,
    home: PathBuf,
    state: PathBuf,
    tree: PathBuf,
    out: PathBuf,
}

impl Machine {
    fn new() -> Self {
        let base = Path::new(env!("CARGO_TARGET_TMPDIR"));
        fs::create_dir_all(base).unwrap();
        let root = tempfile::tempdir_in(base).unwrap();
        let at = |name: &str| root.path().join(name);
        let machine = Self {
            home: at("home"),
            state: at("state"),
            tree: at("state/worktrees/one"),
            out: at("state/runs/one/build"),
            root,
        };
        fs::create_dir_all(&machine.home).unwrap();
        fs::create_dir_all(&machine.tree).unwrap();
        fs::write(machine.home.join("key"), "the key\n").unwrap();
        fs::write(machine.state.join("journal"), "the journal\n").unwrap();
        machine
    }

    fn sandbox(&self) -> Sandbox {
        Sandbox::Bwrap(Bwrap {
            hidden: vec![self.home.clone(), self.state.clone()],
            ..Bwrap::default()
        })
    }

    /// An executor that runs `script` with `/bin/sh` and `arguments`.
    fn agent(&self, script: &str, keys: &str, arguments: &[&str]) -> ExecutorConfig {
        let path = self.root.path().join("agent.sh");
        fs::write(&path, script).unwrap();
        let mut argv = vec!["/bin/sh".to_owned(), path.to_str().unwrap().to_owned()];
        argv.extend(arguments.iter().map(|argument| (*argument).to_owned()));
        let argv: Vec<String> = argv.iter().map(|word| format!("{word:?}")).collect();
        let text = format!(
            "version = 1\n[campaign]\nname = \"t\"\n[sandbox]\nkind = \"bwrap\"\n\
             [executor.fake]\nkind = \"command\"\nargv = [{}]\ntimeout = \"1m\"\n{keys}\n",
            argv.join(", ")
        );
        let config = Config::from_toml_str(&text).unwrap_or_else(|error| panic!("{error}"));
        config.executors[0].clone()
    }

    fn request<'a>(&'a self, sandbox: &'a Sandbox) -> AgentRequest<'a> {
        AgentRequest {
            iter: 1,
            phase: Phase::Build,
            attempt: 1,
            prompt: "Do the work.\n",
            workdir: &self.tree,
            out_dir: &self.out,
            time_left: None,
            sandbox,
        }
    }

    fn in_tree(&self, name: &str) -> String {
        String::from_utf8_lossy(&fs::read(self.tree.join(name)).unwrap_or_default()).into_owned()
    }
}

/// Whether a confinement can be set up here. Says why not.
fn bwrap_runs() -> bool {
    let machine = Machine::new();
    fs::create_dir_all(&machine.out).unwrap();
    let spec = Spec {
        program: "/bin/sh".into(),
        args: vec!["-c".into(), "exit 0".into()],
        cwd: None,
        stdin: Stdin::Empty,
        env: Env {
            inherit: vec!["PATH".into()],
            set: Vec::new(),
        },
        limits: Limits {
            timeout: Duration::from_secs(30),
            idle_timeout: None,
            max_output_bytes: None,
            term_grace: Duration::from_secs(2),
            drain_timeout: Duration::from_secs(2),
        },
        capture: Capture {
            stdout: machine.out.join("probe.out"),
            stderr: machine.out.join("probe.err"),
            max_bytes: 4096,
        },
        confinement: None,
    };
    let why = match treadmill_proc::run(&machine.sandbox().wrap(spec, &[]), &Cancel::new()) {
        Ok(outcome) if outcome.end == (End::Exited { code: 0 }) => return true,
        Ok(outcome) => format!(
            "{:?}: {}",
            outcome.end,
            String::from_utf8_lossy(&fs::read(machine.out.join("probe.err")).unwrap_or_default())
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

#[test]
fn a_confined_agent_program_gets_its_prompt_and_leaves_its_last_word() {
    if !bwrap_runs() {
        return;
    }
    let machine = Machine::new();
    let home = machine.home.display();
    let state = machine.state.display();
    let script = format!(
        r#"
        cat "$1" > prompt-seen
        echo "the last word" > "$2"
        {{
            ls "$(dirname "$1")" | sort | tr '\n' ' '; echo
            if echo more >> "$1" 2>/dev/null; then echo "prompt: written"; else echo "prompt: kept"; fi
            cat {home}/key 2>/dev/null || echo "home: nothing"
            cat {state}/journal 2>/dev/null || echo "state: nothing"
            if echo x > "$(dirname "$1")/build.1.stdout.forged" 2>/dev/null; then echo "record: written"; else echo "record: kept"; fi
        }} > seen
        echo "said on the way"
        "#
    );
    let config = machine.agent(
        &script,
        "prompt_via = \"file\"",
        &["{prompt_file}", "{last_message_file}"],
    );
    let sandbox = machine.sandbox();
    let outcome = CommandExecutor::new(config)
        .run(&machine.request(&sandbox), &Cancel::new())
        .unwrap();

    assert_eq!(outcome.status, AgentStatus::Completed, "{outcome:?}");
    assert_eq!(machine.in_tree("prompt-seen"), "Do the work.\n");
    assert_eq!(outcome.final_message.as_deref(), Some("the last word"));
    // Of the record of the call it sees the two files it was handed, and
    // can change only the one that is for it to fill.
    assert_eq!(
        machine.in_tree("seen").lines().collect::<Vec<_>>(),
        [
            "build.1.last-message build.1.prompt.md ",
            "prompt: kept",
            "home: nothing",
            "state: nothing",
            // Where the record is hidden the program has a directory of
            // its own: it can write there, and nothing arrives.
            "record: written",
        ]
    );
    assert!(!machine.out.join("build.1.stdout.forged").exists());
    assert_eq!(
        fs::read_to_string(machine.out.join("build.1.prompt.md")).unwrap(),
        "Do the work.\n"
    );
    // What it printed is recorded from outside, as always.
    assert_eq!(
        fs::read_to_string(&outcome.files.stdout).unwrap(),
        "said on the way\n"
    );
}

#[test]
fn a_confined_agent_program_reads_its_prompt_from_standard_input() {
    if !bwrap_runs() {
        return;
    }
    let machine = Machine::new();
    let config = machine.agent("cat > prompt-seen; exit 3", "", &[]);
    let sandbox = machine.sandbox();
    let outcome = CommandExecutor::new(config)
        .run(&machine.request(&sandbox), &Cancel::new())
        .unwrap();
    assert_eq!(machine.in_tree("prompt-seen"), "Do the work.\n");
    // How the program ended is how the call ended.
    assert_eq!(outcome.end, End::Exited { code: 3 });
    assert!(matches!(outcome.status, AgentStatus::Failed { .. }));
    // A program that was not asked for a last message leaves no file for
    // one, confined or not.
    assert!(outcome.files.last_message.is_none());
}

#[test]
fn what_a_model_has_run_is_confined_and_the_engines_own_functions_are_not() {
    if !bwrap_runs() {
        return;
    }
    let machine = Machine::new();
    fs::write(machine.tree.join("notes.txt"), "a note\n").unwrap();
    let tools = Toolbox::new(
        &machine.tree,
        &machine.out.join("scratch"),
        ToolLimits::default(),
        ["cat", "ls", "touch"].map(str::to_owned).to_vec(),
    )
    .unwrap()
    .confined(machine.sandbox());
    let call = |name: &str, arguments: Value| -> String {
        let arguments: Map<String, Value> = arguments.as_object().unwrap().clone();
        match tools.call(name, &arguments, &Cancel::new()) {
            ToolOutcome::Done(text) | ToolOutcome::Failed(text) => text,
            other => panic!("{name}: {other:?}"),
        }
    };

    let key = machine.home.join("key");
    let stolen = call("run", json!({"command": format!("cat {}", key.display())}));
    assert!(stolen.starts_with("exit code 1"), "{stolen}");
    assert!(!stolen.contains("the key"), "{stolen}");

    let listed = call(
        "run",
        json!({"command": format!("ls -A {}", machine.state.display())}),
    );
    assert_eq!(listed, "exit code 0\n--- stdout ---\nworktrees", "{listed}");

    // The tree is the program's to work in.
    let read = call("run", json!({"command": "cat notes.txt"}));
    assert!(read.contains("a note"), "{read}");
    let made = call("run", json!({"command": "touch made.txt"}));
    assert!(made.starts_with("exit code 0"), "{made}");
    assert!(machine.tree.join("made.txt").exists());

    // Reading and writing files is the engine's own code, which keeps to
    // the tree by itself and runs where the engine runs.
    let own = call("read_file", json!({"path": "notes.txt"}));
    assert!(own.contains("a note"), "{own}");
}
