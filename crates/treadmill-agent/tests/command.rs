//! The command executor against stand-in agents: `/bin/sh` scripts that
//! behave, misbehave and report the way real agent programs do.
//!
//! No real agent is run here. What the shipped presets expect of Claude
//! Code and the Codex CLI is taken from their documentation, and the
//! stand-ins print output of that shape.

#![cfg(target_os = "linux")]
#![allow(clippy::unwrap_used, reason = "test code")]

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use tempfile::TempDir;
use treadmill_agent::{
    ATTEMPT_VARIABLE, AgentError, AgentOutcome, AgentRequest, AgentStatus, AgentUsage, Cancel,
    CommandExecutor, EXECUTOR_VARIABLE, End, Executor, ITERATION_VARIABLE,
    MAX_ARGUMENT_PROMPT_BYTES, MAX_FINAL_MESSAGE_BYTES, PHASE_VARIABLE, TRANSCRIPT_BYTES,
};
use treadmill_core::{ExecutorConfig, ExecutorSandbox, Phase, PromptVia, UsageParser};
use treadmill_proc::Sandbox;

/// Generous enough that a loaded test machine cannot trip it by accident.
const LONG: Duration = Duration::from_secs(60);
/// Short enough to keep the tests quick, long enough for a shell to start.
const SHORT: Duration = Duration::from_millis(300);

/// A working tree, a place for the records, and a place for scripts.
struct Bench {
    dir: TempDir,
    tree: PathBuf,
    out: PathBuf,
}

impl Bench {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let tree = dir.path().join("tree");
        fs::create_dir(&tree).unwrap();
        // Deeper than what exists: the executor makes the directory.
        let out = dir.path().join("state").join("agent");
        Self { dir, tree, out }
    }

    /// An executor that runs `script` with `/bin/sh` and the given
    /// arguments. The script is read by the shell, not executed as a file:
    /// a file that was just written cannot always be executed while other
    /// threads start processes.
    fn agent(&self, script: &str, arguments: &[&str]) -> ExecutorConfig {
        let path = self.dir.path().join("agent.sh");
        fs::write(&path, script).unwrap();
        let mut argv = vec!["/bin/sh".to_owned(), path.to_str().unwrap().to_owned()];
        argv.extend(arguments.iter().map(|argument| (*argument).to_owned()));
        ExecutorConfig {
            name: "fake".into(),
            preset: None,
            argv,
            prompt_via: PromptVia::Stdin,
            usage_parser: UsageParser::None,
            env_allow: Vec::new(),
            timeout: LONG,
            idle_timeout: None,
            max_output: 256 * 1024 * 1024,
            limit_patterns: Vec::new(),
            max_concurrent: None,
            sandbox: ExecutorSandbox::default(),
            api: None,
        }
    }

    fn request<'a>(&'a self, prompt: &'a str) -> AgentRequest<'a> {
        AgentRequest {
            iter: 7,
            phase: Phase::Build,
            attempt: 2,
            prompt,
            workdir: &self.tree,
            out_dir: &self.out,
            time_left: None,
            sandbox: &Sandbox::None,
        }
    }

    fn call(&self, config: ExecutorConfig, prompt: &str) -> AgentOutcome {
        executor(config)
            .run(&self.request(prompt), &Cancel::new())
            .unwrap()
    }

    fn refused(&self, config: ExecutorConfig, request: &AgentRequest<'_>) -> AgentError {
        executor(config).run(request, &Cancel::new()).unwrap_err()
    }

    fn in_tree(&self, name: &str) -> String {
        text(&self.tree.join(name))
    }
}

fn executor(config: ExecutorConfig) -> CommandExecutor {
    CommandExecutor::new(config).with_term_grace(Duration::from_secs(2))
}

fn text(path: &Path) -> String {
    String::from_utf8_lossy(&fs::read(path).unwrap()).into_owned()
}

