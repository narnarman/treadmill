//! Properties of reading a model server's answers: whatever arrives is read
//! without a panic, and an answer is the same however the server cut it
//! into events.

#![allow(clippy::unwrap_used, reason = "test code")]

use proptest::prelude::*;
use serde_json::json;
use treadmill_agent::chat::{
    Finish, Reply, ReplyError, TokenUsage, ToolCall, classify, parse_arguments, parse_reply,
    parse_stream,
};

/// Text with the characters that make trouble in JSON and in a stream of
/// lines.
fn text() -> impl Strategy<Value = String> {
    proptest::collection::vec(
        prop_oneof![
            Just("a".to_owned()),
            Just(" ".to_owned()),
            Just("\n".to_owned()),
            Just("\r\n".to_owned()),
            Just("\"".to_owned()),
            Just("\\".to_owned()),
            Just("data: ".to_owned()),
            Just("[DONE]".to_owned()),
            Just("{".to_owned()),
            Just("}".to_owned()),
            Just("한".to_owned()),
            Just("🙂".to_owned()),
            "[a-z0-9_ ]{0,6}",
        ],
        0..8,
    )
    .prop_map(|parts| parts.concat())
}

fn tool_call() -> impl Strategy<Value = ToolCall> {
    ("[a-z_]{1,8}", text()).prop_map(|(name, arguments)| ToolCall {
        id: String::new(),
        name,
        arguments,
    })
}

fn reply() -> impl Strategy<Value = Reply> {
    (
        text(),
        proptest::collection::vec(tool_call(), 0..4),
        prop_oneof![
            Just(Finish::Stop),
            Just(Finish::Length),
            Just(Finish::ToolCalls)
        ],
        proptest::option::of((0_u64..100_000, 0_u64..100_000)),
    )
        .prop_map(|(content, mut tool_calls, finish, usage)| {
            for (at, call) in tool_calls.iter_mut().enumerate() {
                call.id = format!("id-{at}");
            }
            Reply {
                content,
                tool_calls,
                finish,
                usage: usage.map(|(prompt, completion)| TokenUsage {
                    prompt,
                    completion,
                    cached: None,
                }),
                thinking_bytes: 0,
            }
        })
}

fn finish_name(finish: &Finish) -> &'static str {
    match finish {
        Finish::Stop => "stop",
        Finish::Length => "length",
        _ => "tool_calls",
    }
}

/// Cuts `text` into pieces at the places `cuts` picks, on character
/// boundaries.
fn pieces(text: &str, cuts: &[usize]) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut at: Vec<usize> = cuts.iter().map(|cut| cut % (chars.len() + 1)).collect();
    at.push(0);
    at.push(chars.len());
    at.sort_unstable();
    at.dedup();
    at.windows(2)
        .map(|pair| chars[pair[0]..pair[1]].iter().collect())
        .collect()
}

/// The reply as a server might stream it: the text in pieces, then every
/// call with its arguments in pieces, the pieces of different calls mixed.
fn as_stream(reply: &Reply, cuts: &[usize], line_end: &str) -> Vec<u8> {
    let mut events = Vec::new();
    events.push(json!({"choices": [{"index": 0, "delta": {"role": "assistant", "content": ""}}]}));
    for piece in pieces(&reply.content, cuts) {
        events.push(json!({"choices": [{"index": 0, "delta": {"content": piece}}]}));
    }
    let mut rest: Vec<(usize, Vec<String>)> = Vec::new();
    for (index, call) in reply.tool_calls.iter().enumerate() {
        events.push(json!({"choices": [{"index": 0, "delta": {"tool_calls": [{
            "index": index, "id": call.id, "type": "function",
            "function": {"name": call.name, "arguments": ""},
        }]}}]}));
        let mut parts = pieces(&call.arguments, cuts);
        parts.reverse();
        rest.push((index, parts));
    }
    // Round robin over the calls, so that their pieces interleave.
    while rest.iter().any(|(_, parts)| !parts.is_empty()) {
        for (index, parts) in &mut rest {
            if let Some(part) = parts.pop() {
                events.push(json!({"choices": [{"index": 0, "delta": {"tool_calls": [{
                    "index": *index, "function": {"arguments": part},
                }]}}]}));
            }
        }
    }
    events.push(json!({"choices": [{"index": 0, "delta": {}, "finish_reason": finish_name(&reply.finish)}]}));
    if let Some(usage) = reply.usage {
        events.push(json!({"choices": [], "usage": {
            "prompt_tokens": usage.prompt, "completion_tokens": usage.completion,
        }}));
    }
    let mut body = String::new();
    for event in events {
        body.push_str("data: ");
        body.push_str(&event.to_string());
        body.push_str(line_end);
        body.push_str(line_end);
    }
    body.push_str("data: [DONE]");
    body.push_str(line_end);
    body.into_bytes()
}

