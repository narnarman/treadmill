//! The executor that needs no agent program: the engine's own agent, asking
//! a model on a server that speaks the chat API of OpenAI.
//!
//! [`ApiExecutor`] puts the parts together. The [`session`]
//! is the loop, the [`tools`](crate::tools) are what the model can do in
//! the working tree, [`chat`](crate::chat) reads what the server says, and
//! a [`Wire`] carries one request there and the answer back. This crate
//! does not know how: whoever builds the executor brings the wire. The
//! engine's is `curl`; a test's can be a list of prepared answers.
//!
//! # The record of a call
//!
//! A call leaves the same files as a call of an agent program, under the
//! same names, so that whoever looks for the record finds it:
//!
//! * `<phase>.<attempt>.prompt.md`: the task as it was given.
//! * `<phase>.<attempt>.stderr`: one line per question to the server, as it
//!   happens. This is where to look while a call is running.
//! * `<phase>.<attempt>.stdout`: the whole conversation, one message per
//!   line as JSON, written when the call has ended.
//!
//! # What a call can end as
//!
//! `finish` called by the model is [`AgentStatus::Completed`], and says as
//! little about the work as an exit code of 0. The time of the call running
//! out is [`AgentStatus::TimedOut`]. A server that keeps answering "too
//! many requests" is [`AgentStatus::RateLimited`], with the time it named.
//! A server that is not there, keeps failing, or knows neither the key nor
//! the model is [`AgentStatus::Unavailable`]. Everything else (the turns or
//! tokens used up, a model going in circles, a conversation that outgrew
//! the context or that the server rejects) is [`AgentStatus::Failed`]. Both
//! carry the reason in one line.

use std::fs::{File, OpenOptions};
use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::Path;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use treadmill_core::{ApiConfig, ExecutorConfig, Instructions, Timestamp};
use treadmill_proc::{Cancel, End};

use crate::chat::{
    ApiError, ApiErrorKind, ChatRequest, Finish, ReplyError, classify, parse_stream,
};
use crate::command::{
    final_message, invalid, io_error, one_line, place, set_earlier_aside, write_private,
};
use crate::session::{self, Asked, Limits, Model, Opening, Session, Stop, Stuck, WallClock};
use crate::tools::{ToolLimits, Toolbox};
use crate::{
    AgentError, AgentFiles, AgentOutcome, AgentRequest, AgentStatus, AgentUsage, Executor,
};

/// Largest answer to one question that is accepted, in bytes. A stream
/// carries every token in a line of its own, so this is far more than the
/// text it amounts to.
pub const MAX_ANSWER_BYTES: u64 = 64 * 1024 * 1024;

/// What the model is told before the task. Short on purpose: every token
/// of it is sent again with every question.
pub const SYSTEM_PROMPT: &str = "You are a software agent. You work in a directory of files, \
     through the functions you are given, and nobody answers questions while you work.\n\
     \n\
     Work in small steps: look at the files before you change them, make the change, then \
     check it. Paths are relative to the working directory. Answer every turn by calling a \
     function. When the task is done, or when you are sure it cannot be done, call `finish` \
     with a short summary of what you did and what is left.";

/// What a model that asked for it is told on top of [`SYSTEM_PROMPT`]: the
/// same way of working, one step to a line. Small models follow a list
/// better than a paragraph.
pub const DETAILED_STEPS: &str = "\n\nFollow these steps:\n\
     1. Read the task. Use `list_dir` and `search` to find the files it is about.\n\
     2. Read a file with `read_file` before you change it.\n\
     3. Change one thing at a time, with `edit_file` for a part of a file and `write_file` for \
     a new file. In `edit_file`, `old_text` must be copied exactly from the file.\n\
     4. If a call fails, read the error and correct the call. Do not repeat a call that \
     failed.\n\
     5. Call exactly one function in every answer, with its arguments as one JSON object.\n\
     6. When the task is done, call `finish`. Do not go on working after that.";