fn mode(path: &Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

fn failed(reason: &str) -> AgentStatus {
    AgentStatus::Failed {
        reason: reason.to_owned(),
    }
}

const LIMITED: AgentStatus = AgentStatus::RateLimited { until: None };

// ---------------------------------------------------------------------------
// Handing over the prompt
// ---------------------------------------------------------------------------

const PROMPT: &str =
    "# Task\n\nAdd the \"missing\" test for `$HOME` \u{2014} 한글도.\n  Keep 'quotes'.\n";

#[test]
fn the_prompt_arrives_on_standard_input_and_the_work_happens_in_the_tree() {
    let bench = Bench::new();
    let config = bench.agent(
        "cat > got.txt\npwd -P > where.txt\necho working\necho careful >&2\n",
        &[],
    );
    let outcome = bench.call(config, PROMPT);

    assert_eq!(outcome.status, AgentStatus::Completed);
    assert_eq!(outcome.end, End::Exited { code: 0 });
    assert_eq!(bench.in_tree("got.txt"), PROMPT);
    assert_eq!(
        bench.in_tree("where.txt").trim_end(),
        bench.tree.canonicalize().unwrap().to_str().unwrap()
    );

    // The record: named after the phase and the attempt, outside the tree,
    // for the owner's eyes only.
    let files = &outcome.files;
    assert_eq!(files.prompt, bench.out.join("build.2.prompt.md"));
    assert_eq!(files.stdout, bench.out.join("build.2.stdout"));
    assert_eq!(files.stderr, bench.out.join("build.2.stderr"));
    assert_eq!(files.last_message, None);
    assert_eq!(text(&files.prompt), PROMPT);
    assert_eq!(text(&files.stdout), "working\n");
    assert_eq!(text(&files.stderr), "careful\n");
    assert_eq!(mode(&bench.out), 0o700);
    for file in [&files.prompt, &files.stdout, &files.stderr] {
        assert_eq!(mode(file), 0o600, "{}", file.display());
    }
    let mut left: Vec<_> = fs::read_dir(&bench.tree)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    left.sort();
    assert_eq!(left, ["got.txt", "where.txt"]);

    assert_eq!(outcome.output_bytes, 16);
    assert_eq!(outcome.usage, AgentUsage::default());
    assert_eq!(outcome.final_message, None);
    assert!(!outcome.leftover);
    assert!(outcome.duration > Duration::ZERO && outcome.duration < LONG);
}

#[test]
fn the_prompt_can_be_the_last_argument() {
    let bench = Bench::new();
    let mut config = bench.agent(
        "printf %s \"$2\" > got.txt\necho \"$#:$1\" > shape.txt\ncat > stdin.txt\n",
        &["--model=small"],
    );
    config.prompt_via = PromptVia::Arg;
    let outcome = bench.call(config, PROMPT);
    assert_eq!(outcome.status, AgentStatus::Completed);
    // One argument, byte for byte: nothing in it is expanded or split.
    assert_eq!(bench.in_tree("got.txt"), PROMPT);
    assert_eq!(bench.in_tree("shape.txt"), "2:--model=small\n");
    // And standard input is empty, so a program that reads it does not wait.
    assert_eq!(bench.in_tree("stdin.txt"), "");
    // The prompt is on record all the same.
    assert_eq!(text(&outcome.files.prompt), PROMPT);
}

#[test]
fn the_prompt_can_be_a_file_named_in_the_command_line_or_added_to_it() {
    let bench = Bench::new();
    let mut config = bench.agent(
        "cp \"${2#--prompt=}\" got.txt\necho \"$#:$1\" > shape.txt\ncat > stdin.txt\n",
        &["run", "--prompt={prompt_file}"],
    );
    config.prompt_via = PromptVia::File;
    let outcome = bench.call(config, PROMPT);
    assert_eq!(outcome.status, AgentStatus::Completed);
    assert_eq!(bench.in_tree("got.txt"), PROMPT);
    assert_eq!(bench.in_tree("shape.txt"), "2:run\n");
    assert_eq!(bench.in_tree("stdin.txt"), "");

    // Without a placeholder the file is the last argument.
    let bench = Bench::new();
    let mut config = bench.agent("cp \"$2\" got.txt\necho \"$#\" > shape.txt\n", &["run"]);
    config.prompt_via = PromptVia::File;
    let outcome = bench.call(config, PROMPT);
    assert_eq!(outcome.status, AgentStatus::Completed);
    assert_eq!(bench.in_tree("got.txt"), PROMPT);
    assert_eq!(bench.in_tree("shape.txt"), "2\n");
}

#[test]
fn a_prompt_as_long_as_an_argument_may_be_is_passed_and_a_longer_one_is_refused() {
    let bench = Bench::new();
    let mut config = bench.agent("printf %s \"$1\" | wc -c > length.txt\n", &[]);
    config.prompt_via = PromptVia::Arg;

    let longest = "x".repeat(MAX_ARGUMENT_PROMPT_BYTES);
    let outcome = bench.call(config.clone(), &longest);
    assert_eq!(outcome.status, AgentStatus::Completed);
    assert_eq!(
        bench.in_tree("length.txt").trim(),
        MAX_ARGUMENT_PROMPT_BYTES.to_string()
    );

    fs::remove_file(bench.tree.join("length.txt")).unwrap();
    let too_long = "x".repeat(MAX_ARGUMENT_PROMPT_BYTES + 1);
    let error = bench.refused(config.clone(), &bench.request(&too_long));
    assert!(
        matches!(
            error,
            AgentError::PromptTooLong { len, max }
                if len == MAX_ARGUMENT_PROMPT_BYTES + 1 && max == MAX_ARGUMENT_PROMPT_BYTES
        ),
        "{error:?}"
    );
    assert!(error.to_string().contains("prompt_via = \"stdin\""));
    assert!(!bench.tree.join("length.txt").exists());

    // The same prompt is no trouble on standard input.
    config.prompt_via = PromptVia::Stdin;
    let mut config = bench.agent("wc -c > length.txt\n", &[]);
    config.prompt_via = PromptVia::Stdin;
    let outcome = bench.call(config, &too_long);
    assert_eq!(outcome.status, AgentStatus::Completed);
    assert_eq!(
        bench.in_tree("length.txt").trim(),
        (MAX_ARGUMENT_PROMPT_BYTES + 1).to_string()
    );
}

#[test]
fn a_prompt_that_an_argument_cannot_carry_safely_is_refused() {
    let bench = Bench::new();
    let mut config = bench.agent("touch ran\nprintf %s \"$2\" > got.txt\n", &[]);
    config.prompt_via = PromptVia::Arg;

    let error = bench.refused(config.clone(), &bench.request("before\0after"));
    assert!(error.to_string().contains("NUL"), "{error}");

    // As an argument this would switch a real agent's safety off.
    let hostile = "--dangerously-skip-permissions\nDo the task.";
    let error = bench.refused(config.clone(), &bench.request(hostile));
    assert!(matches!(error, AgentError::InvalidRequest(_)), "{error:?}");
    assert!(
        error.to_string().contains("starts with a hyphen"),
        "{error}"
    );
    assert!(!bench.tree.join("ran").exists());

    // After `--` it is text, for a program that knows the sign.
    config.argv.push("--".into());
    let outcome = bench.call(config, hostile);
    assert_eq!(outcome.status, AgentStatus::Completed);
    assert_eq!(bench.in_tree("got.txt"), hostile);
}

#[test]
fn the_record_is_private_even_in_a_directory_that_is_not() {
    let bench = Bench::new();
    fs::create_dir_all(&bench.out).unwrap();
    fs::set_permissions(&bench.out, fs::Permissions::from_mode(0o755)).unwrap();
    let outcome = bench.call(
        bench.agent(
            "echo a secret the agent printed
",
            &["{last_message_file}"],
        ),
        "work",
    );
    let files = &outcome.files;
    for file in [&files.prompt, &files.stdout, &files.stderr] {
        assert_eq!(mode(file), 0o600, "{}", file.display());
    }
    assert_eq!(text(&files.stdout), "a secret the agent printed\n");
}

// ---------------------------------------------------------------------------
// Calls that cannot be made
// ---------------------------------------------------------------------------

#[test]
fn a_request_that_makes_no_sense_is_refused_before_anything_runs() {
    let bench = Bench::new();
    let config = bench.agent("touch ran\n", &[]);
    let invalid = |request: &AgentRequest<'_>, needle: &str| {
        let error = bench.refused(config.clone(), request);
        assert!(matches!(error, AgentError::InvalidRequest(_)), "{error:?}");
        assert!(error.to_string().contains(needle), "{error}");
    };

    invalid(&bench.request(""), "prompt is empty");
    invalid(&bench.request(" \n\t"), "prompt is empty");

    let mut request = bench.request("work");
    request.time_left = Some(Duration::ZERO);
    invalid(&request, "no time left");

    let inside = bench.tree.join(".treadmill").join("out");
    let mut request = bench.request("work");
    request.out_dir = &inside;
    invalid(&request, "inside the working tree");
    request.out_dir = &bench.tree;
    invalid(&request, "inside the working tree");
    assert!(!inside.exists());

    // The same place by another name: through a symbolic link, and by
    // stepping out of a neighbour and back in.
    let link = bench.dir.path().join("link-to-tree");
    symlink(&bench.tree, &link).unwrap();
    let through_link = link.join("logs");
    request.out_dir = &through_link;
    invalid(&request, "inside the working tree");
    fs::create_dir(bench.dir.path().join("neighbour")).unwrap();
    let around = bench
        .dir
        .path()
        .join("neighbour")
        .join("..")
        .join("tree")
        .join("logs");
    request.out_dir = &around;
    invalid(&request, "inside the working tree");
    assert!(!bench.tree.join("logs").exists());

    let missing = bench.dir.path().join("no-such-tree");
    let mut request = bench.request("work");
    request.workdir = &missing;
    invalid(&request, "is not a directory");

    for argv in [vec![], vec![" ".to_owned()]] {
        let mut config = config.clone();
        config.argv = argv;
        let error = bench.refused(config, &bench.request("work"));
        assert!(error.to_string().contains("no program to run"), "{error}");
    }

    assert!(!bench.tree.join("ran").exists());
}

