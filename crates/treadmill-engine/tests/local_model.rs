//! The engine's own agent against a server on this machine that plays a
//! model: one that works, and the ones that do not.
//!
//! The server speaks just enough HTTP to take one request per connection
//! and give back what the test prepared, or to break off the way the test
//! asks. The requests are sent by the real `curl`, so what is shown here
//! is the whole way: configuration, request, stream, tools, and the record
//! of the call. What no stand-in can show is how a real model behaves.

#![allow(clippy::unwrap_used, reason = "test code")]

use std::fs;
use std::io::{Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use treadmill_agent::{
    AgentError, AgentOutcome, AgentRequest, AgentStatus, ApiExecutor, Executor as _,
};
use treadmill_core::{Config, ExecutorConfig, Phase};
use treadmill_engine::ports::Runner as _;
use treadmill_engine::wire::CurlWire;
use treadmill_engine::world::ProcessRunner;
use treadmill_proc::{Cancel, End, Sandbox};

/// What the server does with one connection, after it has read the request.
enum Play {
    /// Sends this, whole.
    Answer(String),
    /// Waits, then sends this.
    Late(Duration, String),
    /// Announces more than it sends, and hangs up.
    Short(String),
    /// Hangs up without a word.
    HangUp,
    /// Says nothing until the test is over.
    Silence,
}

/// Reads one request: the head, and as much content as it announces.
fn read_request(stream: &mut TcpStream) -> String {
    let mut bytes = Vec::new();
    let mut buffer = [0_u8; 4096];
    let head_end = loop {
        if let Some(at) = bytes.windows(4).position(|window| window == b"\r\n\r\n") {
            break at + 4;
        }
        let count = stream.read(&mut buffer).unwrap_or(0);
        if count == 0 {
            return String::from_utf8_lossy(&bytes).into_owned();
        }
        bytes.extend_from_slice(&buffer[..count]);
    };
    let head = String::from_utf8_lossy(&bytes[..head_end]).to_ascii_lowercase();
    let length: usize = head
        .lines()
        .find_map(|line| line.strip_prefix("content-length:"))
        .map_or(0, |value| value.trim().parse().unwrap());
    while bytes.len() < head_end + length {
        let count = stream.read(&mut buffer).unwrap_or(0);
        if count == 0 {
            break;
        }
        bytes.extend_from_slice(&buffer[..count]);
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

/// A model server for one test.
struct Server {
    base_url: String,
    requests: mpsc::Receiver<String>,
    /// Dropped at the end of the test, which lets a silent connection go.
    _release: mpsc::Sender<()>,
    _thread: JoinHandle<()>,
}

impl Server {
    /// Plays `plays`, one per connection, in order. A connection past the
    /// last one is hung up on.
    fn start(plays: Vec<Play>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
        let (seen, requests) = mpsc::channel();
        let (release, released) = mpsc::channel::<()>();
        let thread = thread::spawn(move || {
            let mut plays = plays.into_iter();
            let mut held = Vec::new();
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let request = read_request(&mut stream);
                if seen.send(request).is_err() {
                    break;
                }
                match plays.next() {
                    Some(Play::Answer(answer)) => {
                        let _ = stream.write_all(answer.as_bytes());
                    }
                    Some(Play::Late(delay, answer)) => {
                        thread::sleep(delay);
                        // The other side may have given up, which is the
                        // point.
                        let _ = stream.write_all(answer.as_bytes());
                    }
                    Some(Play::Short(part)) => {
                        let _ = stream.write_all(
                            format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\
                                 Content-Length: {}\r\n\r\n{part}",
                                part.len() + 500
                            )
                            .as_bytes(),
                        );
                    }
                    Some(Play::Silence) => held.push(stream),
                    Some(Play::HangUp) | None => {}
                }
            }
            // Kept until here, so that the silence lasts.
            let _ = released.recv();
            drop(held);
        });
        Self {
            base_url,
            requests,
            _release: release,
            _thread: thread,
        }
    }

    /// The requests that arrived so far, as their JSON bodies.
    fn bodies(&self) -> Vec<Value> {
        self.heads_and_bodies()
            .into_iter()
            .map(|(_, body)| body)
            .collect()
    }

    fn heads_and_bodies(&self) -> Vec<(String, Value)> {
        self.requests
            .try_iter()
            .map(|request| {
                let (head, body) = request.split_once("\r\n\r\n").unwrap();
                (head.to_owned(), serde_json::from_str(body).unwrap())
            })
            .collect()
    }
}

fn http(status: &str, headers: &[&str], body: &str) -> String {
    let mut text = format!("HTTP/1.1 {status}\r\nConnection: close\r\n");
    for header in headers {
        text.push_str(header);
        text.push_str("\r\n");
    }
    text.push_str(&format!("Content-Length: {}\r\n\r\n{body}", body.len()));
    text
}

/// The lines of a stream in which the model calls one function. The
/// arguments arrive in two pieces, as they do from a real server.
fn stream_lines(name: &str, arguments: &str, tokens: (u64, u64)) -> String {
    let middle = arguments
        .char_indices()
        .map(|(at, _)| at)
        .nth(arguments.chars().count() / 2)
        .unwrap_or(0);
    let (first, second) = arguments.split_at(middle);
    let chunk = |delta: Value, finish: Value| {
        json!({"id": "c1", "object": "chat.completion.chunk", "model": "stand-in",
               "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]})
    };
    let events = [
        chunk(json!({"role": "assistant", "content": ""}), Value::Null),
        chunk(
            json!({"tool_calls": [{"index": 0, "id": format!("call_{name}"), "type": "function",
                    "function": {"name": name, "arguments": first}}]}),
            Value::Null,
        ),
        chunk(
            json!({"tool_calls": [{"index": 0, "function": {"arguments": second}}]}),
            Value::Null,
        ),
        chunk(json!({}), json!("tool_calls")),
        json!({"id": "c1", "object": "chat.completion.chunk", "model": "stand-in", "choices": [],
               "usage": {"prompt_tokens": tokens.0, "completion_tokens": tokens.1,
                         "total_tokens": tokens.0 + tokens.1}}),
    ];
    let mut text = String::new();
    for event in events {
        text.push_str(&format!("data: {event}\n\n"));
    }
    text
}

/// An answer in which the model calls one function, as a stream.
fn calls(name: &str, arguments: &Value) -> Play {
    calls_raw(name, &arguments.to_string())
}

/// The same with the arguments as the text given, valid or not.
fn calls_raw(name: &str, arguments: &str) -> Play {
    let body = format!(
        "{}data: [DONE]\n\n",
        stream_lines(name, arguments, (100, 20))
    );
    Play::Answer(http("200 OK", &["Content-Type: text/event-stream"], &body))
}

fn finishes(summary: &str) -> Play {
    calls("finish", &json!({"summary": summary}))
}

fn refuses(status: &str, headers: &[&str], error: &Value) -> Play {
    let mut headers = headers.to_vec();
    headers.push("Content-Type: application/json");
    Play::Answer(http(status, &headers, &json!({"error": error}).to_string()))
}

/// A working tree, a place for the record, and an executor for a server.
struct Desk {
    dir: tempfile::TempDir,
}

impl Desk {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("tree")).unwrap();
        fs::write(dir.path().join("tree/notes.txt"), "one\ntwo\n").unwrap();
        Self { dir }
    }

    fn tree(&self) -> PathBuf {
        self.dir.path().join("tree")
    }

    fn out(&self) -> PathBuf {
        self.dir.path().join("out")
    }

    /// The executor `[executor.local]` of a configuration with these lines
    /// added to it.
    fn executor(base_url: &str, lines: &str) -> ExecutorConfig {
        let text = format!(
            "version = 1\n[campaign]\nname = \"t\"\n\
             [executor.local]\nkind = \"openai-compat\"\nbase_url = \"{base_url}\"\n\
             model = \"stand-in\"\n{lines}"
        );
        let config = Config::from_toml_str(&text).unwrap_or_else(|error| panic!("{error}"));
        config.executors[0].clone()
    }

    fn request<'a>(&self, tree: &'a Path, out: &'a Path) -> AgentRequest<'a> {
        AgentRequest {
            iter: 7,
            phase: Phase::Build,
            attempt: 1,
            prompt: "Add a third line to notes.txt.",
            workdir: tree,
            out_dir: out,
            time_left: None,
            sandbox: &Sandbox::None,
        }
    }

    /// One call, with short waits between attempts.
    fn call(&self, executor: ExecutorConfig, cancel: &Cancel) -> AgentOutcome {
        let (tree, out) = (self.tree(), self.out());
        ApiExecutor::new(executor, &CurlWire, None)
            .with_first_wait(Duration::from_millis(20))
            .run(&self.request(&tree, &out), cancel)
            .unwrap()
    }

    fn record(&self, kind: &str) -> String {
        fs::read_to_string(self.out().join(format!("build.1.{kind}"))).unwrap()
    }
}

fn failure(outcome: &AgentOutcome) -> &str {
    match &outcome.status {
        AgentStatus::Failed { reason } => reason,
        other => panic!("expected a failure, got {other:?}"),
    }
}

/// Why the server was no use, and whether it had answered before.
fn unavailable(outcome: &AgentOutcome) -> (&str, bool) {
    match &outcome.status {
        AgentStatus::Unavailable { reason, answered } => (reason, *answered),
        other => panic!("expected no server, got {other:?}"),
    }
}

#[test]
fn a_model_that_works_changes_the_tree_and_the_call_is_on_record() {
    let server = Server::start(vec![
        calls("read_file", &json!({"path": "notes.txt"})),
        calls(
            "edit_file",
            &json!({"path": "notes.txt", "old_text": "two\n", "new_text": "two\nthree\n"}),
        ),
        finishes("Added the third line."),
    ]);
    let desk = Desk::new();
    let executor = Desk::executor(&server.base_url, "context_window = 8192\n");
    let (tree, out) = (desk.tree(), desk.out());

    // Through the engine's own door, as a tick would.
    let outcome = ProcessRunner
        .agent(&executor, &desk.request(&tree, &out), &Cancel::new())
        .unwrap();

    assert_eq!(outcome.status, AgentStatus::Completed);
    assert_eq!(outcome.end, End::Exited { code: 0 });
    assert_eq!(
        fs::read_to_string(tree.join("notes.txt")).unwrap(),
        "one\ntwo\nthree\n"
    );
    assert_eq!(
        outcome.final_message.as_deref(),
        Some("Added the third line.")
    );
    assert_eq!(outcome.usage.tokens_in, Some(300));
    assert_eq!(outcome.usage.tokens_out, Some(60));
    assert_eq!(outcome.usage.turns, Some(3));
    assert_eq!(outcome.usage.cost_micros, None);
    assert!(!outcome.leftover);

    // What reached the server.
    let requests = server.heads_and_bodies();
    assert_eq!(requests.len(), 3);
    let (head, first) = &requests[0];
    assert!(
        head.starts_with("POST /v1/chat/completions HTTP/1.1"),
        "{head}"
    );
    assert!(
        !head.to_ascii_lowercase().contains("authorization"),
        "{head}"
    );
    assert_eq!(first["model"], "stand-in");
    assert_eq!(first["stream"], true);
    assert_eq!(first["stream_options"]["include_usage"], true);
    assert_eq!(first["messages"][0]["role"], "system");
    assert_eq!(
        first["messages"][1]["content"],
        "Add a third line to notes.txt."
    );
    let offered: Vec<&str> = first["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["function"]["name"].as_str().unwrap())
        .collect();
    assert!(offered.contains(&"edit_file") && offered.contains(&"finish"));
    // Nothing may be run unless the configuration names programs.
    assert!(!offered.contains(&"run"), "{offered:?}");
    // The second question carries the answer to the first call.
    let second = requests[1].1["messages"].as_array().unwrap();
    assert_eq!(second.len(), 4);
    assert_eq!(second[3]["role"], "tool");
    assert!(second[3]["content"].as_str().unwrap().contains("two"));

    // The record: the task, the conversation, and a line per question.
    assert_eq!(desk.record("prompt.md"), "Add a third line to notes.txt.");
    let transcript = desk.record("stdout");
    let messages: Vec<Value> = transcript
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(outcome.output_bytes, transcript.len() as u64);
    assert_eq!(messages[0]["role"], "system");
    // The call of `finish` is the last word: nothing answers it.
    assert_eq!(messages.last().unwrap()["role"], "assistant");
    assert_eq!(messages.len(), 7);
    let log = desk.record("stderr");
    assert!(log.contains("asking stand-in at http://127.0.0.1"), "{log}");
    assert!(log.contains("question 2: 4 messages"), "{log}");
    assert!(
        log.contains("calls edit_file, 100 tokens in and 20 out"),
        "{log}"
    );
    assert!(log.contains("ended as finished after 3 turns"), "{log}");
    // Nothing of the requests in flight is left behind.
    let mut left: Vec<String> = fs::read_dir(&out)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    left.sort();
    assert_eq!(
        left,
        ["build.1.prompt.md", "build.1.stderr", "build.1.stdout"]
    );
}

#[test]
fn a_key_travels_as_a_bearer_token_and_appears_in_no_file() {
    let server = Server::start(vec![finishes("Nothing to do.")]);
    let desk = Desk::new();
    let executor = Desk::executor(&server.base_url, "");
    // Put together here, so that nothing in this file looks like a key.
    let key = ["stand", "in", "0123456789"].join("-");
    let (tree, out) = (desk.tree(), desk.out());

    let outcome = ApiExecutor::new(executor, &CurlWire, Some(key.clone()))
        .run(&desk.request(&tree, &out), &Cancel::new())
        .unwrap();

    assert_eq!(outcome.status, AgentStatus::Completed);
    let (head, _) = &server.heads_and_bodies()[0];
    assert!(
        head.lines()
            .any(|line| line.eq_ignore_ascii_case(&format!("authorization: Bearer {key}"))),
        "{head}"
    );
    for kind in ["prompt.md", "stdout", "stderr"] {
        assert!(!desk.record(kind).contains(&key), "{kind}");
    }
}

#[test]
fn a_key_that_the_server_repeats_is_not_written_down() {
    let key = ["stand", "in", "0123456789"].join("-");
    let server = Server::start(vec![refuses(
        "401 Unauthorized",
        &[],
        &json!({"message": format!("the key {key} is not known")}),
    )]);
    let desk = Desk::new();
    let (tree, out) = (desk.tree(), desk.out());
    let outcome = ApiExecutor::new(
        Desk::executor(&server.base_url, ""),
        &CurlWire,
        Some(key.clone()),
    )
    .run(&desk.request(&tree, &out), &Cancel::new())
    .unwrap();
    let reason = unavailable(&outcome).0;
    assert!(
        reason.contains("the key <the key> is not known"),
        "{reason}"
    );
    for kind in ["prompt.md", "stdout", "stderr"] {
        assert!(!desk.record(kind).contains(&key), "{kind}");
    }
}

#[test]
fn an_answer_cut_off_at_its_limit_is_on_record_as_that() {
    let body = json!({
        "choices": [{"index": 0, "message": {"role": "assistant", "content": "",
                     "reasoning_content": "Hmm, let me see."}, "finish_reason": "length"}],
        "usage": {"prompt_tokens": 400, "completion_tokens": 64, "total_tokens": 464,
                  "prompt_tokens_details": {"cached_tokens": 300}}
    });
    let server = Server::start(vec![
        Play::Answer(http(
            "200 OK",
            &["Content-Type: application/json"],
            &body.to_string(),
        )),
        finishes("Nothing to do."),
    ]);
    let desk = Desk::new();
    let outcome = desk.call(
        Desk::executor(&server.base_url, "max_answer_tokens = 64\n"),
        &Cancel::new(),
    );
    assert_eq!(outcome.status, AgentStatus::Completed);
    assert_eq!(outcome.usage.cached_tokens_in, Some(300));
    let log = desk.record("stderr");
    assert!(
        log.contains(
            "an answer without a call, 400 tokens in (300 cached) and 64 out, 16 bytes of \
             thinking, cut off at the limit on one answer"
        ),
        "{log}"
    );
    assert!(server.bodies()[1].to_string().contains("was cut off"));
}

#[test]
fn a_key_that_is_named_and_not_set_stops_the_call_before_it_starts() {
    let desk = Desk::new();
    let executor = Desk::executor(
        "http://127.0.0.1:9/v1",
        "api_key_env = \"TREADMILL_TEST_KEY_THAT_IS_NOT_SET\"\n",
    );
    let (tree, out) = (desk.tree(), desk.out());

    let error = ProcessRunner
        .agent(&executor, &desk.request(&tree, &out), &Cancel::new())
        .unwrap_err();

    assert!(matches!(error, AgentError::InvalidRequest(_)), "{error:?}");
    assert!(
        error
            .to_string()
            .contains("TREADMILL_TEST_KEY_THAT_IS_NOT_SET"),
        "{error}"
    );
    assert!(!out.exists());
}

#[test]
fn a_call_the_model_wrote_badly_goes_back_to_it_as_an_error_it_can_mend() {
    let server = Server::start(vec![
        // Cut off in the middle, as small models do.
        calls_raw("write_file", r#"{"path": "new.txt", "content": "hel"#),
        // A function that does not exist.
        calls("create_file", &json!({"path": "new.txt"})),
        // A path that leads out of the tree.
        calls(
            "write_file",
            &json!({"path": "../new.txt", "content": "hello\n"}),
        ),
        calls(
            "write_file",
            &json!({"path": "new.txt", "content": "hello\n"}),
        ),
        finishes("Wrote new.txt."),
    ]);
    let desk = Desk::new();

    let outcome = desk.call(Desk::executor(&server.base_url, ""), &Cancel::new());

    assert_eq!(outcome.status, AgentStatus::Completed);
    assert_eq!(
        fs::read_to_string(desk.tree().join("new.txt")).unwrap(),
        "hello\n"
    );
    assert!(!desk.dir.path().join("new.txt").exists());
    let bodies = server.bodies();
    assert_eq!(bodies.len(), 5);
    let told = |body: &Value| {
        let messages = body["messages"].as_array().unwrap();
        let last = messages.last().unwrap();
        assert_eq!(last["role"], "tool");
        last["content"].as_str().unwrap().to_owned()
    };
    assert!(
        told(&bodies[1]).contains("not valid JSON"),
        "{}",
        told(&bodies[1])
    );
    assert!(
        told(&bodies[2]).contains("create_file"),
        "{}",
        told(&bodies[2])
    );
    assert!(told(&bodies[3]).contains(".."), "{}", told(&bodies[3]));
}

#[test]
fn an_answer_that_breaks_off_is_asked_for_again() {
    let whole = stream_lines("finish", &json!({"summary": "Done."}).to_string(), (10, 5));
    let half = &whole[..whole.len() / 2];
    let server = Server::start(vec![
        // The connection is lost in the middle of the stream.
        Play::Short(half.to_owned()),
        // The server hangs up before it says anything.
        Play::HangUp,
        // The stream ends in good order and without its last lines.
        Play::Answer(http("200 OK", &["Content-Type: text/event-stream"], half)),
        finishes("Done."),
    ]);
    let desk = Desk::new();

    let outcome = desk.call(Desk::executor(&server.base_url, ""), &Cancel::new());

    assert_eq!(outcome.status, AgentStatus::Completed);
    assert_eq!(outcome.usage.turns, Some(1));
    let bodies = server.bodies();
    assert_eq!(bodies.len(), 4);
    // Nothing of a broken answer is kept: every question is the first one.
    for body in &bodies {
        assert_eq!(body["messages"].as_array().unwrap().len(), 2);
    }
    let log = desk.record("stderr");
    assert!(log.contains("question 1: 2 messages"), "{log}");
    assert!(log.contains("stopped before it was finished"), "{log}");
    assert!(
        log.contains("ended as finished after 1 turns, 1 calls and 4 questions"),
        "{log}"
    );
}

#[test]
fn a_server_that_falls_silent_is_given_up_and_asked_again() {
    let server = Server::start(vec![Play::Silence, finishes("Done.")]);
    let desk = Desk::new();
    let started = Instant::now();

    let outcome = desk.call(
        // The time of the whole call is far away: it is the silence that
        // ends the first question.
        Desk::executor(
            &server.base_url,
            "idle_timeout = \"2s\"\ntimeout = \"40s\"\n",
        ),
        &Cancel::new(),
    );

    assert_eq!(outcome.status, AgentStatus::Completed);
    assert_eq!(server.bodies().len(), 2);
    assert!(started.elapsed() >= Duration::from_secs(2));
    assert!(started.elapsed() < Duration::from_secs(30));
    assert!(
        desk.record("stderr").contains("question 1: 2 messages"),
        "{}",
        desk.record("stderr")
    );
}

#[test]
fn an_answer_in_one_piece_may_take_longer_than_a_silence() {
    // (curl averages over some seconds, so it takes more than one.)
    // Nothing comes before the answer is whole, so the silence says
    // nothing about the server.
    let whole = json!({"choices": [{"index": 0, "finish_reason": "tool_calls", "message": {
        "role": "assistant", "content": null,
        "tool_calls": [{"id": "call_1", "type": "function",
            "function": {"name": "finish", "arguments": "{\"summary\": \"Done.\"}"}}]}}]});
    let server = Server::start(vec![Play::Late(
        Duration::from_secs(9),
        http(
            "200 OK",
            &["Content-Type: application/json"],
            &whole.to_string(),
        ),
    )]);
    let desk = Desk::new();
    let outcome = desk.call(
        Desk::executor(
            &server.base_url,
            "stream = false\nidle_timeout = \"1s\"\ntimeout = \"40s\"\n",
        ),
        &Cancel::new(),
    );
    assert_eq!(outcome.status, AgentStatus::Completed);
    assert_eq!(server.bodies().len(), 1);
}

#[test]
fn a_server_that_is_too_slow_for_the_call_ends_it_as_timed_out() {
    let late = |seconds| {
        Play::Late(
            Duration::from_secs(seconds),
            http("200 OK", &["Content-Type: text/event-stream"], ""),
        )
    };
    let server = Server::start(vec![late(6), late(6), late(6)]);
    let desk = Desk::new();
    let started = Instant::now();

    let outcome = desk.call(
        Desk::executor(&server.base_url, "timeout = \"2s\"\n"),
        &Cancel::new(),
    );

    assert_eq!(outcome.status, AgentStatus::TimedOut);
    assert_eq!(outcome.end, End::TimedOut);
    assert!(
        started.elapsed() < Duration::from_secs(6),
        "{:?}",
        started.elapsed()
    );
    assert!(desk.record("stderr").contains("ended as time_limit"));
}

#[test]
fn a_conversation_that_outgrew_the_context_ends_the_call_with_that_reason() {
    for error in [
        // As llama.cpp says it.
        json!({"code": 400, "type": "exceed_context_size_error",
               "message": "the request exceeds the available context size"}),
        // As OpenAI says it.
        json!({"code": "context_length_exceeded", "type": "invalid_request_error",
               "message": "too long"}),
    ] {
        let server = Server::start(vec![
            calls("read_file", &json!({"path": "notes.txt"})),
            refuses("400 Bad Request", &[], &error),
        ]);
        let desk = Desk::new();

        let outcome = desk.call(Desk::executor(&server.base_url, ""), &Cancel::new());

        assert!(
            failure(&outcome).contains("no longer fits the context"),
            "{outcome:?}"
        );
        assert_eq!(outcome.end, End::Exited { code: 1 });
        // Asking again with the same conversation would be pointless.
        assert_eq!(server.bodies().len(), 2);
        // What was spent before is still counted.
        assert_eq!(outcome.usage.tokens_in, Some(100));
    }
}

#[test]
fn a_server_that_reports_a_full_context_without_refusing_ends_the_call_too() {
    // Ollama cuts the conversation to fit and answers as if nothing had
    // happened. The count of the question is what gives it away.
    let body = format!(
        "{}data: [DONE]\n\n",
        stream_lines("read_file", r#"{"path": "notes.txt"}"#, (2048, 10))
    );
    let server = Server::start(vec![Play::Answer(http(
        "200 OK",
        &["Content-Type: text/event-stream"],
        &body,
    ))]);
    let desk = Desk::new();

    let outcome = desk.call(
        Desk::executor(&server.base_url, "context_window = 2048\n"),
        &Cancel::new(),
    );

    assert!(
        failure(&outcome).contains("no longer fits the context"),
        "{outcome:?}"
    );
    assert_eq!(server.bodies().len(), 1);
}

#[test]
fn a_server_that_keeps_saying_too_many_requests_makes_the_call_rate_limited() {
    let throttled = || {
        refuses(
            "429 Too Many Requests",
            &["Retry-After: 1"],
            &json!({"message": "slow down", "type": "rate_limit_error"}),
        )
    };
    let server = Server::start((0..6).map(|_| throttled()).collect());
    let desk = Desk::new();

    let outcome = desk.call(Desk::executor(&server.base_url, ""), &Cancel::new());

    let AgentStatus::RateLimited { until } = outcome.status else {
        panic!("{outcome:?}");
    };
    assert!(until.is_some());
    assert_eq!(server.bodies().len(), 6);
}

#[test]
fn a_server_that_refuses_for_good_is_not_asked_twice() {
    for (status, error, needle) in [
        (
            "401 Unauthorized",
            json!({"message": "no key was given", "type": "authentication_error"}),
            "no key was given",
        ),
        (
            "404 Not Found",
            json!({"message": "model 'stand-in' not found", "type": "not_found_error"}),
            "not found",
        ),
    ] {
        let server = Server::start(vec![refuses(status, &[], &error)]);
        let desk = Desk::new();

        let outcome = desk.call(Desk::executor(&server.base_url, ""), &Cancel::new());

        let (reason, answered) = unavailable(&outcome);
        assert!(!answered);
        assert!(reason.starts_with("the server refused"), "{reason}");
        assert!(reason.contains(needle), "{reason}");
        assert_eq!(server.bodies().len(), 1);
        assert_eq!(outcome.usage.turns, Some(0));
    }
}

#[test]
fn a_server_that_is_not_there_is_tried_a_few_times_and_then_given_up() {
    // A port nothing listens on: taken, and let go again.
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let desk = Desk::new();

    let outcome = desk.call(
        Desk::executor(&format!("http://127.0.0.1:{port}/v1"), ""),
        &Cancel::new(),
    );

    let (reason, answered) = unavailable(&outcome);
    assert!(!answered);
    assert!(reason.starts_with("the server gave no answer"), "{reason}");
    let log = desk.record("stderr");
    assert!(log.contains("question 6:"), "{log}");
    assert!(!log.contains("question 7:"), "{log}");
}

#[test]
fn a_server_that_goes_away_in_the_middle_is_told_apart() {
    // It answers once and then does not have the model any more.
    let server = Server::start(vec![
        calls("read_file", &json!({"path": "notes.txt"})),
        refuses(
            "404 Not Found",
            &[],
            &json!({"message": "model 'stand-in' not found", "type": "not_found_error"}),
        ),
    ]);
    let desk = Desk::new();
    let outcome = desk.call(Desk::executor(&server.base_url, ""), &Cancel::new());
    let (reason, answered) = unavailable(&outcome);
    assert!(answered, "{reason}");
    assert!(reason.contains("not found"), "{reason}");
}

#[test]
fn a_model_that_never_finishes_is_stopped_at_its_turns() {
    // It looks at a different part of the file every time, so that it is
    // not going in circles: only the limit ends it.
    let plays = (1..=5)
        .map(|line| {
            calls(
                "read_file",
                &json!({"path": "notes.txt", "start_line": line}),
            )
        })
        .collect();
    let server = Server::start(plays);
    let desk = Desk::new();

    let outcome = desk.call(
        Desk::executor(&server.base_url, "max_turns = 4\n"),
        &Cancel::new(),
    );

    assert!(failure(&outcome).contains("within 4 turns"), "{outcome:?}");
    assert_eq!(server.bodies().len(), 4);
    assert_eq!(outcome.usage.turns, Some(4));
}

#[test]
fn a_stop_ends_a_question_in_flight() {
    let server = Server::start(vec![Play::Silence]);
    let desk = Desk::new();
    let cancel = Cancel::new();
    let stopper = {
        let cancel = cancel.clone();
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(500));
            cancel.cancel();
        })
    };
    let started = Instant::now();

    let outcome = desk.call(Desk::executor(&server.base_url, ""), &cancel);

    stopper.join().unwrap();
    assert_eq!(outcome.status, AgentStatus::Cancelled);
    assert_eq!(outcome.end, End::Cancelled);
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "{:?}",
        started.elapsed()
    );
    assert!(desk.record("stderr").contains("ended as cancelled"));
}

