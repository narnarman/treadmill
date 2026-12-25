//! The chat interface that model servers share.
//!
//! Ollama, the llama.cpp server, vLLM, LM Studio and a good many hosted
//! services answer `POST <base>/chat/completions` in the shape OpenAI gave
//! it. This module is that shape and nothing else: what a request looks
//! like as JSON, and how an answer, whole or as a stream of events, is read
//! back. It opens no connection. What it is given are the bytes a server
//! sent, and the answer to "what did the model say" is the same whoever
//! fetched them.
//!
//! Three things are held to here, because servers and small models differ
//! exactly in these:
//!
//! * **Only what every server takes is sent.** A request has a model,
//!   messages, tools, a limit on the answer and a temperature. There is no
//!   `tool_choice` (Ollama does not take it) and no `n`.
//! * **Whatever comes back is read without a panic.** A stream may stop in
//!   the middle of a line, a tool call may arrive in fifty pieces or in
//!   one, with a number or without, and its arguments may not be JSON. The
//!   first is [`ReplyError::Cut`], with what had arrived; the last is left
//!   as text for [`parse_arguments`], so that the model can be told what
//!   was wrong with it.
//! * **A refusal by the server is sorted by what to do about it.** See
//!   [`ApiErrorKind`]: wait, make the conversation shorter, or give up.

use std::fmt::Write as _;

use serde_json::{Map, Value, json};

/// One function the model may call.
#[derive(Clone, Debug, PartialEq)]
pub struct ToolSpec {
    /// Its name: letters, digits, `_` and `-`.
    pub name: String,
    /// What it does, for the model.
    pub description: String,
    /// The JSON Schema of its arguments, an object schema.
    pub parameters: Value,
}

/// A call of a function, as the model wrote it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolCall {
    /// The name the answer to this call is sent back under. A server that
    /// gave none gets one made up here: `call_1`, `call_2`.
    pub id: String,
    /// Which function.
    pub name: String,
    /// The arguments, as the text the model wrote. It is meant to be a JSON
    /// object and is not checked here; see [`parse_arguments`].
    pub arguments: String,
}

/// One message of a conversation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Message {
    /// The standing instructions.
    System(String),
    /// What is asked.
    User(String),
    /// What the model said, and the calls it made with it.
    Assistant {
        /// The text. May be empty when there are calls.
        content: String,
        /// The calls, in the order they were made.
        tool_calls: Vec<ToolCall>,
    },
    /// The result of one call.
    Tool {
        /// The [`ToolCall::id`] this answers.
        call_id: String,
        /// What the function returned, or what went wrong.
        content: String,
    },
}

impl Message {
    /// The message as the API writes it.
    #[must_use]
    pub fn to_json(&self) -> Value {
        match self {
            Self::System(text) => json!({"role": "system", "content": text}),
            Self::User(text) => json!({"role": "user", "content": text}),
            Self::Assistant {
                content,
                tool_calls,
            } => {
                let mut message = Map::new();
                message.insert("role".into(), json!("assistant"));
                message.insert("content".into(), json!(content));
                if !tool_calls.is_empty() {
                    let calls: Vec<Value> = tool_calls
                        .iter()
                        .map(|call| {
                            json!({
                                "id": call.id,
                                "type": "function",
                                "function": {"name": call.name, "arguments": call.arguments},
                            })
                        })
                        .collect();
                    message.insert("tool_calls".into(), Value::Array(calls));
                }
                Value::Object(message)
            }
            Self::Tool { call_id, content } => {
                json!({"role": "tool", "tool_call_id": call_id, "content": content})
            }
        }
    }
}

/// One request for the next message of a conversation.
#[derive(Clone, Debug, PartialEq)]
pub struct ChatRequest {
    /// The model's name, as the server knows it.
    pub model: String,
    /// The conversation so far.
    pub messages: Vec<Message>,
    /// The functions the model may call. None when empty.
    pub tools: Vec<ToolSpec>,
    /// The most tokens the answer may have. The server's own limit when
    /// `None`.
    pub max_tokens: Option<u32>,
    /// How much chance goes into the choice of each token. The server's
    /// default when `None`.
    pub temperature: Option<f64>,
    /// Whether the answer is to come piece by piece, as events. A stream
    /// shows that a slow model is still at work.
    pub stream: bool,
}

impl ChatRequest {
    /// The body to send.
    #[must_use]
    pub fn to_json(&self) -> Value {
        let mut body = Map::new();
        body.insert("model".into(), json!(self.model));
        body.insert(
            "messages".into(),
            Value::Array(self.messages.iter().map(Message::to_json).collect()),
        );
        if !self.tools.is_empty() {
            let tools: Vec<Value> = self
                .tools
                .iter()
                .map(|tool| {
                    json!({
                        "type": "function",
                        "function": {
                            "name": tool.name,
                            "description": tool.description,
                            "parameters": tool.parameters,
                        },
                    })
                })
                .collect();
            body.insert("tools".into(), Value::Array(tools));
        }
        if let Some(max_tokens) = self.max_tokens {
            body.insert("max_tokens".into(), json!(max_tokens));
        }
        if let Some(temperature) = self.temperature {
            body.insert("temperature".into(), json!(temperature));
        }
        if self.stream {
            body.insert("stream".into(), json!(true));
            // Without this a stream says nothing about tokens.
            body.insert("stream_options".into(), json!({"include_usage": true}));
        }
        Value::Object(body)
    }
}