#[test]
fn a_program_that_is_not_there_is_an_error_and_not_a_failed_attempt() {
    let bench = Bench::new();
    let mut config = bench.agent("", &[]);
    config.argv = vec!["treadmill-no-such-agent-program".into(), "-p".into()];
    let error = bench.refused(config, &bench.request("work"));
    assert!(matches!(error, AgentError::Supervise(_)), "{error:?}");
    assert!(
        error
            .to_string()
            .contains("treadmill-no-such-agent-program"),
        "{error}"
    );
}

#[test]
fn a_record_that_cannot_be_written_is_an_error_before_anything_runs() {
    let bench = Bench::new();
    let config = bench.agent("touch ran\n", &[]);
    // A file where the directory should be.
    fs::create_dir_all(bench.out.parent().unwrap()).unwrap();
    fs::write(&bench.out, "in the way").unwrap();
    let error = bench.refused(config, &bench.request("work"));
    assert!(matches!(error, AgentError::Io { .. }), "{error:?}");
    assert!(!bench.tree.join("ran").exists());
}

// ---------------------------------------------------------------------------
// What the program sees
// ---------------------------------------------------------------------------

#[test]
fn the_program_sees_the_basic_environment_what_was_allowed_and_who_it_is() {
    // A variable that this process has and that agents do not get unless it
    // is allowed. Cargo sets the first choice for every test run; the search
    // covers a test binary that is started by hand.
    let (secret, value) = std::env::var("CARGO_MANIFEST_DIR")
        .map(|value| ("CARGO_MANIFEST_DIR".to_owned(), value))
        .ok()
        .or_else(|| {
            std::env::vars_os()
                .filter_map(|(name, value)| {
                    Some((name.into_string().ok()?, value.into_string().ok()?))
                })
                .find(|(name, value)| {
                    !treadmill_proc_base().contains(&name.as_str())
                        && !name.starts_with("TREADMILL_")
                        && name.starts_with(|first: char| first.is_ascii_alphabetic())
                        && name
                            .chars()
                            .all(|character| character.is_ascii_alphanumeric() || character == '_')
                        && !value.is_empty()
                        && value.trim() == value
                })
        })
        .expect("an environment variable beyond the basic ones to test with");
    let script = format!(
        "printf '%s|%s|' \"${{{secret}-unset}}\" \"${{PATH:+path}}\"\n\
         printf '%s|%s|%s|%s' \"${EXECUTOR_VARIABLE}\" \"${ITERATION_VARIABLE}\" \
         \"${PHASE_VARIABLE}\" \"${ATTEMPT_VARIABLE}\"\n"
    );

    let bench = Bench::new();
    let outcome = bench.call(bench.agent(&script, &[]), "work");
    assert_eq!(text(&outcome.files.stdout), "unset|path|fake|7|build|2");

    let mut config = bench.agent(&script, &[]);
    config.env_allow = vec![secret];
    let outcome = bench.call(config, "work");
    assert_eq!(
        text(&outcome.files.stdout),
        format!("{value}|path|fake|7|build|2")
    );
}