/// One request to the server.
#[derive(Clone, Copy)]
pub struct WireCall<'a> {
    /// The whole address.
    pub url: &'a str,
    /// The key, for a server that asks for one. Sent as a bearer token.
    pub key: Option<&'a str>,
    /// What is sent: one JSON document.
    pub body: &'a [u8],
    /// Longest time for the request, answer included.
    pub timeout: Duration,
    /// Longest silence of the server before the request is given up.
    pub stall: Option<Duration>,
    /// Whether plain `http` to another machine is accepted.
    pub plain_http: bool,
    /// Largest answer that is accepted, in bytes.
    pub max_answer_bytes: u64,
    /// A directory for the files of the request in flight.
    pub scratch: &'a Path,
}

impl std::fmt::Debug for WireCall<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Without the key and without the conversation.
        f.debug_struct("WireCall")
            .field("url", &self.url)
            .field("key", &self.key.map(|_| "<hidden>"))
            .field("body_bytes", &self.body.len())
            .field("timeout", &self.timeout)
            .field("stall", &self.stall)
            .finish_non_exhaustive()
    }
}

/// What came back. Any status is an answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WireAnswer {
    /// The status code.
    pub status: u16,
    /// The `Retry-After` header, when there was one.
    pub retry_after: Option<String>,
    /// The content.
    pub body: Vec<u8>,
}

/// No answer came.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WireError {
    /// The engine was asked to stop meanwhile.
    Cancelled,
    /// The request cannot be sent as it is. Asking again changes nothing.
    Invalid(String),
    /// The server was not reached, the answer broke off, or it took too
    /// long.
    Unreachable(String),
}

/// Carries requests to a server.
pub trait Wire: Send + Sync {
    /// Sends one request and waits for the whole answer.
    ///
    /// # Errors
    ///
    /// Returns a [`WireError`] when no answer came.
    fn post(&self, call: &WireCall<'_>, cancel: &Cancel) -> Result<WireAnswer, WireError>;
}

/// A file that lines are added to as things happen. A line that cannot be
/// written is lost and nothing else: the record must not stop the work.
struct Log(Option<File>);

impl Log {
    fn line(&mut self, text: &str) {
        if let Some(file) = &mut self.0 {
            let _ = writeln!(file, "{}", one_line(text, 600));
        }
    }
}

/// The model behind a [`Wire`].
struct WireModel<'a> {
    wire: &'a dyn Wire,
    url: String,
    key: Option<&'a str>,
    stall: Option<Duration>,
    plain_http: bool,
    scratch: &'a Path,
    log: Log,
    asks: u32,
    /// Set when the request cannot be sent at all.
    invalid: Option<String>,
}