#[test]
fn a_server_that_answers_in_one_piece_is_understood_as_well() {
    let whole = json!({
        "id": "c1", "object": "chat.completion", "model": "stand-in",
        "choices": [{"index": 0, "finish_reason": "tool_calls", "message": {
            "role": "assistant", "content": null,
            "tool_calls": [{"id": "call_1", "type": "function",
                "function": {"name": "finish", "arguments": "{\"summary\": \"Done.\"}"}}]}}],
        "usage": {"prompt_tokens": 40, "completion_tokens": 8, "total_tokens": 48}
    });
    for lines in ["stream = false\n", ""] {
        let server = Server::start(vec![Play::Answer(http(
            "200 OK",
            &["Content-Type: application/json"],
            &whole.to_string(),
        ))]);
        let desk = Desk::new();

        let outcome = desk.call(Desk::executor(&server.base_url, lines), &Cancel::new());

        assert_eq!(outcome.status, AgentStatus::Completed, "{lines:?}");
        assert_eq!(outcome.usage.tokens_in, Some(40));
        let asked_for_a_stream = server.bodies()[0]["stream"].as_bool().unwrap_or(false);
        assert_eq!(asked_for_a_stream, lines.is_empty());
    }
}

#[test]
fn a_conversation_the_server_refuses_as_too_long_is_shortened_and_goes_on() {
    let too_long = json!({"code": 400, "type": "exceed_context_size_error",
                          "message": "the request exceeds the available context size"});
    let server = Server::start(vec![
        calls("read_file", &json!({"path": "long.txt"})),
        calls("read_file", &json!({"path": "long.txt", "start_line": 2})),
        calls("read_file", &json!({"path": "notes.txt"})),
        refuses("400 Bad Request", &[], &too_long),
        finishes("Read it all."),
    ]);
    let desk = Desk::new();
    fs::write(
        desk.tree().join("long.txt"),
        format!("{}\n{}\n", "a".repeat(900), "b".repeat(900)),
    )
    .unwrap();

    let outcome = desk.call(Desk::executor(&server.base_url, ""), &Cancel::new());

    assert_eq!(outcome.status, AgentStatus::Completed);
    let bodies = server.bodies();
    assert_eq!(bodies.len(), 5);
    let results = |body: &Value| -> Vec<String> {
        body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|message| message["role"] == "tool")
            .map(|message| message["content"].as_str().unwrap().to_owned())
            .collect()
    };
    // What was refused had all three results in it.
    let refused = results(&bodies[3]);
    assert!(refused[0].contains(&"a".repeat(900)) && refused[1].contains(&"b".repeat(900)));
    // What was sent instead has notes for the old ones and the latest whole.
    let sent_again = results(&bodies[4]);
    assert!(
        sent_again[0].starts_with("[removed to make room"),
        "{sent_again:?}"
    );
    assert!(
        sent_again[1].starts_with("[removed to make room"),
        "{sent_again:?}"
    );
    assert_eq!(sent_again[2], refused[2]);
    assert!(
        desk.record("stderr").contains("with room made 1 times"),
        "{}",
        desk.record("stderr")
    );
    // The record keeps the conversation as the model last saw it.
    assert!(desk.record("stdout").contains("[removed to make room"));
}