/// The variables every command gets, as the supervisor crate lists them.
fn treadmill_proc_base() -> [&'static str; 10] {
    [
        "PATH", "HOME", "USER", "LOGNAME", "SHELL", "LANG", "LC_ALL", "LC_CTYPE", "TZ", "TMPDIR",
    ]
}

// ---------------------------------------------------------------------------
// Calls that do not end by themselves
// ---------------------------------------------------------------------------

#[test]
fn a_call_that_runs_too_long_is_stopped_at_the_executors_limit() {
    let bench = Bench::new();
    let mut config = bench.agent("sleep 600\n", &[]);
    config.timeout = SHORT;
    let started = Instant::now();
    let outcome = bench.call(config, "work");
    assert_eq!(outcome.status, AgentStatus::TimedOut);
    assert_eq!(outcome.end, End::TimedOut);
    assert!(started.elapsed() < LONG);
    assert!(outcome.duration >= SHORT);
}

#[test]
fn the_time_left_in_the_budget_cuts_the_executors_limit_and_never_extends_it() {
    let bench = Bench::new();
    let config = bench.agent("sleep 600\n", &[]);
    let mut request = bench.request("work");
    request.time_left = Some(SHORT);
    let started = Instant::now();
    let outcome = executor(config).run(&request, &Cancel::new()).unwrap();
    assert_eq!(outcome.status, AgentStatus::TimedOut);
    assert!(started.elapsed() < LONG);

    let mut config = bench.agent("sleep 600\n", &[]);
    config.timeout = SHORT;
    let mut request = bench.request("work");
    request.time_left = Some(Duration::from_secs(3600));
    let started = Instant::now();
    let outcome = executor(config).run(&request, &Cancel::new()).unwrap();
    assert_eq!(outcome.status, AgentStatus::TimedOut);
    assert!(started.elapsed() < LONG);
}

#[test]
fn a_call_that_goes_silent_is_stopped_as_stalled() {
    let bench = Bench::new();
    let mut config = bench.agent("echo thinking\nsleep 600\n", &[]);
    config.idle_timeout = Some(SHORT);
    let started = Instant::now();
    let outcome = bench.call(config, "work");
    assert_eq!(outcome.status, AgentStatus::Stalled);
    assert!(started.elapsed() < LONG);
}

#[test]
fn a_call_that_will_not_stop_printing_is_stopped_and_counted_as_failed() {
    let bench = Bench::new();
    let mut config = bench.agent("while :; do echo again and again and again; done\n", &[]);
    config.max_output = 64 * 1024;
    let started = Instant::now();
    let outcome = bench.call(config, "work");
    assert_eq!(
        outcome.status,
        failed("printed more than 65536 bytes and was stopped")
    );
    assert_eq!(outcome.end, End::OutputLimit);
    assert!(started.elapsed() < LONG);
    assert!(outcome.output_bytes > 64 * 1024);
}