/// Why the model stopped writing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Finish {
    /// It was done.
    Stop,
    /// It ran into the limit on the answer or the end of the context. What
    /// it wrote is incomplete; a call among it may be cut short.
    Length,
    /// It made calls and waits for their results.
    ToolCalls,
    /// A reason this module does not know, as the server gave it.
    Other(String),
    /// The server gave none.
    Missing,
}

impl Finish {
    fn parse(value: &Value) -> Option<Self> {
        match value.as_str()? {
            "stop" => Some(Self::Stop),
            "length" => Some(Self::Length),
            // The second is the name from before there were several calls.
            "tool_calls" | "function_call" => Some(Self::ToolCalls),
            other => Some(Self::Other(other.to_owned())),
        }
    }
}

/// The tokens of one request, as the server counted them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TokenUsage {
    /// Tokens of the conversation that was sent.
    pub prompt: u64,
    /// Tokens of the answer.
    pub completion: u64,
    /// How many of `prompt` the server had from before.
    pub cached: Option<u64>,
}

impl TokenUsage {
    /// What the request was worth in new tokens: those sent that the server
    /// did not have from before, and those of the answer.
    #[must_use]
    pub fn fresh(self) -> u64 {
        self.prompt
            .saturating_sub(self.cached.unwrap_or(0))
            .saturating_add(self.completion)
    }

    fn parse(value: &Value) -> Option<Self> {
        let usage = value.as_object()?;
        let prompt = usage.get("prompt_tokens")?.as_u64()?;
        let completion = usage
            .get("completion_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let cached = usage
            .get("prompt_tokens_details")
            .and_then(|details| details.get("cached_tokens"))
            .and_then(Value::as_u64);
        Some(Self {
            prompt,
            completion,
            cached,
        })
    }
}

/// What the model answered.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reply {
    /// The text.
    pub content: String,
    /// The calls, in the order the model made them.
    pub tool_calls: Vec<ToolCall>,
    /// Why it stopped.
    pub finish: Finish,
    /// The tokens, when the server reported them.
    pub usage: Option<TokenUsage>,
    /// How much the model wrote as its thinking, in bytes, when the server
    /// sends that apart from the answer. The text itself is not kept.
    pub thinking_bytes: usize,
}

/// The thinking in a message or a piece of one. Servers disagree about the
/// name of the field, and some send both with the same text.
fn thinking_bytes(message: &Value) -> usize {
    ["reasoning_content", "reasoning"]
        .iter()
        .filter_map(|field| message.get(field)?.as_str())
        .map(str::len)
        .max()
        .unwrap_or(0)
}

impl Reply {
    /// The message to put into the conversation for this answer.
    #[must_use]
    pub fn to_message(&self) -> Message {
        Message::Assistant {
            content: self.content.clone(),
            tool_calls: self.tool_calls.clone(),
        }
    }
}

/// An answer that could not be read as one.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ReplyError {
    /// What came is not the JSON of an answer.
    #[error("the server's answer is not a chat completion: {0}")]
    Malformed(String),
    /// The stream ended before the model had finished: the connection
    /// broke, or the request ran out of time.
    #[error("the answer stopped before it was finished")]
    Cut {
        /// What had arrived. A call in it may be incomplete.
        partial: Box<Reply>,
    },
    /// The server reported an error where the answer should be.
    #[error("{0}")]
    Refused(ApiError),
}

/// What a refusal by the server calls for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApiErrorKind {
    /// The conversation does not fit into the model's context. Sending it
    /// again changes nothing; it has to get shorter.
    ContextOverflow,
    /// Too many requests. Wait, then the same request may pass.
    RateLimited,
    /// The server is there and cannot answer now: it is loading the model,
    /// it is busy, something inside it failed. Wait and ask again.
    Unavailable,
    /// The key is missing, wrong or not allowed this.
    Unauthorized,
    /// The server does not have this model, or not this address.
    NotFound,
    /// The server will not take the request as it is, and waiting does not
    /// help.
    Rejected,
}

impl ApiErrorKind {
    /// Whether the same request may pass later.
    #[must_use]
    pub fn is_transient(self) -> bool {
        matches!(self, Self::RateLimited | Self::Unavailable)
    }
}

/// A refusal by the server.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("the model server answered {status}: {message}")]
pub struct ApiError {
    /// What to do about it.
    pub kind: ApiErrorKind,
    /// The HTTP status. 200 for an error inside a stream that began well.
    pub status: u16,
    /// What the server said, cut to one line.
    pub message: String,
    /// How many seconds the server asks to wait (`retry-after`).
    pub retry_after_secs: Option<u64>,
}

/// The longest message kept from a server.
const MAX_MESSAGE_CHARS: usize = 300;

fn one_line(text: &str) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.chars().count() <= MAX_MESSAGE_CHARS {
        return line;
    }
    let mut cut: String = line.chars().take(MAX_MESSAGE_CHARS).collect();
    cut.push('…');
    cut
}