impl Model for WireModel<'_> {
    fn ask(&mut self, request: &ChatRequest, time_left: Duration, cancel: &Cancel) -> Asked {
        self.asks = self.asks.saturating_add(1);
        let body = request.to_json().to_string();
        let started = Instant::now();
        let call = WireCall {
            url: &self.url,
            key: self.key,
            body: body.as_bytes(),
            timeout: time_left.max(Duration::from_secs(1)),
            stall: self.stall,
            plain_http: self.plain_http,
            max_answer_bytes: MAX_ANSWER_BYTES,
            scratch: self.scratch,
        };
        let asked = match self.wire.post(&call, cancel) {
            Err(WireError::Cancelled) => Asked::Cancelled,
            Err(WireError::Invalid(reason)) => {
                // Asking again would fail the same way, so this is a
                // refusal and not a failure to try again after.
                self.invalid = Some(reason.clone());
                Asked::Refused(ApiError {
                    kind: ApiErrorKind::Rejected,
                    status: 0,
                    message: reason,
                    retry_after_secs: None,
                })
            }
            Err(WireError::Unreachable(reason)) => Asked::Failed(reason),
            Ok(answer) if (200..300).contains(&answer.status) => {
                // An answer in one piece is read here as well: there are
                // servers that send one whatever the request says, and the
                // reader of streams tells the two apart by their shape.
                let parsed = parse_stream(&answer.body);
                match parsed {
                    Ok(reply) => Asked::Reply(reply),
                    Err(ReplyError::Cut { .. }) => Asked::Cut,
                    Err(ReplyError::Refused(error)) => Asked::Refused(error),
                    Err(error @ ReplyError::Malformed(_)) => Asked::Failed(error.to_string()),
                }
            }
            Ok(answer) => Asked::Refused(classify(
                answer.status,
                answer.retry_after.as_deref(),
                &answer.body,
            )),
        };

        // What the server says goes on record. Some repeat the key they
        // refuse.
        let hidden = |text: String| match self.key {
            Some(key) if !key.is_empty() => text.replace(key, "<the key>"),
            _ => text,
        };
        let asked = match asked {
            Asked::Refused(error) => Asked::Refused(ApiError {
                message: hidden(error.message),
                ..error
            }),
            Asked::Failed(reason) => Asked::Failed(hidden(reason)),
            other => other,
        };

        let took = started.elapsed().as_secs_f64();
        let said = match &asked {
            Asked::Reply(reply) => {
                let calls: Vec<&str> = reply
                    .tool_calls
                    .iter()
                    .map(|call| call.name.as_str())
                    .collect();
                let tokens = reply.usage.map_or_else(String::new, |usage| {
                    let cached = usage
                        .cached
                        .map_or_else(String::new, |cached| format!(" ({cached} cached)"));
                    format!(
                        ", {} tokens in{cached} and {} out",
                        usage.prompt, usage.completion
                    )
                });
                // What it thought is not kept. That it did explains where
                // the time and the tokens went.
                let thought = if reply.thinking_bytes == 0 {
                    String::new()
                } else {
                    format!(", {} bytes of thinking", reply.thinking_bytes)
                };
                let ended = match &reply.finish {
                    Finish::Length => ", cut off at the limit on one answer".to_owned(),
                    Finish::Other(reason) => format!(", ended as {reason:?}"),
                    Finish::Missing => ", ended without a reason".to_owned(),
                    Finish::Stop | Finish::ToolCalls => String::new(),
                };
                if calls.is_empty() {
                    format!("an answer without a call{tokens}{thought}{ended}")
                } else {
                    format!("calls {}{tokens}{thought}{ended}", calls.join(", "))
                }
            }
            Asked::Cut => "the answer stopped before it was finished".to_owned(),
            Asked::Refused(error) => format!("refused: {error}"),
            Asked::Failed(reason) => format!("failed: {reason}"),
            Asked::Cancelled => "stopped: the engine was asked to stop".to_owned(),
        };
        self.log.line(&format!(
            "question {}: {} messages, {} bytes, {took:.1}s: {said}",
            self.asks,
            request.messages.len(),
            body.len()
        ));
        asked
    }
}

/// An executor of `kind = "openai-compat"`.
pub struct ApiExecutor<'a> {
    config: ExecutorConfig,
    wire: &'a dyn Wire,
    key: Option<String>,
    first_wait: Duration,
}

impl std::fmt::Debug for ApiExecutor<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ApiExecutor")
            .field("config", &self.config)
            .field("key", &self.key.as_ref().map(|_| "<hidden>"))
            .finish_non_exhaustive()
    }
}

impl<'a> ApiExecutor<'a> {
    /// An executor for `config`, which must be of the kind with a server
    /// ([`ExecutorConfig::api`]). `key` is the value of the variable the
    /// configuration names, when it names one.
    #[must_use]
    pub fn new(config: ExecutorConfig, wire: &'a dyn Wire, key: Option<String>) -> Self {
        Self {
            config,
            wire,
            key,
            first_wait: Limits::default().first_wait,
        }
    }

    /// Sets the first wait after a failed attempt to reach the server.
    /// Tests use a short one.
    #[must_use]
    pub const fn with_first_wait(mut self, first_wait: Duration) -> Self {
        self.first_wait = first_wait;
        self
    }

    /// The configuration this executor was made from.
    #[must_use]
    pub const fn config(&self) -> &ExecutorConfig {
        &self.config
    }
}