#[test]
fn a_call_can_be_cancelled_from_outside() {
    let bench = Bench::new();
    let config = bench.agent("touch ready\nsleep 600\n", &[]);
    let executor = executor(config);
    let cancel = Cancel::new();
    let request = bench.request("work");
    let started = Instant::now();
    let outcome = thread::scope(|scope| {
        let call = scope.spawn(|| executor.run(&request, &cancel));
        while !bench.tree.join("ready").exists() {
            assert!(started.elapsed() < LONG, "never ready");
            thread::sleep(Duration::from_millis(5));
        }
        cancel.cancel();
        call.join().unwrap().unwrap()
    });
    assert_eq!(outcome.status, AgentStatus::Cancelled);
    assert_eq!(outcome.end, End::Cancelled);
    assert!(started.elapsed() < LONG);
}

#[test]
fn what_was_consumed_before_a_stop_still_counts() {
    // The program reports a turn, then hangs, and the call is ended from
    // outside once the report is known to be out.
    let bench = Bench::new();
    let mut config = bench.agent(
        r#"echo '{"type":"turn.completed","usage":{"input_tokens":900,"cached_input_tokens":100,"output_tokens":40}}'
touch ready
sleep 600
"#,
        &[],
    );
    config.usage_parser = UsageParser::CodexJsonl;
    let executor = executor(config);
    let cancel = Cancel::new();
    let request = bench.request("work");
    let started = Instant::now();
    let outcome = thread::scope(|scope| {
        let call = scope.spawn(|| executor.run(&request, &cancel));
        while !bench.tree.join("ready").exists() {
            assert!(started.elapsed() < LONG, "never ready");
            thread::sleep(Duration::from_millis(5));
        }
        cancel.cancel();
        call.join().unwrap().unwrap()
    });
    assert_eq!(outcome.status, AgentStatus::Cancelled);
    assert_eq!(outcome.usage.tokens_in, Some(900));
    assert_eq!(outcome.usage.tokens_out, Some(40));
    let (charge, _) = outcome.usage.charge(outcome.duration);
    assert_eq!((charge.tokens_in, charge.tokens_out), (900, 40));
    assert_eq!(charge.agent_runs, 1);
}

// ---------------------------------------------------------------------------
// Failures, and failures that are really a used-up allowance
// ---------------------------------------------------------------------------

#[test]
fn any_other_end_than_exit_code_zero_is_a_failure_that_says_how() {
    let bench = Bench::new();
    let outcome = bench.call(bench.agent("echo no >&2\nexit 3\n", &[]), "work");
    assert_eq!(outcome.status, failed("exited with code 3"));
    assert_eq!(outcome.end, End::Exited { code: 3 });

    let outcome = bench.call(bench.agent("kill -9 $$\n", &[]), "work");
    assert_eq!(outcome.status, failed("was killed by signal 9"));
    assert_eq!(outcome.end, End::Signaled { signal: 9 });
}

const SESSION_LIMIT: &str = "You've hit your session limit \u{b7} resets 3:45pm";

#[test]
fn a_failure_that_ends_with_a_limit_message_is_a_wait_and_not_a_failure() {
    let bench = Bench::new();
    let patterns = vec!["you've hit your".to_owned(), "quota exceeded".to_owned()];
    let limited = |script: &str| {
        let mut config = bench.agent(script, &[]);
        config.limit_patterns = patterns.clone();
        bench.call(config, "work").status
    };

    // On either stream, in any case.
    assert_eq!(
        limited(&format!("echo \"{SESSION_LIMIT}\" >&2\nexit 1\n")),
        LIMITED
    );
    assert_eq!(limited("echo 'Error: QUOTA EXCEEDED'\nexit 1\n"), LIMITED);

    // A run that succeeded is not second-guessed for what it printed: an
    // agent may well write about limits.
    assert_eq!(
        limited(&format!("echo \"{SESSION_LIMIT}\"\nexit 0\n")),
        AgentStatus::Completed
    );
    // Without the words a failure is a failure.
    assert_eq!(
        limited("echo 'the build is broken' >&2\nexit 1\n"),
        failed("exited with code 1")
    );
    // And without patterns the words mean nothing.
    let config = bench.agent(&format!("echo \"{SESSION_LIMIT}\" >&2\nexit 1\n"), &[]);
    assert_eq!(
        bench.call(config, "work").status,
        failed("exited with code 1")
    );
}

