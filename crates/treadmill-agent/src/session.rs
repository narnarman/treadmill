//! One conversation with a model, from the prompt to the end.
//!
//! A model that is talked to directly does its work in turns: it is asked,
//! it answers with calls of functions ([`tools`](crate::tools)), the
//! results go back to it, and it is asked again. [`run`] is that loop. It
//! knows no server and no file: the model is whatever answers
//! [`Model::ask`], the functions whatever answers [`Hands::call`], and time
//! is what a [`Clock`] says. That is what lets the tests play any model
//! against it, including one that never stops.
//!
//! # Every way out
//!
//! The loop ends, and [`Stop`] says how. It cannot go on for ever:
//!
//! * Every pass through it either counts a turn or counts a failed attempt
//!   to get an answer. Turns have an upper limit ([`Limits::max_turns`]),
//!   and so have the failed attempts in a row
//!   ([`Limits::max_failures`]). A session of `t` turns and `f` failures
//!   asks the model at most `(t + 1) * (f + 1)` times.
//! * Time and tokens are checked before every question.
//! * A model that goes in circles is told so once, and stopped the second
//!   time ([`Stuck`]). The idea of watching the last steps for a few plain
//!   patterns is the stuck detector of OpenHands; the code is not.
//!
//! # What is not done here
//!
//! Nothing is judged. `Stop::Finished` means the model said it was done,
//! which is what an exit code of 0 means for a command-line agent: the
//! engine looks at the working tree and the gates.

use std::time::Duration;

use serde_json::Value;
use treadmill_proc::Cancel;

use crate::chat::{
    ApiError, ApiErrorKind, ChatRequest, Finish, Message, Reply, TokenUsage, ToolSpec,
    parse_arguments,
};
use crate::tools::{ToolOutcome, Toolbox};

/// What came of asking the model once.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Asked {
    /// An answer.
    Reply(Reply),
    /// The answer broke off: the connection was lost, or the time for the
    /// request ran out. What had arrived is not used.
    Cut,
    /// The server refused.
    Refused(ApiError),
    /// There was no server to talk to, or what it sent was no answer.
    Failed(String),
    /// The engine was asked to stop.
    Cancelled,
}

/// Something that continues a conversation.
pub trait Model {
    /// Asks for the next message. `time_left` is how long the session may
    /// still take; a request must not outlast it.
    fn ask(&mut self, request: &ChatRequest, time_left: Duration, cancel: &Cancel) -> Asked;
}

/// The functions the model may call.
pub trait Hands {
    /// The functions, as they are described to the model.
    fn specs(&self) -> Vec<ToolSpec>;
    /// Carries out one call. `time_left` is how long the session may
    /// still take; a call that can take long must not outlast it.
    fn call(
        &self,
        name: &str,
        arguments: &serde_json::Map<String, Value>,
        time_left: Duration,
        cancel: &Cancel,
    ) -> ToolOutcome;
}

impl Hands for Toolbox {
    fn specs(&self) -> Vec<ToolSpec> {
        Self::specs(self)
    }

    fn call(
        &self,
        name: &str,
        arguments: &serde_json::Map<String, Value>,
        time_left: Duration,
        cancel: &Cancel,
    ) -> ToolOutcome {
        self.call_within(name, arguments, time_left, cancel)
    }
}

/// Time, as the session sees it.
pub trait Clock {
    /// How long the session has been going.
    fn elapsed(&self) -> Duration;
    /// Waits, unless the engine is asked to stop meanwhile.
    fn sleep(&self, duration: Duration, cancel: &Cancel);
}

/// The real time.
#[derive(Debug)]
pub struct WallClock(std::time::Instant);

impl WallClock {
    /// A clock that starts now.
    #[must_use]
    pub fn start() -> Self {
        Self(std::time::Instant::now())
    }
}

impl Clock for WallClock {
    fn elapsed(&self) -> Duration {
        self.0.elapsed()
    }

    fn sleep(&self, duration: Duration, cancel: &Cancel) {
        let until = std::time::Instant::now() + duration;
        while !cancel.is_cancelled() {
            let left = until.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                break;
            }
            std::thread::sleep(left.min(Duration::from_millis(100)));
        }
    }
}