/// How a session's end reads as the end of a call.
fn status_of(
    stop: &Stop,
    turns: u32,
    api: &ApiConfig,
    invalid: Option<&str>,
) -> (AgentStatus, End) {
    let failed = |reason: String| {
        (
            AgentStatus::Failed {
                reason: one_line(&reason, 300),
            },
            End::Exited { code: 1 },
        )
    };
    let unavailable = |reason: String| {
        (
            AgentStatus::Unavailable {
                reason: one_line(&reason, 300),
                answered: turns > 0,
            },
            End::Exited { code: 1 },
        )
    };
    if let Some(reason) = invalid {
        return failed(format!("the server cannot be asked: {reason}"));
    }
    match stop {
        Stop::Finished(_) => (AgentStatus::Completed, End::Exited { code: 0 }),
        Stop::TimeLimit => (AgentStatus::TimedOut, End::TimedOut),
        Stop::Cancelled => (AgentStatus::Cancelled, End::Cancelled),
        Stop::RateLimited { retry_after_secs } => {
            let until = retry_after_secs.and_then(|seconds| {
                let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?;
                let micros = i64::try_from(now.as_micros()).ok()?;
                Timestamp::from_micros(micros)?.checked_add(Duration::from_secs(seconds))
            });
            (AgentStatus::RateLimited { until }, End::Exited { code: 1 })
        }
        Stop::TurnLimit => failed(format!(
            "the model did not call finish within {} turns",
            api.max_turns
        )),
        Stop::TokenLimit => failed(format!(
            "the call used more than {} new tokens",
            api.max_tokens
        )),
        Stop::Stuck(stuck) => failed(format!(
            "the model went in circles: {}",
            match stuck {
                Stuck::SameCall => "it made the same call again and again",
                Stuck::SameError => "it ran into the same error again and again",
                Stuck::BackAndForth => "it went back and forth between two calls",
                Stuck::NoCalls => "it kept answering without calling a function",
                Stuck::CutOff =>
                    "its answers kept reaching the limit on one answer (max_answer_tokens, or \
                     the server's own) before it made a call",
            }
        )),
        Stop::ContextFull => failed(
            "the conversation no longer fits the context of the model; a larger \
             context_window on the server, or a smaller task, is needed"
                .to_owned(),
        ),
        Stop::Unreachable(reason) => unavailable(format!("the server gave no answer: {reason}")),
        Stop::Refused(error)
            if matches!(
                error.kind,
                ApiErrorKind::Unauthorized | ApiErrorKind::NotFound
            ) =>
        {
            unavailable(format!("the server refused: {error}"))
        }
        Stop::Refused(error) => failed(format!("the server refused: {error}")),
    }
}