#[test]
fn limit_words_that_the_agent_merely_read_do_not_count() {
    // The agent looked at a file that contains the phrase (this repository
    // has such files), printed a lot more, and then failed for another
    // reason. Only the end of the output is searched.
    let bench = Bench::new();
    let mut config = bench.agent(
        &format!("echo \"{SESSION_LIMIT}\"\nhead -c 9000 /dev/zero | tr '\\0' '.'\necho\nexit 1\n"),
        &[],
    );
    config.limit_patterns = vec!["You've hit your".into()];
    assert_eq!(
        bench.call(config.clone(), "work").status,
        failed("exited with code 1")
    );
    // The same on the other stream.
    let mut config = bench.agent(
        &format!(
            "exec >&2\necho \"{SESSION_LIMIT}\"\nhead -c 9000 /dev/zero | tr '\\0' '.'\necho\nexit 1\n"
        ),
        &[],
    );
    config.limit_patterns = vec!["You've hit your".into()];
    let outcome = bench.call(config.clone(), "work");
    assert!(text(&outcome.files.stderr).starts_with(SESSION_LIMIT));
    assert_eq!(outcome.status, failed("exited with code 1"));

    // With a reader for the program's output, not even the end is searched
    // when the program gave its own account of the failure. Here the phrase
    // is in a file the agent read just before it ran out of turns.
    let script = format!(
        r#"echo '{{"type":"assistant","message":{{"content":[{{"type":"tool_result","content":"limit_patterns = [\"{SESSION_LIMIT}\"]"}}]}}}}'
echo '{{"type":"result","subtype":"error_max_turns","is_error":true,"num_turns":50,"total_cost_usd":2.5}}'
exit 1
"#
    );
    let mut config = bench.agent(&script.replace("You've", "You'\\''ve"), &[]);
    config.limit_patterns = vec!["You've hit your".into()];
    config.usage_parser = UsageParser::ClaudeJson;
    let outcome = bench.call(config, "work");
    assert!(text(&outcome.files.stdout).contains(SESSION_LIMIT));
    assert_eq!(
        outcome.status,
        failed("exited with code 1: error_max_turns")
    );
    // A failed call is charged like any other.
    assert_eq!(outcome.usage.cost_micros, Some(2_500_000));
    assert_eq!(outcome.usage.turns, Some(50));
}

#[test]
fn the_programs_own_report_of_a_limit_or_a_failure_is_believed() {
    let bench = Bench::new();
    let claude = |script: &str, patterns: &[&str]| {
        let mut config = bench.agent(script, &[]);
        config.usage_parser = UsageParser::ClaudeJson;
        config.limit_patterns = patterns
            .iter()
            .map(|pattern| (*pattern).to_owned())
            .collect();
        bench.call(config, "work")
    };

    // The limit message is the result of the run.
    let limit_result = r#"echo '{"type":"result","subtype":"success","is_error":true,"result":"You'\''ve hit your weekly limit","total_cost_usd":0.75}'"#;
    let outcome = claude(&format!("{limit_result}\nexit 1\n"), &["You've hit your"]);
    assert_eq!(outcome.status, LIMITED);
    assert_eq!(outcome.usage.cost_micros, Some(750_000));

    // The provider refused the request for being over a limit: no words
    // needed.
    let refused =
        r#"echo '{"type":"result","is_error":true,"api_error_status":429,"result":"API Error"}'"#;
    assert_eq!(claude(&format!("{refused}\nexit 1\n"), &[]).status, LIMITED);

    // A program that reports a failure and still exits with code zero has
    // failed. The exit code is not the better witness here.
    let confused = r#"echo '{"type":"result","subtype":"error_during_execution","is_error":true}'"#;
    assert_eq!(
        claude(&format!("{confused}\nexit 0\n"), &[]).status,
        failed("exited with code 0 and reported a failure: error_during_execution")
    );
    assert_eq!(
        claude(&format!("{limit_result}\nexit 0\n"), &["You've hit your"]).status,
        LIMITED
    );

    // What the program calls the failure is printed as one harmless line.
    let noisy =
        r#"printf '{"type":"result","is_error":true,"subtype":"bad\\u001b[31m\\nthing"}\n'"#;
    assert_eq!(
        claude(&format!("{noisy}\nexit 2\n"), &[]).status,
        failed("exited with code 2: bad thing")
    );
}

// ---------------------------------------------------------------------------
// Usage and the last words, end to end
// ---------------------------------------------------------------------------

#[test]
fn a_stand_in_for_claude_code_is_read_to_the_end() {
    let bench = Bench::new();
    let mut config = bench.agent(
        r#"cat > /dev/null
echo '{"type":"system","subtype":"init","session_id":"s1"}'
echo '{"type":"assistant","message":{"content":[{"type":"text","text":"Reading the code."}]}}'
echo '{"type":"result","subtype":"success","is_error":false,"num_turns":4,"result":"Added the test.","total_cost_usd":0.1234567,"modelUsage":{"m":{"inputTokens":30,"outputTokens":800,"cacheReadInputTokens":5000,"cacheCreationInputTokens":70,"costUSD":0.1234567}}}'
"#,
        &["-p", "--output-format", "stream-json", "--verbose"],
    );
    config.usage_parser = UsageParser::ClaudeJson;
    let outcome = bench.call(config, PROMPT);
    assert_eq!(outcome.status, AgentStatus::Completed);
    assert_eq!(
        outcome.usage,
        AgentUsage {
            tokens_in: Some(5100),
            tokens_out: Some(800),
            cached_tokens_in: Some(5000),
            cost_micros: Some(123_457),
            cost_is_estimate: true,
            turns: Some(4),
        }
    );
    assert_eq!(outcome.final_message.as_deref(), Some("Added the test."));
    let (charge, estimated) = outcome.usage.charge(outcome.duration);
    assert_eq!(charge.tokens_in, 5100);
    assert_eq!(charge.agent_runs, 1);
    assert!(charge.wall_clock_ms > 0);
    assert!(estimated);
}