/// The bounds of one session.
#[derive(Clone, Debug, PartialEq)]
pub struct Limits {
    /// Most answers the model gives.
    pub max_turns: u32,
    /// Most tokens over all turns, as far as the server reports them: what
    /// was sent and was new to the server, and what was received. Every
    /// question sends the whole conversation again; what the server says
    /// it had from before does not count. A server that does not say so
    /// has all of it counted, and one that reports no tokens is bounded by
    /// turns and time only.
    pub max_tokens: u64,
    /// Longest time from the first question to the end.
    pub max_time: Duration,
    /// Most failed attempts in a row to get an answer, before the session
    /// gives the model up as unreachable.
    pub max_failures: u32,
    /// How often in a row the same thing may happen before the model is
    /// told that it goes in circles. At least 2.
    pub repeat_threshold: u32,
    /// The size of the model's context in tokens, when known. A question
    /// the server counted at this size or more did not fit: the server
    /// dropped part of it, whether it said so or not.
    pub context_window: Option<u64>,
    /// Most tokens of one answer.
    pub max_answer_tokens: Option<u32>,
    /// See [`ChatRequest::temperature`].
    pub temperature: Option<f64>,
    /// Whether answers are asked for as streams.
    pub stream: bool,
    /// The first wait after a failed attempt. It doubles with every
    /// further one, up to a minute.
    pub first_wait: Duration,
    /// How full the context may get, in hundredths of
    /// [`Limits::context_window`], before old results are taken out of the
    /// conversation ([`compact`]). 100 or more switches that off.
    pub compact_percent: u8,
    /// How many of the latest results of calls are never taken out.
    pub keep_results: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_turns: 60,
            max_tokens: 2_000_000,
            max_time: Duration::from_secs(30 * 60),
            max_failures: 5,
            repeat_threshold: 3,
            context_window: None,
            max_answer_tokens: None,
            temperature: None,
            stream: true,
            first_wait: Duration::from_secs(2),
            compact_percent: 70,
            keep_results: 4,
        }
    }
}

/// The longest wait between two attempts.
const MAX_WAIT: Duration = Duration::from_secs(60);

/// A circle the model went in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stuck {
    /// The same call with the same result, again and again.
    SameCall,
    /// Different calls that fail in the same way, again and again.
    SameError,
    /// Two steps taking turns: this, that, this, that.
    BackAndForth,
    /// Answers without any call.
    NoCalls,
    /// Answers that reached the limit on one answer before there was a
    /// call in them.
    CutOff,
}

impl Stuck {
    /// What the model is told.
    fn warning(self) -> &'static str {
        match self {
            Self::SameCall => {
                "You have made the same call several times and got the same result each time. \
                 Repeating it will not change the result. Do something different, or call \
                 `finish` if the work is done."
            }
            Self::SameError => {
                "Your last calls all failed with the same error. Read the error, and change \
                 what you do: a different function, different arguments, or `finish`."
            }
            Self::BackAndForth => {
                "You are going back and forth between the same two steps without getting \
                 anywhere. Decide for one way, or call `finish` if the work is done."
            }
            Self::NoCalls => {
                "You answered without calling a function. Nothing you write here changes the \
                 repository: only function calls do. Call a function to go on, or call \
                 `finish` if the work is done."
            }
            Self::CutOff => {
                "Your answer was cut off: it reached the most tokens one answer may have \
                 before it made a complete function call. Everything you write counts, your \
                 thinking included. Nothing of that answer was carried out. Think briefly, \
                 and make one small function call now: write a long file in several parts."
            }
        }
    }

    /// A stable lowercase name.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::SameCall => "same_call",
            Self::SameError => "same_error",
            Self::BackAndForth => "back_and_forth",
            Self::NoCalls => "no_calls",
            Self::CutOff => "cut_off",
        }
    }
}