#[test]
fn a_preset_names_the_server_and_the_instructions_can_be_spelled_out() {
    let server = Server::start(vec![finishes("Nothing to do."), finishes("Nothing to do.")]);
    let desk = Desk::new();
    let system = |server: &Server| {
        server.bodies()[0]["messages"][0]["content"]
            .as_str()
            .unwrap()
            .to_owned()
    };

    let outcome = desk.call(Desk::executor(&server.base_url, ""), &Cancel::new());
    assert_eq!(outcome.status, AgentStatus::Completed);
    let short = system(&server);
    assert!(!short.contains("Follow these steps"), "{short}");

    // The preset brings the kind and an address; the table changes the
    // address to the stand-in's and asks for the long instructions.
    let text = format!(
        "version = 1\n[campaign]\nname = \"t\"\n[executor.local]\npreset = \"llama-cpp\"\n\
         base_url = \"{}\"\nmodel = \"stand-in\"\ninstructions = \"detailed\"\n",
        server.base_url
    );
    let config = Config::from_toml_str(&text).unwrap_or_else(|error| panic!("{error}"));
    let outcome = desk.call(config.executors[0].clone(), &Cancel::new());
    assert_eq!(outcome.status, AgentStatus::Completed);
    let detailed = system(&server);
    assert!(detailed.starts_with(&short), "{detailed}");
    assert!(detailed.contains("Follow these steps"), "{detailed}");
}