impl Executor for ApiExecutor<'_> {
    fn name(&self) -> &str {
        &self.config.name
    }

    fn run(&self, request: &AgentRequest<'_>, cancel: &Cancel) -> Result<AgentOutcome, AgentError> {
        let config = &self.config;
        let Some(api) = &config.api else {
            return Err(invalid(format!(
                "the executor {} names no server to ask",
                config.name
            )));
        };
        if request.prompt.trim().is_empty() {
            return Err(invalid("the prompt is empty".to_owned()));
        }
        let timeout = match request.time_left {
            Some(left) if left.is_zero() => {
                return Err(invalid("there is no time left for the call".to_owned()));
            }
            Some(left) => config.timeout.min(left),
            None => config.timeout,
        };
        let (workdir, out_dir) = place(request)?;

        let stem = format!("{}.{}", request.phase, request.attempt);
        let file = |kind: &str| out_dir.join(format!("{stem}.{kind}"));
        let files = AgentFiles {
            prompt: file("prompt.md"),
            stdout: file("stdout"),
            stderr: file("stderr"),
            last_message: None,
        };
        set_earlier_aside(&out_dir, &stem);
        write_private(&files.prompt, request.prompt.as_bytes())
            .map_err(io_error("cannot write", &files.prompt))?;
        for path in [&files.stdout, &files.stderr] {
            write_private(path, b"").map_err(io_error("cannot write", path))?;
        }
        let tool_scratch = file("scratch");
        let wire_scratch = file("http");
        let hands = Toolbox::new(
            &workdir,
            &tool_scratch,
            ToolLimits {
                run_timeout: api.run_timeout,
                ..ToolLimits::default()
            },
            api.run_allow.clone(),
        )
        .map_err(io_error("cannot prepare the tools in", &workdir))?
        .seeing(config.env_allow.clone())
        .confined(request.sandbox.clone());

        let log = OpenOptions::new()
            .append(true)
            .mode(0o600)
            .open(&files.stderr)
            .ok();
        let mut model = WireModel {
            wire: self.wire,
            url: api.chat_url(),
            key: self.key.as_deref(),
            // An answer in one piece is silent until it is whole.
            stall: config.idle_timeout.filter(|_| api.stream),
            plain_http: api.allow_plain_http,
            scratch: &wire_scratch,
            log: Log(log),
            asks: 0,
            invalid: None,
        };
        model.log.line(&format!(
            "asking {} at {} for at most {} turns and {}s",
            api.model,
            api.base_url,
            api.max_turns,
            timeout.as_secs()
        ));
        let limits = Limits {
            max_turns: api.max_turns,
            max_tokens: api.max_tokens,
            max_time: timeout,
            context_window: api.context_window,
            max_answer_tokens: api.max_answer_tokens,
            temperature: api.temperature(),
            stream: api.stream,
            first_wait: self.first_wait,
            ..Limits::default()
        };
        let system = match api.instructions {
            Instructions::Short => SYSTEM_PROMPT.to_owned(),
            Instructions::Detailed => format!("{SYSTEM_PROMPT}{DETAILED_STEPS}"),
        };
        let opening = Opening {
            model: &api.model,
            system: &system,
            prompt: request.prompt,
        };

        let clock = WallClock::start();
        let started = Instant::now();
        let session = session::run(&opening, &mut model, &hands, &limits, &clock, cancel);
        let duration = started.elapsed();

        // From here on the call has happened and has to be accounted for:
        // nothing below returns an error.
        let (status, end) = status_of(&session.stop, session.turns, api, model.invalid.as_deref());
        model.log.line(&format!(
            "ended as {} after {} turns, {} calls and {} questions, with room made {} times: {}",
            session.stop.name(),
            session.turns,
            session.calls,
            session.asks,
            session.compactions,
            status.name()
        ));
        let output_bytes = write_transcript(&files.stdout, &session);
        // What the two directories held was for requests and commands in
        // flight. Nothing is in flight now.
        let _ = std::fs::remove_dir_all(&tool_scratch);
        let _ = std::fs::remove_dir_all(&wire_scratch);

        let last_words = match &session.stop {
            Stop::Finished(summary) if !summary.trim().is_empty() => Some(summary.as_str()),
            _ => session.final_message(),
        };
        let usage = AgentUsage {
            tokens_in: session.usage.map(|usage| usage.prompt),
            tokens_out: session.usage.map(|usage| usage.completion),
            cached_tokens_in: session.usage.and_then(|usage| usage.cached),
            cost_micros: None,
            cost_is_estimate: false,
            turns: Some(u64::from(session.turns)),
        };
        Ok(AgentOutcome {
            status,
            usage,
            duration,
            end,
            final_message: last_words.and_then(|text| final_message(text.as_bytes())),
            files,
            output_bytes,
            leftover: false,
        })
    }
}

/// Writes the conversation, one message per line, and says how many bytes
/// that was. A conversation that cannot be written is not: the call is
/// reported all the same.
fn write_transcript(path: &Path, session: &Session) -> u64 {
    let mut text = String::new();
    for message in &session.messages {
        text.push_str(&message.to_json().to_string());
        text.push('\n');
    }
    let _ = write_private(path, text.as_bytes());
    text.len() as u64
}