/// How a session ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Stop {
    /// The model called `finish`. The text is its summary.
    Finished(String),
    /// [`Limits::max_turns`] answers were given.
    TurnLimit,
    /// [`Limits::max_tokens`] were used.
    TokenLimit,
    /// [`Limits::max_time`] passed.
    TimeLimit,
    /// The model went in circles, was told, and did it again.
    Stuck(Stuck),
    /// The conversation no longer fits into the model's context.
    ContextFull,
    /// The server asks to wait, and waiting inside the session did not
    /// help. `retry_after_secs` is what it last asked for.
    RateLimited {
        /// Seconds the server asked to wait.
        retry_after_secs: Option<u64>,
    },
    /// No answer could be got: the server is not there, keeps failing, or
    /// keeps sending what is no answer. The text is the last reason.
    Unreachable(String),
    /// The server will not take the requests, and waiting does not help:
    /// a wrong key, a model it does not have, a request it rejects.
    Refused(ApiError),
    /// The engine was asked to stop.
    Cancelled,
}

impl Stop {
    /// A stable lowercase name.
    #[must_use]
    pub const fn name(&self) -> &'static str {
        match self {
            Self::Finished(_) => "finished",
            Self::TurnLimit => "turn_limit",
            Self::TokenLimit => "token_limit",
            Self::TimeLimit => "time_limit",
            Self::Stuck(_) => "stuck",
            Self::ContextFull => "context_full",
            Self::RateLimited { .. } => "rate_limited",
            Self::Unreachable(_) => "unreachable",
            Self::Refused(_) => "refused",
            Self::Cancelled => "cancelled",
        }
    }
}

/// The record of one session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Session {
    /// How it ended.
    pub stop: Stop,
    /// How many answers the model gave.
    pub turns: u32,
    /// How many calls were carried out.
    pub calls: u32,
    /// How often the model was asked, the failed attempts included.
    pub asks: u32,
    /// The tokens the server reported, summed over the turns. `None` when
    /// it reported none at all.
    pub usage: Option<TokenUsage>,
    /// The whole conversation, for the record.
    pub messages: Vec<Message>,
    /// Whether the model was told once that it goes in circles.
    pub warned: bool,
    /// How often old results were taken out of the conversation to make
    /// room.
    pub compactions: u32,
}

impl Session {
    /// The last text the model wrote. For people; nothing is decided by
    /// it.
    #[must_use]
    pub fn final_message(&self) -> Option<&str> {
        if let Stop::Finished(summary) = &self.stop
            && !summary.trim().is_empty()
        {
            return Some(summary);
        }
        self.messages
            .iter()
            .rev()
            .find_map(|message| match message {
                Message::Assistant { content, .. } if !content.trim().is_empty() => {
                    Some(content.as_str())
                }
                _ => None,
            })
    }
}

/// One step of the model, as the watch for circles sees it.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Step {
    /// The call: function and arguments. Empty for an answer without one.
    call: String,
    /// What came of it.
    result: String,
    /// Whether it failed.
    failed: bool,
    /// Whether nothing was done because the answer ended at the limit on
    /// one answer.
    cut: bool,
}

/// Watches the last steps for a circle.
#[derive(Debug, Default)]
struct Watch {
    steps: Vec<Step>,
}

impl Watch {
    fn note(&mut self, step: Step) {
        self.steps.push(step);
        // Twice the longest pattern looked for is enough to keep.
        if self.steps.len() > 64 {
            self.steps.drain(..32);
        }
    }

    fn forget(&mut self) {
        self.steps.clear();
    }

    /// The circle the last steps make, if they make one. `threshold` is
    /// how often the same thing has to have happened.
    fn circle(&self, threshold: usize) -> Option<Stuck> {
        let threshold = threshold.max(2);
        let last = |count: usize| {
            self.steps
                .len()
                .checked_sub(count)
                .map(|from| &self.steps[from..])
        };
        if let Some(tail) = last(threshold) {
            if tail.iter().all(|step| step.cut) {
                return Some(Stuck::CutOff);
            }
            if tail.iter().all(|step| step.call.is_empty()) {
                return Some(Stuck::NoCalls);
            }
            if tail.iter().all(|step| *step == tail[0]) {
                return Some(Stuck::SameCall);
            }
            if tail
                .iter()
                .all(|step| step.failed && step.result == tail[0].result)
            {
                return Some(Stuck::SameError);
            }
        }
        // this, that, this, that: each of the two as often as the threshold.
        if let Some(tail) = last(threshold * 2)
            && tail[0] != tail[1]
            && tail
                .iter()
                .enumerate()
                .all(|(at, step)| *step == tail[at % 2])
        {
            return Some(Stuck::BackAndForth);
        }
        None
    }
}