/// The `error` member of a body, as (message, type, code).
fn error_parts(body: &Value) -> Option<(String, String, String)> {
    let error = body.get("error")?;
    // Ollama's own interface says `{"error": "text"}`.
    if let Some(text) = error.as_str() {
        return Some((text.to_owned(), String::new(), String::new()));
    }
    let text = |name: &str| match error.get(name) {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Number(number)) => number.to_string(),
        _ => String::new(),
    };
    error
        .is_object()
        .then(|| (text("message"), text("type"), text("code")))
}

/// Whether the words of an error say that the conversation is too long.
/// Servers agree on no code for it: OpenAI has `context_length_exceeded`,
/// llama.cpp `exceed_context_size_error`, vLLM only a sentence.
fn says_context_overflow(message: &str, kind: &str, code: &str) -> bool {
    let named = |text: &str| {
        text.contains("context_length")
            || text.contains("context_size")
            || text.contains("context_window")
    };
    if named(kind) || named(code) {
        return true;
    }
    let message = message.to_ascii_lowercase();
    [
        "maximum context length",
        "context length exceeded",
        "exceeds the context",
        "exceed context",
        "exceeds the available context",
        "context window",
        "too many tokens",
        "prompt is too long",
    ]
    .iter()
    .any(|phrase| message.contains(phrase))
}

/// Sorts an answer that is not a success (any status but 200).
///
/// `retry_after` is the value of the `retry-after` header, when there was
/// one. Only a whole number of seconds is understood.
#[must_use]
pub fn classify(status: u16, retry_after: Option<&str>, body: &[u8]) -> ApiError {
    let parsed: Option<Value> = serde_json::from_slice(body).ok();
    let (message, kind_name, code) = parsed.as_ref().and_then(error_parts).unwrap_or_else(|| {
        (
            String::from_utf8_lossy(body).into_owned(),
            String::new(),
            String::new(),
        )
    });
    // An error inside a stream that began well comes under status 200.
    // What it is, is then in the error itself: `"code": 503`, or a name.
    let named = |words: &[&str]| {
        let names = format!("{kind_name} {code}").to_ascii_lowercase();
        words.iter().any(|word| names.contains(word))
    };
    let status_meant = match code.parse::<u16>() {
        Ok(inner) if status == 200 && (400..600).contains(&inner) => inner,
        _ if status != 200 => status,
        _ if named(&["rate_limit", "too_many_requests"]) => 429,
        _ if named(&["unavailable", "overloaded", "server_error", "timeout"]) => 503,
        _ if named(&["authentication", "permission", "invalid_api_key"]) => 401,
        _ if named(&["not_found"]) => 404,
        _ => status,
    };
    let kind = if says_context_overflow(&message, &kind_name, &code) {
        ApiErrorKind::ContextOverflow
    } else {
        match status_meant {
            401 | 403 => ApiErrorKind::Unauthorized,
            404 => ApiErrorKind::NotFound,
            429 => ApiErrorKind::RateLimited,
            // 408: the server gave up waiting. 409 and 425: try again.
            408 | 409 | 425 => ApiErrorKind::Unavailable,
            status if status >= 500 => ApiErrorKind::Unavailable,
            _ => ApiErrorKind::Rejected,
        }
    };
    let message = one_line(&message);
    ApiError {
        kind,
        status,
        message: if message.is_empty() {
            "no message".to_owned()
        } else {
            message
        },
        retry_after_secs: retry_after.and_then(|value| value.trim().parse().ok()),
    }
}

/// Reads the arguments of a call: a JSON object. Nothing at all counts as
/// the empty object, which is what some models write for a function
/// without arguments.
///
/// # Errors
///
/// Returns a sentence for the model that says what is wrong with the text.
pub fn parse_arguments(raw: &str) -> Result<Map<String, Value>, String> {
    if raw.trim().is_empty() {
        return Ok(Map::new());
    }
    match serde_json::from_str::<Value>(raw) {
        Ok(Value::Object(arguments)) => Ok(arguments),
        Ok(other) => Err(format!(
            "the arguments must be a JSON object, and this is {}",
            match other {
                Value::Null => "null",
                Value::Bool(_) => "a boolean",
                Value::Number(_) => "a number",
                Value::String(_) => "a string",
                Value::Array(_) => "an array",
                Value::Object(_) => "an object",
            }
        )),
        Err(error) => Err(format!("the arguments are not valid JSON: {error}")),
    }
}

/// Collects the calls of an answer, which a stream delivers in pieces.
#[derive(Default)]
struct Calls {
    /// The calls so far, with the number the server gave each.
    calls: Vec<(Option<u64>, ToolCall)>,
}