/// A stand-in for `codex exec --json -o <file> -`: the last argument but
/// one is the file for the final message.
const CODEX: &str = r#"cat > /dev/null
echo '{"type":"thread.started","thread_id":"t1"}'
echo '{"type":"item.completed","item":{"id":"item_1","type":"agent_message","text":"From the event stream."}}'
echo '{"type":"turn.completed","usage":{"input_tokens":24763,"cached_input_tokens":24448,"output_tokens":122,"reasoning_output_tokens":0}}'
"#;
const CODEX_ARGUMENTS: [&str; 5] = ["exec", "--json", "-o", "{last_message_file}", "-"];

#[test]
fn a_stand_in_for_the_codex_cli_is_read_and_its_message_file_is_preferred() {
    let bench = Bench::new();
    let script =
        format!("{CODEX}printf 'From the file.\\n' > \"$4\"\necho \"$5\" > \"$PWD/dash\"\n");
    let mut config = bench.agent(&script, &CODEX_ARGUMENTS);
    config.usage_parser = UsageParser::CodexJsonl;
    let outcome = bench.call(config, PROMPT);

    assert_eq!(outcome.status, AgentStatus::Completed);
    assert_eq!(
        outcome.usage,
        AgentUsage {
            tokens_in: Some(24763),
            tokens_out: Some(122),
            cached_tokens_in: Some(24448),
            cost_micros: None,
            cost_is_estimate: false,
            turns: None,
        }
    );
    let last = bench.out.join("build.2.last-message");
    assert_eq!(outcome.files.last_message.as_deref(), Some(last.as_path()));
    assert_eq!(text(&last), "From the file.\n");
    assert_eq!(outcome.final_message.as_deref(), Some("From the file."));
    assert_eq!(bench.in_tree("dash"), "-\n");
    // No cost was reported, so none is charged and nothing is an estimate.
    let (charge, estimated) = outcome.usage.charge(outcome.duration);
    assert_eq!(charge.cost_micros, 0);
    assert!(!estimated);
}

#[test]
fn a_message_file_from_an_earlier_call_is_not_taken_for_this_calls() {
    let bench = Bench::new();
    let writes = format!("{CODEX}echo 'First call.' > \"$4\"\n");
    let mut config = bench.agent(&writes, &CODEX_ARGUMENTS);
    config.usage_parser = UsageParser::CodexJsonl;
    let first = bench.call(config, "first prompt");
    assert_eq!(first.final_message.as_deref(), Some("First call."));

    // The same attempt again, and this time the program writes no file.
    let mut config = bench.agent(CODEX, &CODEX_ARGUMENTS);
    config.usage_parser = UsageParser::CodexJsonl;
    let second = bench.call(config, "second prompt");
    assert_eq!(
        second.final_message.as_deref(),
        Some("From the event stream.")
    );
    assert!(!bench.out.join("build.2.last-message").exists());
    // The record is the second call's.
    assert_eq!(text(&second.files.prompt), "second prompt");
    // And the first call's is still there to be read.
    let earlier = |name: &str| bench.out.join(format!("build.2.earlier-{name}"));
    assert_eq!(text(&earlier("1.prompt.md")), "first prompt");
    assert_eq!(text(&earlier("1.last-message")), "First call.\n");
    assert!(earlier("1.stdout").exists() && earlier("1.stderr").exists());

    // Without a reader and without a file there are no last words.
    let config = bench.agent(CODEX, &CODEX_ARGUMENTS);
    assert_eq!(bench.call(config, "third prompt").final_message, None);

    // Each call moves those before it one further back, and the files of
    // one call stay together: the second had no last words.
    assert_eq!(text(&earlier("1.prompt.md")), "second prompt");
    assert!(!earlier("1.last-message").exists());
    assert_eq!(text(&earlier("2.prompt.md")), "first prompt");
    assert_eq!(text(&earlier("2.last-message")), "First call.\n");

    // Only the last few are kept, however often the work is taken up.
    for prompt in ["fourth prompt", "fifth prompt"] {
        bench.call(bench.agent(CODEX, &CODEX_ARGUMENTS), prompt);
    }
    assert_eq!(text(&earlier("3.prompt.md")), "second prompt");
    assert!(!earlier("3.last-message").exists());
    assert!(!earlier("4.prompt.md").exists());
}