fn as_whole(reply: &Reply) -> Vec<u8> {
    let calls: Vec<_> = reply
        .tool_calls
        .iter()
        .map(|call| {
            json!({"id": call.id, "type": "function",
                   "function": {"name": call.name, "arguments": call.arguments}})
        })
        .collect();
    let mut body = json!({"choices": [{
        "index": 0,
        "message": {"role": "assistant", "content": reply.content, "tool_calls": calls},
        "finish_reason": finish_name(&reply.finish),
    }]});
    if let Some(usage) = reply.usage {
        body["usage"] =
            json!({"prompt_tokens": usage.prompt, "completion_tokens": usage.completion});
    }
    body.to_string().into_bytes()
}

proptest! {
    #[test]
    fn nothing_a_server_sends_makes_the_reader_panic(body in proptest::collection::vec(any::<u8>(), 0..400)) {
        let _ = parse_reply(&body);
        let _ = parse_stream(&body);
        let _ = classify(400, None, &body);
        let _ = parse_arguments(&String::from_utf8_lossy(&body));
    }

    #[test]
    fn nothing_that_looks_like_a_stream_makes_the_reader_panic(body in text()) {
        let _ = parse_stream(body.as_bytes());
        let _ = parse_stream(format!("data: {body}\n\n").as_bytes());
        let _ = parse_reply(body.as_bytes());
    }

    #[test]
    fn an_answer_is_the_same_however_it_is_cut_into_events(
        reply in reply(),
        cuts in proptest::collection::vec(0_usize..64, 0..6),
        crlf in any::<bool>(),
    ) {
        let body = as_stream(&reply, &cuts, if crlf { "\r\n" } else { "\n" });
        prop_assert_eq!(parse_stream(&body), Ok(reply.clone()));
        prop_assert_eq!(parse_reply(&as_whole(&reply)), Ok(reply));
    }

    #[test]
    fn a_stream_that_breaks_off_is_cut_or_the_whole_answer(
        reply in reply(),
        cuts in proptest::collection::vec(0_usize..64, 0..6),
        end in 0_usize..4000,
    ) {
        let body = as_stream(&reply, &cuts, "\n");
        let end = end % (body.len() + 1);
        match parse_stream(&body[..end]) {
            // From the reason on, everything the model wrote has arrived.
            Ok(read) => {
                prop_assert_eq!(read.content, reply.content);
                prop_assert_eq!(read.tool_calls, reply.tool_calls);
                prop_assert_eq!(read.finish, reply.finish);
            }
            Err(ReplyError::Cut { partial }) => {
                prop_assert!(reply.content.starts_with(&partial.content));
                prop_assert!(partial.tool_calls.len() <= reply.tool_calls.len());
                for (part, whole) in partial.tool_calls.iter().zip(&reply.tool_calls) {
                    prop_assert_eq!(&part.name, &whole.name);
                    prop_assert!(whole.arguments.starts_with(&part.arguments));
                }
            }
            Err(other) => prop_assert!(false, "{other:?}"),
        }
    }
}