fn add(total: &mut Option<TokenUsage>, usage: Option<TokenUsage>) {
    if let Some(usage) = usage {
        let sum = total.get_or_insert_with(TokenUsage::default);
        sum.prompt = sum.prompt.saturating_add(usage.prompt);
        sum.completion = sum.completion.saturating_add(usage.completion);
        if let Some(cached) = usage.cached {
            sum.cached = Some(sum.cached.unwrap_or(0).saturating_add(cached));
        }
    }
}

/// How a conversation begins.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Opening<'a> {
    /// The model's name, as the server knows it.
    pub model: &'a str,
    /// The standing instructions: what the functions are for, how to end.
    pub system: &'a str,
    /// The task.
    pub prompt: &'a str,
}

/// A result or an argument shorter than this is left as it is: taking it
/// out would save less than the note that replaces it costs.
const WORTH_REMOVING_BYTES: usize = 400;

/// What stands in the place of a result that was taken out.
fn removed_result(bytes: usize) -> String {
    format!(
        "[removed to make room: this result was {bytes} bytes long. Call the function again if \
         you need it.]"
    )
}

/// Makes a conversation shorter by taking out what the model needs least:
/// the results of calls it made long ago, and the long texts it wrote into
/// such calls. Returns how many bytes that saved; 0 when there was nothing
/// left to take.
///
/// The results of the last `keep` calls stay, and so does everything a
/// person or the engine said. A call keeps its name and its short
/// arguments, and its arguments stay one JSON object, so the conversation
/// reads to a server as it did before. What was taken out once is not
/// looked at again, which is what makes repeated use come to an end.
///
/// The idea of dropping old tool output first, before anything is
/// summarised, is common to agents that manage their own context; the
/// code is this crate's.
pub fn compact(messages: &mut [Message], keep: usize) -> usize {
    let results = messages
        .iter()
        .filter(|message| matches!(message, Message::Tool { .. }))
        .count();
    let mut old = results.saturating_sub(keep);
    let mut saved = 0;
    // The calls an answer makes are answered right after it. An answer is
    // old when its results are.
    let mut index = 0;
    while index < messages.len() && old > 0 {
        let answered = messages[index + 1..]
            .iter()
            .take_while(|message| matches!(message, Message::Tool { .. }))
            .count();
        match &mut messages[index] {
            Message::Assistant { tool_calls, .. } if answered > 0 && answered <= old => {
                for call in tool_calls {
                    saved += shorten_arguments(&mut call.arguments);
                }
            }
            Message::Tool { content, .. } => {
                old -= 1;
                if content.len() >= WORTH_REMOVING_BYTES {
                    let note = removed_result(content.len());
                    saved += content.len() - note.len();
                    *content = note;
                }
            }
            _ => {}
        }
        index += 1;
    }
    saved
}

/// How many results came after the last answer of the model: what it has
/// not seen yet.
fn unread(messages: &[Message]) -> usize {
    messages
        .iter()
        .rev()
        .take_while(|message| !matches!(message, Message::Assistant { .. }))
        .filter(|message| matches!(message, Message::Tool { .. }))
        .count()
}

/// [`compact`], and results the model has not seen stay as well: to take
/// one out would only have it call again.
fn compact_read(messages: &mut [Message], keep: usize) -> usize {
    let keep = keep.max(unread(messages));
    compact(messages, keep)
}

/// Makes room in a conversation that is too long to be answered. What the
/// model has seen goes first. When that is not enough to go on, all but
/// the last result goes.
fn compact_hard(messages: &mut [Message]) -> usize {
    match compact_read(messages, 1) {
        0 => compact(messages, 1),
        saved => saved,
    }
}