#[test]
fn only_a_plain_file_is_read_as_the_final_message() {
    let bench = Bench::new();
    let secret = bench.dir.path().join("secret");
    fs::write(&secret, "the contents of a file elsewhere").unwrap();

    // A link to somewhere else.
    let script = format!("ln -s '{}' \"$1\"\n", secret.display());
    let outcome = bench.call(bench.agent(&script, &["{last_message_file}"]), "work");
    assert_eq!(outcome.status, AgentStatus::Completed);
    assert_eq!(outcome.final_message, None);
    // The trap really was set.
    let last = outcome.files.last_message.unwrap();
    assert_eq!(fs::read_link(&last).unwrap(), secret);

    // A pipe nobody writes to: reading it would never end.
    let bench = Bench::new();
    let started = Instant::now();
    let outcome = bench.call(
        bench.agent("mkfifo \"$1\"\n", &["{last_message_file}"]),
        "work",
    );
    assert_eq!(outcome.final_message, None);
    assert!(started.elapsed() < LONG);

    // A directory.
    let bench = Bench::new();
    let outcome = bench.call(
        bench.agent("mkdir \"$1\"\n", &["{last_message_file}"]),
        "work",
    );
    assert_eq!(outcome.final_message, None);

    // A link left before the call is removed, not followed.
    let bench = Bench::new();
    fs::create_dir_all(&bench.out).unwrap();
    symlink(&secret, bench.out.join("build.2.last-message")).unwrap();
    let outcome = bench.call(bench.agent("true\n", &["{last_message_file}"]), "work");
    assert_eq!(outcome.final_message, None);
    assert_eq!(text(&secret), "the contents of a file elsewhere");
}

#[test]
fn last_words_are_made_safe_to_show_and_kept_short() {
    let bench = Bench::new();
    let script = "printf '\\033]0;owned\\007Done \\033[31min red\\033[0m.\\n\\n' > \"$1\"\n";
    let outcome = bench.call(bench.agent(script, &["{last_message_file}"]), "work");
    assert_eq!(outcome.final_message.as_deref(), Some("Done in red."));

    let bench = Bench::new();
    let script = "head -c 200000 /dev/zero | tr '\\0' 'w' > \"$1\"\n";
    let outcome = bench.call(bench.agent(script, &["{last_message_file}"]), "work");
    assert_eq!(
        outcome.final_message.map(|message| message.len()),
        Some(MAX_FINAL_MESSAGE_BYTES)
    );
}

#[test]
fn the_report_at_the_end_of_a_very_long_output_is_still_found() {
    let bench = Bench::new();
    let more = TRANSCRIPT_BYTES + 3 * 1024 * 1024;
    let script = format!(
        r#"echo '{{"type":"system","subtype":"init"}}'
echo '{{"type":"result","num_turns":1,"total_cost_usd":0.01}}'
head -c {more} /dev/zero | tr '\0' 'x'
echo
echo '{{"type":"result","num_turns":31,"total_cost_usd":4.5,"result":"Finally."}}'
"#
    );
    let mut config = bench.agent(&script, &[]);
    config.usage_parser = UsageParser::ClaudeJson;
    let outcome = bench.call(config, "work");
    assert_eq!(outcome.status, AgentStatus::Completed);
    assert!(outcome.output_bytes > more);
    // The file kept its beginning and its end, and stayed bounded.
    let kept = fs::metadata(&outcome.files.stdout).unwrap().len();
    assert!(kept <= TRANSCRIPT_BYTES + 1024, "{kept}");
    assert!(text(&outcome.files.stdout).starts_with("{\"type\":\"system\""));
    assert_eq!(outcome.usage.turns, Some(31));
    assert_eq!(outcome.usage.cost_micros, Some(4_500_000));
    assert_eq!(outcome.final_message.as_deref(), Some("Finally."));
}

// ---------------------------------------------------------------------------
// The interface
// ---------------------------------------------------------------------------

#[test]
fn one_executor_serves_several_calls_at_once() {
    let bench = Bench::new();
    let config = bench.agent("cat > \"got.$TREADMILL_PHASE.$TREADMILL_ATTEMPT\"\n", &[]);
    let shared: Box<dyn Executor> = Box::new(executor(config));
    assert_eq!(shared.name(), "fake");

    let calls: Vec<(Phase, u32, String)> = [Phase::Plan, Phase::Build, Phase::Feedback]
        .into_iter()
        .flat_map(|phase| (1..=3).map(move |attempt| (phase, attempt)))
        .map(|(phase, attempt)| (phase, attempt, format!("prompt for {phase} {attempt}\n")))
        .collect();
    thread::scope(|scope| {
        for (phase, attempt, prompt) in &calls {
            let (shared, bench) = (&shared, &bench);
            scope.spawn(move || {
                let mut request = bench.request(prompt);
                request.phase = *phase;
                request.attempt = *attempt;
                let outcome = shared.run(&request, &Cancel::new()).unwrap();
                assert_eq!(outcome.status, AgentStatus::Completed);
            });
        }
    });
    for (phase, attempt, prompt) in &calls {
        assert_eq!(&bench.in_tree(&format!("got.{phase}.{attempt}")), prompt);
        assert_eq!(
            &text(&bench.out.join(format!("{phase}.{attempt}.prompt.md"))),
            prompt
        );
    }
}