impl Calls {
    /// Takes one entry of a `tool_calls` array: a whole call, or the next
    /// piece of one.
    fn take(&mut self, entry: &Value) {
        let text = |value: Option<&Value>| value.and_then(Value::as_str).unwrap_or("").to_owned();
        let index = entry.get("index").and_then(Value::as_u64);
        let id = text(entry.get("id"));
        let function = entry.get("function");
        let name = text(function.and_then(|function| function.get("name")));
        let arguments = match function.and_then(|function| function.get("arguments")) {
            Some(Value::String(text)) => text.clone(),
            // Some servers send the arguments as the object itself.
            Some(Value::Null) | None => String::new(),
            Some(other) => other.to_string(),
        };

        let last = self.calls.len().checked_sub(1);
        let target = match index {
            Some(index) => self
                .calls
                .iter()
                .rposition(|(number, _)| *number == Some(index))
                // The same number with another name for the answer is
                // another call: some servers number every call 0.
                .filter(|at| {
                    id.is_empty() || self.calls[*at].1.id.is_empty() || self.calls[*at].1.id == id
                }),
            // Without a number, a piece that names nothing goes on with
            // the call before it.
            None => last.filter(|_| id.is_empty() && name.is_empty()),
        };
        match target {
            Some(at) => {
                let call = &mut self.calls[at].1;
                if call.id.is_empty() {
                    call.id = id;
                }
                call.name.push_str(&name);
                call.arguments.push_str(&arguments);
            }
            None => self.calls.push((
                index,
                ToolCall {
                    id,
                    name,
                    arguments,
                },
            )),
        }
    }

    fn finish(self) -> Vec<ToolCall> {
        let mut calls: Vec<ToolCall> = self
            .calls
            .into_iter()
            .map(|(_, call)| call)
            // A call of nothing cannot be answered or carried out.
            .filter(|call| !call.name.is_empty() || !call.arguments.is_empty())
            .collect();
        for at in 0..calls.len() {
            if calls[at].id.is_empty() {
                let mut number = at + 1;
                let mut id = format!("call_{number}");
                while calls.iter().any(|call| call.id == id) {
                    number += 1;
                    id.clear();
                    let _ = write!(id, "call_{number}");
                }
                calls[at].id = id;
            }
        }
        calls
    }
}

/// The text of a `content` member: a string, or the text parts of an array.
fn content_text(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|part| part.get("text").and_then(Value::as_str))
            .collect(),
        _ => String::new(),
    }
}

/// Reads an answer that came whole (`stream` was off).
///
/// # Errors
///
/// Returns [`ReplyError::Refused`] when the body is an error object, and
/// [`ReplyError::Malformed`] when it is no answer at all.
pub fn parse_reply(body: &[u8]) -> Result<Reply, ReplyError> {
    let value: Value = serde_json::from_slice(body)
        .map_err(|error| ReplyError::Malformed(format!("not JSON: {error}")))?;
    if value.get("error").is_some_and(|error| !error.is_null()) {
        return Err(ReplyError::Refused(classify(200, None, body)));
    }
    let choice = value
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|choices| choices.first())
        .ok_or_else(|| ReplyError::Malformed("it has no choices".to_owned()))?;
    let message = choice
        .get("message")
        .filter(|message| message.is_object())
        .ok_or_else(|| ReplyError::Malformed("its choice has no message".to_owned()))?;
    let mut calls = Calls::default();
    if let Some(entries) = message.get("tool_calls").and_then(Value::as_array) {
        for entry in entries {
            // Whole calls: each entry is its own, whatever its number.
            let mut one = Calls::default();
            one.take(entry);
            calls
                .calls
                .extend(one.calls.into_iter().map(|(_, call)| (None, call)));
        }
    }
    Ok(Reply {
        content: content_text(message.get("content")),
        tool_calls: calls.finish(),
        finish: choice
            .get("finish_reason")
            .and_then(Finish::parse)
            .unwrap_or(Finish::Missing),
        usage: value.get("usage").and_then(TokenUsage::parse),
        thinking_bytes: thinking_bytes(message),
    })
}