#[test]
fn what_a_model_asks_to_run_is_run_inside_the_confinement_of_the_call() {
    // Needs bubblewrap. Where it does not run this says so and passes,
    // unless `TREADMILL_REQUIRE_BWRAP` is set.
    let desk = Desk::new();
    let (tree, out) = (desk.tree(), desk.out());
    let sandbox = Sandbox::Bwrap(treadmill_proc::Bwrap::default());
    fs::create_dir_all(&out).unwrap();
    if let Err(why) = treadmill_engine::sandbox::check(&sandbox, &tree, &out, &Cancel::new()) {
        assert!(
            std::env::var_os("TREADMILL_REQUIRE_BWRAP").is_none(),
            "bubblewrap is required here and does not run: {why}"
        );
        eprintln!("skipped: bubblewrap does not run here: {why}");
        return;
    }
    // Next to the tree, in a directory the confinement empties.
    let secret = desk.dir.path().join("secret");
    fs::write(&secret, "the key of the user\n").unwrap();

    let server = Server::start(vec![
        calls(
            "run",
            &json!({"command": format!("cat {}", secret.display())}),
        ),
        calls("run", &json!({"command": "cat notes.txt"})),
        finishes("Looked around."),
    ]);
    let executor = Desk::executor(&server.base_url, "run_allow = [\"cat\"]\n");
    let request = AgentRequest {
        sandbox: &sandbox,
        ..desk.request(&tree, &out)
    };
    let outcome = ProcessRunner
        .agent(&executor, &request, &Cancel::new())
        .unwrap();
    assert_eq!(outcome.status, AgentStatus::Completed, "{outcome:?}");

    // What went back to the model: the first program found nothing, the
    // second read the tree.
    let said = server.bodies()[2]["messages"].to_string();
    assert!(!said.contains("the key of the user"), "{said}");
    assert!(said.contains("exit code 1"), "{said}");
    assert!(said.contains("one\\ntwo"), "{said}");
    // And nothing of it is in the record of the call either.
    assert!(!desk.record("stdout").contains("the key of the user"));
}