/// Replaces the long texts in the arguments of a call by a note of their
/// length. Arguments that are not a JSON object are left alone: the model
/// was told about them when it wrote them.
fn shorten_arguments(arguments: &mut String) -> usize {
    let Ok(mut parsed) = parse_arguments(arguments) else {
        return 0;
    };
    let mut changed = false;
    for value in parsed.values_mut() {
        if let Value::String(text) = value
            && text.len() >= WORTH_REMOVING_BYTES
        {
            *text = format!("[removed to make room: {} bytes]", text.len());
            changed = true;
        }
    }
    if !changed {
        return 0;
    }
    let shorter = Value::Object(parsed).to_string();
    let saved = arguments.len().saturating_sub(shorter.len());
    *arguments = shorter;
    saved
}

/// Runs one session: the model is asked until one of the ways out is
/// taken. See the module documentation.
#[must_use]
pub fn run(
    opening: &Opening<'_>,
    model: &mut dyn Model,
    hands: &dyn Hands,
    limits: &Limits,
    clock: &dyn Clock,
    cancel: &Cancel,
) -> Session {
    let mut request = ChatRequest {
        model: opening.model.to_owned(),
        messages: vec![
            Message::System(opening.system.to_owned()),
            Message::User(opening.prompt.to_owned()),
        ],
        tools: hands.specs(),
        max_tokens: limits.max_answer_tokens,
        temperature: limits.temperature,
        stream: limits.stream,
    };
    let mut session = Session {
        stop: Stop::Cancelled,
        turns: 0,
        calls: 0,
        asks: 0,
        usage: None,
        messages: Vec::new(),
        warned: false,
        compactions: 0,
    };
    let mut watch = Watch::default();
    let mut failures = 0_u32;
    let threshold = usize::try_from(limits.repeat_threshold).unwrap_or(usize::MAX);

    let mut make_room = false;

    let stop = 'session: loop {
        if cancel.is_cancelled() {
            break Stop::Cancelled;
        }
        if std::mem::take(&mut make_room)
            && compact_read(&mut request.messages, limits.keep_results) > 0
        {
            session.compactions = session.compactions.saturating_add(1);
        }
        if session.turns >= limits.max_turns {
            break Stop::TurnLimit;
        }
        let elapsed = clock.elapsed();
        if elapsed >= limits.max_time {
            break Stop::TimeLimit;
        }
        let used = session.usage.map_or(0, TokenUsage::fresh);
        if used >= limits.max_tokens {
            break Stop::TokenLimit;
        }

        session.asks = session.asks.saturating_add(1);
        let reply = match model.ask(&request, limits.max_time.saturating_sub(elapsed), cancel) {
            Asked::Reply(reply) => reply,
            Asked::Cancelled => break Stop::Cancelled,
            Asked::Refused(error) if error.kind == ApiErrorKind::ContextOverflow => {
                // The server will not take the conversation as it is. If
                // something can be taken out, it is asked again; that
                // counts as a failed attempt, so it cannot go on for ever.
                failures = failures.saturating_add(1);
                if failures > limits.max_failures || compact_hard(&mut request.messages) == 0 {
                    break Stop::ContextFull;
                }
                session.compactions = session.compactions.saturating_add(1);
                continue;
            }
            Asked::Refused(error) if !error.kind.is_transient() => break Stop::Refused(error),
            failed => {
                // Worth another attempt, a limited number of times.
                failures = failures.saturating_add(1);
                let (last, asked_to_wait, rate_limited) = match failed {
                    Asked::Refused(error) => (
                        error.to_string(),
                        error.retry_after_secs,
                        error.kind == ApiErrorKind::RateLimited,
                    ),
                    Asked::Cut => (
                        "the answer stopped before it was finished".to_owned(),
                        None,
                        false,
                    ),
                    Asked::Failed(reason) => (reason, None, false),
                    Asked::Reply(_) | Asked::Cancelled => (String::new(), None, false),
                };
                if failures > limits.max_failures {
                    break if rate_limited {
                        Stop::RateLimited {
                            retry_after_secs: asked_to_wait,
                        }
                    } else {
                        Stop::Unreachable(last)
                    };
                }
                let doubled = limits
                    .first_wait
                    .saturating_mul(1_u32 << (failures - 1).min(16))
                    .min(MAX_WAIT);
                let wait = asked_to_wait.map_or(doubled, |secs| {
                    Duration::from_secs(secs).max(doubled).min(MAX_WAIT)
                });
                // Not past the end of the session: the check at the top
                // ends it then.
                let left = limits.max_time.saturating_sub(clock.elapsed());
                clock.sleep(wait.min(left), cancel);
                continue;
            }
        };
        failures = 0;
        session.turns = session.turns.saturating_add(1);
        add(&mut session.usage, reply.usage);
        if let (Some(window), Some(usage)) = (limits.context_window, reply.usage) {
            if usage.prompt >= window {
                // The server cut the conversation to fit, so this answer
                // was given without all of it. It is thrown away. With
                // room made, the model is asked again; the turn stays
                // counted, so this cannot go on for ever either.
                if compact_hard(&mut request.messages) == 0 {
                    request.messages.push(reply.to_message());
                    break Stop::ContextFull;
                }
                session.compactions = session.compactions.saturating_add(1);
                continue;
            }
            let full = usage.prompt.saturating_add(usage.completion);
            let line = window.saturating_mul(u64::from(limits.compact_percent)) / 100;
            if limits.compact_percent < 100 && full >= line {
                // Getting full. Room is made before the next question;
                // the calls of this answer are carried out first, and
                // their results are the latest ones, which stay.
                make_room = true;
            }
        }
        request.messages.push(reply.to_message());

        let cut = reply.finish == Finish::Length;
        if reply.tool_calls.is_empty() {
            watch.note(Step {
                call: String::new(),
                result: String::new(),
                failed: false,
                cut,
            });
        }
        for call in &reply.tool_calls {
            // An answer can ask for many calls, and a call can take long.
            // None is started after the time is up, and none is given more
            // time than is left.
            let time_left = limits.max_time.saturating_sub(clock.elapsed());
            if time_left.is_zero() {
                break 'session Stop::TimeLimit;
            }
            let parsed = parse_arguments(&call.arguments);
            // Of a call at the end of an answer that was cut off, a part
            // is missing, or all of what it was to be called with.
            let lost = cut && (parsed.is_err() || call.arguments.trim().is_empty());
            let (text, failed) = match parsed {
                _ if lost => (format!("error: {}", Stuck::CutOff.warning()), true),
                Err(reason) => (format!("error: {reason}"), true),
                Ok(arguments) => {
                    session.calls = session.calls.saturating_add(1);
                    match hands.call(&call.name, &arguments, time_left, cancel) {
                        ToolOutcome::Finished(summary) => break 'session Stop::Finished(summary),
                        ToolOutcome::Cancelled => break 'session Stop::Cancelled,
                        outcome @ ToolOutcome::Done(_) => (outcome.text(), false),
                        outcome @ ToolOutcome::Failed(_) => (outcome.text(), true),
                    }
                }
            };
            watch.note(Step {
                call: format!("{} {}", call.name, call.arguments.trim()),
                result: text.clone(),
                failed,
                cut: lost,
            });
            request.messages.push(Message::Tool {
                call_id: call.id.clone(),
                content: text,
            });
        }

        if let Some(circle) = watch.circle(threshold) {
            if session.warned {
                break Stop::Stuck(circle);
            }
            session.warned = true;
            // The count starts again: the model gets as many steps to
            // change its way as it took to be told.
            watch.forget();
            request
                .messages
                .push(Message::User(circle.warning().to_owned()));
        } else if reply.tool_calls.is_empty() {
            // The model must hear something, or it is asked the same
            // question again.
            let why = if cut { Stuck::CutOff } else { Stuck::NoCalls };
            request
                .messages
                .push(Message::User(why.warning().to_owned()));
        }
    };
    session.stop = stop;
    session.messages = request.messages;
    session
}