/// Reads an answer that came as a stream of events (`stream` was on):
/// everything the server sent, from the first byte to where it stopped.
///
/// The stream counts as finished when the server said why the model
/// stopped or sent its end mark (`[DONE]`). Anything else is a stream that
/// broke off.
///
/// # Errors
///
/// Returns [`ReplyError::Cut`] for a stream that broke off,
/// [`ReplyError::Refused`] when an event is an error object, and
/// [`ReplyError::Malformed`] when nothing in it is an event of an answer.
pub fn parse_stream(body: &[u8]) -> Result<Reply, ReplyError> {
    let text = String::from_utf8_lossy(body);
    let mut content = String::new();
    let mut calls = Calls::default();
    let mut finish = None;
    let mut usage = None;
    let mut thought = 0_usize;
    let mut done = false;
    let mut events = 0_u64;

    // An event is the `data:` lines up to a blank line. Every server at
    // hand writes one line for an event, so a line is read as it comes and
    // a blank line needs no attention.
    let mut lines = text.split('\n').peekable();
    while let Some(line) = lines.next() {
        // The last piece has no line break after it. If the stream broke
        // off there, it is half a line.
        let whole = lines.peek().is_some();
        let line = line.strip_suffix('\r').unwrap_or(line);
        let Some(data) = line.strip_prefix("data:") else {
            // Blank lines, comments (`: keep-alive`) and other fields.
            continue;
        };
        let data = data.trim();
        if data == "[DONE]" {
            done = true;
            break;
        }
        let event: Value = match serde_json::from_str(data) {
            Ok(event) => event,
            // Half a line is where the stream broke off. A whole line
            // that cannot be read is a piece of the answer gone, and what
            // comes after it is not the answer the model gave.
            Err(error) if whole => {
                return Err(ReplyError::Malformed(format!(
                    "an event is not JSON: {error}"
                )));
            }
            Err(_) => continue,
        };
        if event.get("error").is_some_and(|error| !error.is_null()) {
            return Err(ReplyError::Refused(classify(200, None, data.as_bytes())));
        }
        events += 1;
        if let Some(counted) = event.get("usage").and_then(TokenUsage::parse) {
            usage = Some(counted);
        }
        let Some(choice) = event
            .get("choices")
            .and_then(Value::as_array)
            .and_then(|choices| choices.first())
        else {
            continue;
        };
        if let Some(delta) = choice.get("delta") {
            thought = thought.saturating_add(thinking_bytes(delta));
            content.push_str(&content_text(delta.get("content")));
            if let Some(entries) = delta.get("tool_calls").and_then(Value::as_array) {
                for entry in entries {
                    calls.take(entry);
                }
            }
        }
        if let Some(reason) = choice.get("finish_reason").and_then(Finish::parse) {
            finish = Some(reason);
        }
    }

    if events == 0 && !done {
        let nothing = || ReplyError::Cut {
            partial: Box::new(Reply {
                content: String::new(),
                tool_calls: Vec::new(),
                finish: Finish::Missing,
                usage: None,
                thinking_bytes: 0,
            }),
        };
        let start = text.trim_start();
        let is_stream = start.is_empty()
            || "data:".starts_with(start)
            || ["data:", ":", "event:", "id:", "retry:"]
                .iter()
                .any(|field| start.starts_with(field));
        return if is_stream {
            // A stream that said nothing an answer is made of.
            Err(nothing())
        } else {
            // Not a stream. A server that ignores `stream` answers whole,
            // and one that refuses answers with an error object.
            parse_reply(body)
        };
    }
    let finished = done || finish.is_some();
    let reply = Reply {
        content,
        tool_calls: calls.finish(),
        finish: finish.unwrap_or(Finish::Missing),
        usage,
        thinking_bytes: thought,
    };
    if finished {
        Ok(reply)
    } else {
        Err(ReplyError::Cut {
            partial: Box::new(reply),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(id: &str, name: &str, arguments: &str) -> ToolCall {
        ToolCall {
            id: id.to_owned(),
            name: name.to_owned(),
            arguments: arguments.to_owned(),
        }
    }

    fn stream(events: &[&str]) -> Vec<u8> {
        let mut body = String::new();
        for event in events {
            body.push_str("data: ");
            body.push_str(event);
            body.push_str("\n\n");
        }
        body.into_bytes()
    }

    #[test]
    fn a_request_carries_only_what_every_server_takes() {
        let request = ChatRequest {
            model: "small".to_owned(),
            messages: vec![
                Message::System("Be brief.".to_owned()),
                Message::User("Add a test.".to_owned()),
                Message::Assistant {
                    content: String::new(),
                    tool_calls: vec![call("call_1", "read_file", r#"{"path":"a.rs"}"#)],
                },
                Message::Tool {
                    call_id: "call_1".to_owned(),
                    content: "fn a() {}".to_owned(),
                },
            ],
            tools: vec![ToolSpec {
                name: "read_file".to_owned(),
                description: "Reads a file.".to_owned(),
                parameters: json!({"type": "object", "properties": {"path": {"type": "string"}}}),
            }],
            max_tokens: Some(512),
            temperature: None,
            stream: false,
        };
        assert_eq!(
            request.to_json(),
            json!({
                "model": "small",
                "messages": [
                    {"role": "system", "content": "Be brief."},
                    {"role": "user", "content": "Add a test."},
                    {"role": "assistant", "content": "", "tool_calls": [{
                        "id": "call_1", "type": "function",
                        "function": {"name": "read_file", "arguments": "{\"path\":\"a.rs\"}"},
                    }]},
                    {"role": "tool", "tool_call_id": "call_1", "content": "fn a() {}"},
                ],
                "tools": [{"type": "function", "function": {
                    "name": "read_file",
                    "description": "Reads a file.",
                    "parameters": {"type": "object", "properties": {"path": {"type": "string"}}},
                }}],
                "max_tokens": 512,
            })
        );

        let streamed = ChatRequest {
            tools: Vec::new(),
            max_tokens: None,
            temperature: Some(0.0),
            stream: true,
            ..request
        }
        .to_json();
        assert_eq!(streamed["stream"], json!(true));
        assert_eq!(streamed["stream_options"], json!({"include_usage": true}));
        assert_eq!(streamed["temperature"], json!(0.0));
        for absent in ["tools", "max_tokens", "tool_choice", "n"] {
            assert!(streamed.get(absent).is_none(), "{absent}");
        }
    }

    #[test]
    fn a_whole_answer_is_read() {
        let body = json!({
            "id": "chatcmpl-1",
            "object": "chat.completion",
            "choices": [{
                "index": 0,
                "message": {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [
                        {"id": "call_a", "type": "function",
                         "function": {"name": "read_file", "arguments": "{\"path\":\"a.rs\"}"}},
                        {"type": "function",
                         "function": {"name": "list_dir", "arguments": {"path": "."}}},
                    ],
                },
                "finish_reason": "tool_calls",
            }],
            "usage": {"prompt_tokens": 120, "completion_tokens": 30, "total_tokens": 150,
                      "prompt_tokens_details": {"cached_tokens": 100}},
        });
        let reply = parse_reply(body.to_string().as_bytes()).unwrap();
        assert_eq!(reply.content, "");
        assert_eq!(
            reply.tool_calls,
            [
                call("call_a", "read_file", r#"{"path":"a.rs"}"#),
                // No name for the answer, and the arguments as an object.
                call("call_2", "list_dir", r#"{"path":"."}"#),
            ]
        );
        assert_eq!(reply.finish, Finish::ToolCalls);
        assert_eq!(
            reply.usage,
            Some(TokenUsage {
                prompt: 120,
                completion: 30,
                cached: Some(100)
            })
        );
        assert_eq!(
            reply.to_message(),
            Message::Assistant {
                content: String::new(),
                tool_calls: reply.tool_calls.clone()
            }
        );

        let plain = json!({"choices": [{"message": {"role": "assistant", "content": "Done."},
                                        "finish_reason": "stop"}]});
        let reply = parse_reply(plain.to_string().as_bytes()).unwrap();
        assert_eq!(reply.content, "Done.");
        assert!(reply.tool_calls.is_empty());
        assert_eq!(reply.finish, Finish::Stop);
        assert_eq!(reply.usage, None);
    }

    #[test]
    fn what_is_no_answer_is_said_to_be_none() {
        for (body, needle) in [
            ("<html>502</html>", "not JSON"),
            ("{}", "no choices"),
            (r#"{"choices": []}"#, "no choices"),
            (r#"{"choices": [{"finish_reason": "stop"}]}"#, "no message"),
        ] {
            match parse_reply(body.as_bytes()) {
                Err(ReplyError::Malformed(reason)) => assert!(reason.contains(needle), "{reason}"),
                other => panic!("{body}: {other:?}"),
            }
        }
        let refused =
            parse_reply(br#"{"error": {"message": "model is loading", "type": "unavailable"}}"#);
        match refused {
            Err(ReplyError::Refused(error)) => assert_eq!(error.message, "model is loading"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_stream_is_put_together() {
        let body = stream(&[
            r#"{"choices":[{"index":0,"delta":{"role":"assistant","content":""}}]}"#,
            r#"{"choices":[{"index":0,"delta":{"content":"Let me "}}]}"#,
            r#"{"choices":[{"index":0,"delta":{"content":"look."}}]}"#,
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_a","type":"function","function":{"name":"read_file","arguments":""}}]}}]}"#,
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{\"pa"}}]}}]}"#,
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":1,"id":"call_b","type":"function","function":{"name":"list_dir","arguments":"{}"}}]}}]}"#,
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"th\":\"a.rs\"}"}}]}}]}"#,
            r#"{"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}"#,
            r#"{"choices":[],"usage":{"prompt_tokens":40,"completion_tokens":12,"total_tokens":52}}"#,
            "[DONE]",
        ]);
        let reply = parse_stream(&body).unwrap();
        assert_eq!(reply.content, "Let me look.");
        assert_eq!(
            reply.tool_calls,
            [
                call("call_a", "read_file", r#"{"path":"a.rs"}"#),
                call("call_b", "list_dir", "{}"),
            ]
        );
        assert_eq!(reply.finish, Finish::ToolCalls);
        assert_eq!(
            reply.usage,
            Some(TokenUsage {
                prompt: 40,
                completion: 12,
                cached: None
            })
        );
    }

    #[test]
    fn a_stream_is_read_whatever_the_line_ends_and_the_noise() {
        let body = b": keep-alive\r\n\r\nevent: message\r\ndata:{\"choices\":[{\"delta\":{\"content\":\"Hi\"}}]}\r\n\r\ndata: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\r\n\r\n";
        let reply = parse_stream(body).unwrap();
        assert_eq!(reply.content, "Hi");
        // No end mark: the reason is enough.
        assert_eq!(reply.finish, Finish::Stop);
    }

    #[test]
    fn calls_without_numbers_or_all_numbered_alike_stay_apart() {
        // Whole calls, each numbered 0.
        let body = stream(&[
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"a","function":{"name":"one","arguments":"{}"}}]}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"b","function":{"name":"two","arguments":"{}"}}]}}]}"#,
            "[DONE]",
        ]);
        let reply = parse_stream(&body).unwrap();
        assert_eq!(
            reply.tool_calls,
            [call("a", "one", "{}"), call("b", "two", "{}")]
        );
        assert_eq!(reply.finish, Finish::Missing);

        // No numbers: a piece that names a function begins a call.
        let body = stream(&[
            r#"{"choices":[{"delta":{"tool_calls":[{"function":{"name":"one","arguments":"{\"a\""}}]}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"function":{"arguments":":1}"}}]}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"function":{"name":"two","arguments":""}}]}}]}"#,
            r#"{"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#,
        ]);
        let reply = parse_stream(&body).unwrap();
        assert_eq!(
            reply.tool_calls,
            [
                call("call_1", "one", r#"{"a":1}"#),
                call("call_2", "two", "")
            ]
        );
    }

    #[test]
    fn a_made_up_name_does_not_repeat_one_the_server_gave() {
        let body = json!({"choices": [{"message": {"content": "", "tool_calls": [
            {"function": {"name": "one", "arguments": "{}"}},
            {"id": "call_1", "function": {"name": "two", "arguments": "{}"}},
        ]}, "finish_reason": "tool_calls"}]});
        let reply = parse_reply(body.to_string().as_bytes()).unwrap();
        assert_eq!(reply.tool_calls[0].id, "call_2");
        assert_eq!(reply.tool_calls[1].id, "call_1");
    }

    #[test]
    fn a_stream_that_breaks_off_says_what_had_arrived() {
        let whole = stream(&[
            r#"{"choices":[{"delta":{"content":"I will read "}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"a","function":{"name":"read_file","arguments":"{\"path\":"}}]}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"a.rs\"}"}}]}}]}"#,
            r#"{"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#,
        ]);
        // Cut in the middle of the third event's line.
        let third = whole
            .windows(6)
            .rposition(|window| window == b"a.rs\\\"")
            .unwrap();
        match parse_stream(&whole[..third]) {
            Err(ReplyError::Cut { partial }) => {
                assert_eq!(partial.content, "I will read ");
                assert_eq!(partial.tool_calls, [call("a", "read_file", "{\"path\":")]);
                assert_eq!(partial.finish, Finish::Missing);
            }
            other => panic!("{other:?}"),
        }
        // Nothing at all came.
        assert!(matches!(parse_stream(b""), Err(ReplyError::Cut { .. })));
        assert!(matches!(parse_stream(b"\n\n"), Err(ReplyError::Cut { .. })));
        // Every prefix is either cut or, from the reason on, the answer.
        for end in 0..whole.len() {
            match parse_stream(&whole[..end]) {
                Err(ReplyError::Cut { .. }) => {}
                Ok(reply) => assert_eq!(reply.finish, Finish::ToolCalls, "{end}"),
                other => panic!("{end}: {other:?}"),
            }
        }
    }

    #[test]
    fn an_error_in_a_stream_or_in_its_place_is_a_refusal() {
        let body = stream(&[
            r#"{"choices":[{"delta":{"content":"So"}}]}"#,
            r#"{"error":{"message":"the request exceeds the available context size","type":"exceed_context_size_error","code":400}}"#,
        ]);
        match parse_stream(&body) {
            Err(ReplyError::Refused(error)) => {
                assert_eq!(error.kind, ApiErrorKind::ContextOverflow);
                assert_eq!(error.status, 200);
            }
            other => panic!("{other:?}"),
        }
        // An error in a stream says in itself what it is.
        for (event, kind) in [
            (
                r#"{"error":{"message":"Loading model","type":"unavailable_error","code":503}}"#,
                ApiErrorKind::Unavailable,
            ),
            (
                r#"{"error":{"message":"slow down","type":"rate_limit_exceeded"}}"#,
                ApiErrorKind::RateLimited,
            ),
            (
                r#"{"error":{"message":"overloaded","type":"overloaded_error"}}"#,
                ApiErrorKind::Unavailable,
            ),
            (
                r#"{"error":{"message":"bad key","code":"invalid_api_key"}}"#,
                ApiErrorKind::Unauthorized,
            ),
            (
                r#"{"error":{"message":"no such model","code":"model_not_found"}}"#,
                ApiErrorKind::NotFound,
            ),
            (r#"{"error":{"message":"no"}}"#, ApiErrorKind::Rejected),
            (r#"{"error":"plain words"}"#, ApiErrorKind::Rejected),
        ] {
            match parse_stream(&stream(&[event])) {
                Err(ReplyError::Refused(error)) => {
                    assert_eq!(error.kind, kind, "{event}");
                    assert_eq!(error.status, 200);
                }
                other => panic!("{event}: {other:?}"),
            }
        }
        // A whole event that cannot be read is not passed over, whatever
        // comes after it: a piece of the answer is gone.
        let body = stream(&[
            r#"{"choices":[{"delta":{"content":"rm -rf build"}}]}"#,
            r#"{"choices":[{"delta":{"content":" --dry-"#,
            r#"{"choices":[{"delta":{},"finish_reason":"stop"}]}"#,
            "[DONE]",
        ]);
        assert!(matches!(parse_stream(&body), Err(ReplyError::Malformed(_))));
        // A server that does not stream answers whole.
        let whole = br#"{"choices":[{"message":{"content":"Done."},"finish_reason":"stop"}]}"#;
        assert_eq!(parse_stream(whole).unwrap().content, "Done.");
        // And one that answers with something else altogether.
        assert!(matches!(
            parse_stream(b"<html>Bad Gateway</html>"),
            Err(ReplyError::Malformed(_))
        ));
        assert!(matches!(
            parse_stream(b"data: {not json}\n\ndata: also not\n\n"),
            Err(ReplyError::Malformed(_))
        ));
    }

    #[test]
    fn a_refusal_is_sorted_by_what_to_do_about_it() {
        let cases: [(u16, &str, ApiErrorKind); 12] = [
            (
                400,
                r#"{"error":{"message":"This model's maximum context length is 8192 tokens. However, you requested 9000 tokens","type":"BadRequestError","code":400}}"#,
                ApiErrorKind::ContextOverflow,
            ),
            (
                400,
                r#"{"error":{"message":"too long","type":"invalid_request_error","code":"context_length_exceeded"}}"#,
                ApiErrorKind::ContextOverflow,
            ),
            (
                400,
                r#"{"error":{"message":"the request exceeds the available context size, try increasing it","type":"exceed_context_size_error","code":400}}"#,
                ApiErrorKind::ContextOverflow,
            ),
            (
                500,
                r#"{"error":{"message":"prompt is too long for the context window"}}"#,
                ApiErrorKind::ContextOverflow,
            ),
            (
                400,
                r#"{"error":{"message":"tools is not supported by this model","type":"invalid_request_error"}}"#,
                ApiErrorKind::Rejected,
            ),
            (
                401,
                r#"{"error":{"message":"Incorrect API key"}}"#,
                ApiErrorKind::Unauthorized,
            ),
            (403, "", ApiErrorKind::Unauthorized),
            (
                404,
                r#"{"error":{"message":"model \"nope\" not found, try pulling it first"}}"#,
                ApiErrorKind::NotFound,
            ),
            (
                429,
                r#"{"error":{"message":"slow down"}}"#,
                ApiErrorKind::RateLimited,
            ),
            (
                503,
                r#"{"error":{"message":"Loading model","type":"unavailable_error","code":503}}"#,
                ApiErrorKind::Unavailable,
            ),
            (502, "<html>Bad Gateway</html>", ApiErrorKind::Unavailable),
            (422, r#"{"detail":"unprocessable"}"#, ApiErrorKind::Rejected),
        ];
        for (status, body, kind) in cases {
            let error = classify(status, None, body.as_bytes());
            assert_eq!(error.kind, kind, "{status} {body}");
            assert_eq!(error.status, status);
            assert!(!error.message.is_empty());
            assert_eq!(
                kind.is_transient(),
                matches!(kind, ApiErrorKind::RateLimited | ApiErrorKind::Unavailable)
            );
        }
        // Ollama's own way of saying it.
        let error = classify(404, None, br#"{"error":"model 'x' not found"}"#);
        assert_eq!(error.message, "model 'x' not found");
        // The time to wait, and a message cut to one line.
        let long = format!(
            "{{\"error\":{{\"message\":\"a\\n b {}\"}}}}",
            "x".repeat(1000)
        );
        let error = classify(429, Some(" 30 "), long.as_bytes());
        assert_eq!(error.retry_after_secs, Some(30));
        assert!(error.message.starts_with("a b xxx"));
        assert_eq!(error.message.chars().count(), MAX_MESSAGE_CHARS + 1);
        assert_eq!(
            classify(429, Some("Wed, 21 Oct"), b"").retry_after_secs,
            None
        );
        assert_eq!(classify(500, None, b"").message, "no message");
    }

    #[test]
    fn arguments_are_an_object_or_the_model_is_told_why_not() {
        assert_eq!(parse_arguments("").unwrap(), Map::new());
        assert_eq!(parse_arguments("  \n").unwrap(), Map::new());
        assert_eq!(parse_arguments("{}").unwrap(), Map::new());
        let arguments = parse_arguments(r#"{"path": "a.rs", "from": 3}"#).unwrap();
        assert_eq!(arguments["path"], json!("a.rs"));
        assert_eq!(arguments["from"], json!(3));
        for (raw, needle) in [
            (r#"{"path": "a.rs""#, "not valid JSON"),
            ("path=a.rs", "not valid JSON"),
            (r#""a.rs""#, "a string"),
            ("[1]", "an array"),
            ("null", "null"),
            ("3", "a number"),
            ("true", "a boolean"),
        ] {
            let message = parse_arguments(raw).unwrap_err();
            assert!(message.contains(needle), "{raw}: {message}");
        }
    }

    #[test]
    fn thinking_is_counted_once_and_not_taken_for_the_answer() {
        let whole = br#"{"choices":[{"message":{"content":"Done.","reasoning_content":"abcd","reasoning":"abcd"},"finish_reason":"stop"}]}"#;
        let stream = b"data: {\"choices\":[{\"delta\":{\"reasoning\":\"ab\"}}]}\n\ndata: {\"choices\":[{\"delta\":{\"reasoning\":\"cd\"}}]}\n\ndata: {\"choices\":[{\"delta\":{\"content\":\"Done.\"},\"finish_reason\":\"stop\"}]}\n\n";
        for reply in [parse_reply(whole), parse_stream(stream)] {
            let reply = reply.unwrap();
            assert_eq!((reply.content.as_str(), reply.thinking_bytes), ("Done.", 4));
        }
    }
}