#[test]
fn what_a_model_asks_to_run_gets_the_time_and_the_variables_the_campaign_gives_it() {
    let desk = Desk::new();
    let server = Server::start(vec![
        // Cargo sets both for its tests.
        calls("run", &json!({"command": "printenv CARGO_PKG_NAME"})),
        calls("run", &json!({"command": "printenv CARGO_PKG_VERSION"})),
        calls("run", &json!({"command": "sleep 30"})),
        finishes("Looked around."),
    ]);
    let executor = Desk::executor(
        &server.base_url,
        "run_allow = [\"printenv\", \"sleep\"]\nrun_timeout = \"1s\"\n\
         env_allow = [\"CARGO_PKG_NAME\"]\n",
    );
    let started = Instant::now();
    let outcome = desk.call(executor, &Cancel::new());
    assert_eq!(outcome.status, AgentStatus::Completed, "{outcome:?}");
    assert!(started.elapsed() < Duration::from_secs(20));

    let bodies = server.bodies();
    let answer = |question: usize| {
        let messages = bodies[question]["messages"].as_array().unwrap();
        messages.last().unwrap()["content"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    assert!(answer(1).contains("treadmill-engine"), "{}", answer(1));
    assert!(answer(2).contains("exit code 1"), "{}", answer(2));
    assert!(
        answer(3).contains("it ran longer than 1 seconds"),
        "{}",
        answer(3)
    );
    // The model knows beforehand how long it has.
    assert!(
        bodies[0]["tools"]
            .to_string()
            .contains("runs longer than 1 seconds is stopped"),
        "{}",
        bodies[0]["tools"]
    );
}
