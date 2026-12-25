//! The loop of a session, played against models and functions that are
//! scripts: every way out, and that there is no way to stay in.

#![allow(clippy::unwrap_used, reason = "test code")]

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;

use proptest::prelude::*;
use serde_json::{Map, Value, json};
use treadmill_agent::Cancel;
use treadmill_agent::chat::{
    ApiError, ApiErrorKind, ChatRequest, Finish, Message, Reply, TokenUsage, ToolCall, ToolSpec,
};
use treadmill_agent::session::{
    Asked, Clock, Hands, Limits, Model, Opening, Session, Stop, Stuck, compact, run,
};
use treadmill_agent::tools::ToolOutcome;

/// A clock that moves only when it is told to.
#[derive(Default)]
struct Time {
    now: Cell<Duration>,
    slept: RefCell<Vec<Duration>>,
}

impl Clock for Time {
    fn elapsed(&self) -> Duration {
        self.now.get()
    }

    fn sleep(&self, duration: Duration, _: &Cancel) {
        self.slept.borrow_mut().push(duration);
        self.now.set(self.now.get() + duration);
    }
}

/// A model that says what its script says, and the last line for ever.
struct Script {
    lines: Vec<Asked>,
    at: usize,
    time: Rc<Time>,
    /// How long each answer takes.
    takes: Duration,
    seen: Vec<ChatRequest>,
    cancel_at: Option<(usize, Cancel)>,
}

impl Script {
    fn new(time: &Rc<Time>, lines: Vec<Asked>) -> Self {
        Self {
            lines,
            at: 0,
            time: Rc::clone(time),
            takes: Duration::from_secs(1),
            seen: Vec::new(),
            cancel_at: None,
        }
    }
}

impl Model for Script {
    fn ask(&mut self, request: &ChatRequest, time_left: Duration, _: &Cancel) -> Asked {
        assert!(!time_left.is_zero(), "asked with no time left");
        self.seen.push(request.clone());
        self.time.now.set(self.time.now.get() + self.takes);
        let line = self.lines[self.at.min(self.lines.len() - 1)].clone();
        self.at += 1;
        if let Some((at, cancel)) = &self.cancel_at
            && *at == self.at
        {
            cancel.cancel();
        }
        line
    }
}

/// Functions that answer from a table: `ok` succeeds with its argument,
/// `fail` fails with it, `finish` finishes, `count` gives a new number
/// each time.
#[derive(Default)]
struct Table {
    calls: RefCell<Vec<String>>,
    counter: Cell<u32>,
    time: Rc<Time>,
    /// The time each call was given.
    time_left: RefCell<Vec<Duration>>,
}

impl Hands for Table {
    fn specs(&self) -> Vec<ToolSpec> {
        vec![ToolSpec {
            name: "ok".to_owned(),
            description: "Succeeds.".to_owned(),
            parameters: json!({"type": "object"}),
        }]
    }

    fn call(
        &self,
        name: &str,
        arguments: &Map<String, Value>,
        time_left: Duration,
        _: &Cancel,
    ) -> ToolOutcome {
        self.time_left.borrow_mut().push(time_left);
        self.calls.borrow_mut().push(name.to_owned());
        let text = arguments
            .get("x")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        match name {
            "ok" => ToolOutcome::Done(text),
            "slow" => {
                // Four seconds of work.
                self.time
                    .now
                    .set(self.time.now.get() + Duration::from_secs(4));
                ToolOutcome::Done(text)
            }
            "count" => {
                self.counter.set(self.counter.get() + 1);
                ToolOutcome::Done(self.counter.get().to_string())
            }
            "finish" => ToolOutcome::Finished(text),
            "stop" => ToolOutcome::Cancelled,
            _ => ToolOutcome::Failed(text),
        }
    }
}

fn reply(content: &str, calls: &[(&str, &str)], tokens: Option<(u64, u64)>) -> Asked {
    Asked::Reply(Reply {
        content: content.to_owned(),
        tool_calls: calls
            .iter()
            .enumerate()
            .map(|(at, (name, arguments))| ToolCall {
                id: format!("c{at}"),
                name: (*name).to_owned(),
                arguments: (*arguments).to_owned(),
            })
            .collect(),
        finish: if calls.is_empty() {
            Finish::Stop
        } else {
            Finish::ToolCalls
        },
        usage: tokens.map(|(prompt, completion)| TokenUsage {
            prompt,
            completion,
            cached: None,
        }),
        thinking_bytes: 0,
    })
}

fn call(name: &str, x: &str) -> Asked {
    reply("", &[(name, &json!({"x": x}).to_string())], Some((100, 10)))
}

fn refused(kind: ApiErrorKind, retry_after_secs: Option<u64>) -> Asked {
    Asked::Refused(ApiError {
        kind,
        status: 500,
        message: "no".to_owned(),
        retry_after_secs,
    })
}

const OPENING: Opening<'static> = Opening {
    model: "small",
    system: "Use the functions.",
    prompt: "Add a test.",
};

struct Played {
    session: Session,
    seen: Vec<ChatRequest>,
    calls: Vec<String>,
    slept: Vec<Duration>,
    time_left: Vec<Duration>,
}

fn play_with(
    lines: Vec<Asked>,
    limits: &Limits,
    prepare: impl FnOnce(&mut Script, &Cancel),
) -> Played {
    let time = Rc::new(Time::default());
    let mut model = Script::new(&time, lines);
    let cancel = Cancel::new();
    prepare(&mut model, &cancel);
    let table = Table {
        time: Rc::clone(&time),
        ..Table::default()
    };
    let session = run(&OPENING, &mut model, &table, limits, &*time, &cancel);
    Played {
        session,
        seen: model.seen,
        time_left: table.time_left.into_inner(),
        calls: table.calls.into_inner(),
        slept: time.slept.borrow().clone(),
    }
}

fn play(lines: Vec<Asked>, limits: &Limits) -> Played {
    play_with(lines, limits, |_, _| {})
}

#[test]
fn a_session_goes_from_the_prompt_through_calls_to_finish() {
    let played = play(
        vec![
            reply(
                "Looking.",
                &[
                    ("ok", r#"{"x":"one"}"#),
                    ("fail", r#"{"x":"no such file"}"#),
                ],
                Some((100, 20)),
            ),
            call("count", ""),
            call("finish", "Added it."),
        ],
        &Limits::default(),
    );
    let session = &played.session;
    assert_eq!(session.stop, Stop::Finished("Added it.".to_owned()));
    assert_eq!((session.turns, session.calls, session.asks), (3, 4, 3));
    assert_eq!(
        session.usage,
        Some(TokenUsage {
            prompt: 300,
            completion: 40,
            cached: None
        })
    );
    assert_eq!(session.final_message(), Some("Added it."));
    assert!(!session.warned);
    assert_eq!(played.calls, ["ok", "fail", "count", "finish"]);

    // What the model was shown the second time: its own answer and the
    // result of each call under the call's name.
    let second = &played.seen[1];
    assert_eq!(second.model, "small");
    assert_eq!(second.tools.len(), 1);
    assert!(second.stream);
    assert_eq!(
        second.messages[0],
        Message::System("Use the functions.".to_owned())
    );
    assert_eq!(second.messages[1], Message::User("Add a test.".to_owned()));
    assert!(
        matches!(&second.messages[2], Message::Assistant { content, tool_calls } if content == "Looking." && tool_calls.len() == 2)
    );
    assert_eq!(
        second.messages[3],
        Message::Tool {
            call_id: "c0".to_owned(),
            content: "one".to_owned()
        }
    );
    assert_eq!(
        second.messages[4],
        Message::Tool {
            call_id: "c1".to_owned(),
            content: "error: no such file".to_owned()
        }
    );
    assert_eq!(second.messages.len(), 5);
    assert_eq!(session.messages.len(), 8);
}

#[test]
fn arguments_that_are_no_object_go_back_to_the_model_as_an_error() {
    let played = play(
        vec![
            reply("", &[("ok", r#"{"x": "one""#)], None),
            reply("", &[("ok", "[1]")], None),
            call("finish", ""),
        ],
        &Limits::default(),
    );
    assert_eq!(played.session.stop, Stop::Finished(String::new()));
    // Neither was carried out.
    assert_eq!(played.calls, ["finish"]);
    assert_eq!(played.session.calls, 1);
    assert_eq!(
        played.session.usage,
        Some(TokenUsage {
            prompt: 100,
            completion: 10,
            cached: None
        })
    );
    let Message::Tool { content, .. } = &played.seen[1].messages[3] else {
        panic!("{:?}", played.seen[1].messages);
    };
    assert!(
        content.starts_with("error: the arguments are not valid JSON"),
        "{content}"
    );
    // No summary: the last thing the model wrote is none either.
    assert_eq!(played.session.final_message(), None);
}

#[test]
fn every_limit_ends_the_session() {
    let limits = Limits {
        max_turns: 4,
        ..Limits::default()
    };
    let played = play(vec![call("count", "")], &limits);
    assert_eq!(played.session.stop, Stop::TurnLimit);
    assert_eq!((played.session.turns, played.session.asks), (4, 4));

    let limits = Limits {
        max_tokens: 300,
        ..Limits::default()
    };
    let played = play(vec![call("count", "")], &limits);
    assert_eq!(played.session.stop, Stop::TokenLimit);
    // 110 tokens a turn: the third turn is the one that goes over.
    assert_eq!(played.session.turns, 3);

    let limits = Limits {
        max_time: Duration::from_secs(5),
        ..Limits::default()
    };
    let played = play(vec![call("count", "")], &limits);
    assert_eq!(played.session.stop, Stop::TimeLimit);
    assert_eq!(played.session.turns, 5);

    // One answer that asks for more work than there is time for: every
    // call is told how much time is left, and none is started after the
    // time is up.
    let limits = Limits {
        max_time: Duration::from_secs(10),
        ..Limits::default()
    };
    let slow = [("slow", "{}"); 5];
    let played = play(vec![reply("", &slow, Some((100, 10)))], &limits);
    assert_eq!(played.session.stop, Stop::TimeLimit);
    assert_eq!(played.calls, ["slow"; 3]);
    assert_eq!(
        played.time_left,
        [9, 5, 1].map(Duration::from_secs),
        "the answer took a second, each call four"
    );
    assert_eq!((played.session.turns, played.session.asks), (1, 1));

    // A server that counts no tokens is bounded by turns.
    let limits = Limits {
        max_turns: 7,
        max_tokens: 1,
        ..Limits::default()
    };
    let played = play(vec![reply("", &[("count", "{}")], None)], &limits);
    assert_eq!(played.session.stop, Stop::TurnLimit);
    assert_eq!(played.session.usage, None);
}

#[test]
fn a_model_that_goes_in_circles_is_told_once_and_then_stopped() {
    for (lines, stuck, turns) in [
        (vec![call("ok", "same")], Stuck::SameCall, 6),
        // Different calls, the same failure.
        (
            vec![
                call("fail", "denied"),
                reply("", &[("other", r#"{"x":"denied"}"#)], None),
                reply("", &[("third", r#"{"x":"denied"}"#)], None),
                reply("", &[("a", r#"{"x":"denied"}"#)], None),
                reply("", &[("b", r#"{"x":"denied"}"#)], None),
                reply("", &[("c", r#"{"x":"denied"}"#)], None),
            ],
            Stuck::SameError,
            6,
        ),
        (
            vec![
                call("ok", "this"),
                call("ok", "that"),
                call("ok", "this"),
                call("ok", "that"),
                call("ok", "this"),
                call("ok", "that"),
                call("ok", "this"),
                call("ok", "that"),
                call("ok", "this"),
                call("ok", "that"),
                call("ok", "this"),
                call("ok", "that"),
            ],
            Stuck::BackAndForth,
            12,
        ),
        (
            vec![reply("I think I should look at the file.", &[], None)],
            Stuck::NoCalls,
            6,
        ),
    ] {
        let played = play(lines, &Limits::default());
        assert_eq!(played.session.stop, Stop::Stuck(stuck), "{stuck:?}");
        assert_eq!(played.session.turns, turns, "{stuck:?}");
        assert!(played.session.warned);
        assert_eq!(played.session.stop.name(), "stuck");
        // Told once, in words about this circle.
        let warnings: Vec<&Message> = played
            .session
            .messages
            .iter()
            .skip(2)
            .filter(|message| matches!(message, Message::User(_)))
            .collect();
        match stuck {
            // Every answer without a call is answered; the first three
            // lead to the warning, which is the same sentence.
            Stuck::NoCalls => assert_eq!(warnings.len(), 5),
            _ => assert_eq!(warnings.len(), 1, "{stuck:?}"),
        }
    }
}

/// The same answer, ended by the limit on one answer.
fn cut(asked: Asked) -> Asked {
    match asked {
        Asked::Reply(reply) => Asked::Reply(Reply {
            finish: Finish::Length,
            ..reply
        }),
        other => other,
    }
}

#[test]
fn a_model_whose_answer_was_cut_off_is_told_so() {
    let told = |request: &ChatRequest| match request.messages.last() {
        Some(Message::User(text) | Message::Tool { content: text, .. }) => text.clone(),
        other => panic!("{other:?}"),
    };
    let played = play(
        vec![
            // All of it thinking, which the server does not show.
            cut(reply("", &[], Some((100, 16_384)))),
            // The end of a call is missing, and all of one's arguments.
            cut(reply("", &[("ok", r#"{"x": "one""#)], None)),
            cut(reply("", &[("finish", "")], None)),
            // A call that is whole is carried out, cut off or not.
            cut(reply("Now", &[("ok", r#"{"x": "two"}"#)], None)),
            call("finish", "Done."),
        ],
        &Limits::default(),
    );
    assert_eq!(played.calls, ["ok", "finish"]);
    for seen in &played.seen[1..4] {
        let said = told(seen);
        assert!(said.contains("Your answer was cut off"), "{said}");
    }
    assert_eq!(told(&played.seen[4]), "two");
    assert_eq!(played.session.stop, Stop::Finished("Done.".to_owned()));
}

#[test]
fn answers_that_are_cut_off_every_time_end_the_call_with_that_reason() {
    let whole = cut(reply("", &[("ok", r#"{"x": "one""#)], None));
    for lines in [
        vec![cut(reply("", &[], None))],
        vec![whole.clone()],
        vec![cut(reply("", &[], None)), whole.clone(), whole],
    ] {
        let played = play(lines, &Limits::default());
        assert_eq!(played.session.stop, Stop::Stuck(Stuck::CutOff));
        assert_eq!(played.session.turns, 6);
    }
    // Among answers that merely have no call, it is that.
    let mixed = vec![cut(reply("", &[], None)), reply("Well.", &[], None)];
    let played = play(mixed, &Limits::default());
    assert_eq!(played.session.stop, Stop::Stuck(Stuck::NoCalls));
}

#[test]
fn tokens_the_server_had_from_before_do_not_count_against_the_limit() {
    let limits = Limits {
        max_tokens: 300,
        max_turns: 20,
        ..Limits::default()
    };
    let turn = |cached| {
        let mut asked = call("count", "");
        if let Asked::Reply(Reply {
            usage: Some(usage), ..
        }) = &mut asked
        {
            usage.cached = cached;
        }
        asked
    };
    // 20 new ones, and 10 in the answer: ten turns instead of three.
    let played = play(vec![turn(Some(80))], &limits);
    assert_eq!(played.session.stop, Stop::TokenLimit);
    assert_eq!(played.session.turns, 10);
    let usage = played.session.usage.unwrap();
    assert_eq!((usage.prompt, usage.cached), (1000, Some(800)));
    assert_eq!(usage.fresh(), 300);

    // A server that claims to have had more than was sent.
    let played = play(vec![turn(Some(u64::MAX))], &limits);
    assert_eq!(played.session.stop, Stop::TurnLimit);
}

#[test]
fn a_model_that_changes_its_way_after_the_warning_goes_on() {
    let played = play(
        vec![
            call("ok", "same"),
            call("ok", "same"),
            call("ok", "same"),
            // Told. Two more of the same are not yet a circle again.
            call("ok", "same"),
            call("ok", "same"),
            call("count", ""),
            call("count", ""),
            call("count", ""),
            call("count", ""),
            call("finish", "Done."),
        ],
        &Limits::default(),
    );
    assert_eq!(played.session.stop, Stop::Finished("Done.".to_owned()));
    assert!(played.session.warned);
    assert_eq!(played.session.turns, 10);
}

#[test]
fn the_same_call_with_a_new_result_each_time_is_no_circle() {
    let limits = Limits {
        max_turns: 20,
        ..Limits::default()
    };
    let played = play(vec![call("count", "")], &limits);
    assert_eq!(played.session.stop, Stop::TurnLimit);
    assert!(!played.session.warned);
}

#[test]
fn a_server_that_fails_is_asked_again_a_few_times_with_longer_waits() {
    let played = play(
        vec![
            refused(ApiErrorKind::Unavailable, None),
            Asked::Cut,
            Asked::Failed("connection refused".to_owned()),
            refused(ApiErrorKind::RateLimited, Some(30)),
            call("finish", "Done."),
        ],
        &Limits::default(),
    );
    assert_eq!(played.session.stop, Stop::Finished("Done.".to_owned()));
    assert_eq!((played.session.turns, played.session.asks), (1, 5));
    assert_eq!(played.slept, [2, 4, 8, 30].map(Duration::from_secs));
    // The same question each time.
    assert!(played.seen.windows(2).all(|pair| pair[0] == pair[1]));

    let played = play(
        vec![Asked::Failed("connection refused".to_owned())],
        &Limits::default(),
    );
    assert_eq!(
        played.session.stop,
        Stop::Unreachable("connection refused".to_owned())
    );
    assert_eq!((played.session.turns, played.session.asks), (0, 6));
    assert_eq!(played.slept, [2, 4, 8, 16, 32].map(Duration::from_secs));

    let played = play(
        vec![refused(ApiErrorKind::RateLimited, Some(3600))],
        &Limits::default(),
    );
    assert_eq!(
        played.session.stop,
        Stop::RateLimited {
            retry_after_secs: Some(3600)
        }
    );
    // No wait inside a session is longer than a minute.
    assert_eq!(played.slept, [60; 5].map(Duration::from_secs));

    // Failures in a row are what counts: an answer in between starts the
    // count again.
    let mut lines = Vec::new();
    for _ in 0..4 {
        lines.extend([Asked::Cut, Asked::Cut, Asked::Cut, call("count", "")]);
    }
    lines.push(call("finish", ""));
    let played = play(lines, &Limits::default());
    assert_eq!(played.session.stop, Stop::Finished(String::new()));
    assert_eq!(played.session.asks, 17);

    // A wait does not go past the end of the session.
    let limits = Limits {
        max_time: Duration::from_secs(10),
        ..Limits::default()
    };
    let played = play(vec![Asked::Cut], &limits);
    assert_eq!(played.session.stop, Stop::TimeLimit);
    assert_eq!(played.slept, [2, 4, 1].map(Duration::from_secs));
}

#[test]
fn what_waiting_cannot_mend_ends_the_session_at_once() {
    for kind in [
        ApiErrorKind::Unauthorized,
        ApiErrorKind::NotFound,
        ApiErrorKind::Rejected,
    ] {
        let played = play(vec![refused(kind, None)], &Limits::default());
        assert!(matches!(&played.session.stop, Stop::Refused(error) if error.kind == kind));
        assert_eq!(played.session.asks, 1);
        assert!(played.slept.is_empty());
    }
    let played = play(
        vec![
            call("count", ""),
            refused(ApiErrorKind::ContextOverflow, None),
        ],
        &Limits::default(),
    );
    assert_eq!(played.session.stop, Stop::ContextFull);
    assert_eq!(played.session.turns, 1);

    // A server that drops what does not fit, and says nothing.
    let limits = Limits {
        context_window: Some(4096),
        ..Limits::default()
    };
    let played = play(
        vec![
            call("count", ""),
            reply("", &[("count", "{}")], Some((4096, 5))),
            call("finish", ""),
        ],
        &limits,
    );
    assert_eq!(played.session.stop, Stop::ContextFull);
    assert_eq!(played.session.turns, 2);
    // The calls of that answer are not carried out: the model made them
    // without seeing everything.
    assert_eq!(played.calls, ["count"]);
}

#[test]
fn a_stopping_engine_ends_the_session_wherever_it_is() {
    // Before the first question.
    let played = play_with(vec![call("count", "")], &Limits::default(), |_, cancel| {
        cancel.cancel()
    });
    assert_eq!(played.session.stop, Stop::Cancelled);
    assert_eq!(played.session.asks, 0);
    // Between two questions.
    let played = play_with(
        vec![call("count", "")],
        &Limits::default(),
        |model, cancel| {
            model.cancel_at = Some((2, cancel.clone()));
        },
    );
    assert_eq!(played.session.stop, Stop::Cancelled);
    assert_eq!(played.session.asks, 2);
    // While the model is asked, and while a program runs.
    let played = play(
        vec![call("count", ""), Asked::Cancelled],
        &Limits::default(),
    );
    assert_eq!(played.session.stop, Stop::Cancelled);
    let played = play(vec![call("stop", "")], &Limits::default());
    assert_eq!(played.session.stop, Stop::Cancelled);
}

#[test]
fn the_last_words_are_the_summary_or_the_last_text() {
    let played = play(
        vec![
            reply("First thoughts.", &[("count", "{}")], None),
            reply("Nearly there.", &[("finish", "{}")], None),
        ],
        &Limits::default(),
    );
    assert_eq!(played.session.final_message(), Some("Nearly there."));
    let names = [
        Stop::Finished(String::new()),
        Stop::TurnLimit,
        Stop::TokenLimit,
        Stop::TimeLimit,
        Stop::Stuck(Stuck::SameCall),
        Stop::ContextFull,
        Stop::RateLimited {
            retry_after_secs: None,
        },
        Stop::Unreachable(String::new()),
        Stop::Cancelled,
    ]
    .map(|stop| stop.name());
    assert_eq!(
        names,
        [
            "finished",
            "turn_limit",
            "token_limit",
            "time_limit",
            "stuck",
            "context_full",
            "rate_limited",
            "unreachable",
            "cancelled"
        ]
    );
    assert_eq!(
        [
            Stuck::SameCall,
            Stuck::SameError,
            Stuck::BackAndForth,
            Stuck::NoCalls
        ]
        .map(Stuck::name),
        ["same_call", "same_error", "back_and_forth", "no_calls"]
    );
}

/// An argument long enough to be worth taking out of a conversation. The
/// functions of the table give their argument back, so this is a long
/// result as well.
const LONG: &str = "0123456789012345678901234567890123456789012345678901234567890123456789012345678901234567890123456789\
                    0123456789012345678901234567890123456789012345678901234567890123456789012345678901234567890123456789\
                    0123456789012345678901234567890123456789012345678901234567890123456789012345678901234567890123456789\
                    0123456789012345678901234567890123456789012345678901234567890123456789012345678901234567890123456789\
                    0123456789012345678901234567890123456789012345678901234567890123456789012345678901234567890123456789";

fn line() -> impl Strategy<Value = Asked> {
    let name = prop_oneof![Just("ok"), Just("fail"), Just("count"), Just("nope")];
    let x = prop_oneof![Just("a"), Just("b"), Just(""), Just(LONG)];
    prop_oneof![
        1 => Just(refused(ApiErrorKind::ContextOverflow, None)),
        6 => (name.clone(), x.clone()).prop_map(|(name, x)| call(name, x)),
        2 => (name, x).prop_map(|(name, x)| reply("", &[(name, &json!({"x": x}).to_string())], None)),
        2 => Just(reply("Thinking.", &[], Some((50, 5)))),
        1 => Just(reply("", &[("ok", "not json")], None)),
        1 => Just(reply("", &[("ok", "{}"), ("count", "{}"), ("fail", "{}")], Some((10, 1)))),
        1 => Just(Asked::Cut),
        1 => Just(Asked::Failed("down".to_owned())),
        1 => Just(refused(ApiErrorKind::Unavailable, None)),
        1 => Just(refused(ApiErrorKind::RateLimited, Some(1))),
    ]
}

proptest! {
    /// Whatever a model does, as long as it never finishes and the server
    /// never gives a final refusal: the session ends, within the number of
    /// questions its limits allow, and none of its limits is passed.
    #[test]
    fn no_model_keeps_a_session_going(
        lines in proptest::collection::vec(line(), 1..40),
        max_turns in 0_u32..30,
        max_failures in 0_u32..4,
        max_tokens in 0_u64..3000,
        max_secs in 0_u64..200,
        repeat_threshold in 0_u32..5,
        takes in 0_u64..3,
        context_window in prop_oneof![Just(None), (1_u64..400).prop_map(Some)],
        compact_percent in 0_u8..120,
        keep_results in 0_usize..4,
    ) {
        let limits = Limits {
            max_turns,
            max_failures,
            max_tokens,
            max_time: Duration::from_secs(max_secs),
            repeat_threshold,
            context_window,
            compact_percent,
            keep_results,
            ..Limits::default()
        };
        let played = play_with(lines, &limits, |model, _| model.takes = Duration::from_secs(takes));
        let session = &played.session;

        prop_assert!(!matches!(session.stop, Stop::Finished(_) | Stop::Refused(_) | Stop::Cancelled), "{:?}", session.stop);
        // Room is made once per turn or failed attempt at most.
        prop_assert!(session.compactions <= session.asks);
        prop_assert!(session.turns <= max_turns);
        let bound = (u64::from(max_turns) + 1) * (u64::from(max_failures) + 1);
        prop_assert!(u64::from(session.asks) <= bound, "{} asks, bound {bound}", session.asks);
        prop_assert_eq!(played.seen.len(), usize::try_from(session.asks).unwrap());
        // Tokens: only the turn that reached the limit may have gone over.
        if let Some(usage) = session.usage {
            let last = 110;
            prop_assert!(usage.prompt + usage.completion < max_tokens + last);
        }
        // What stopped it is true.
        match &session.stop {
            Stop::TurnLimit => prop_assert_eq!(session.turns, max_turns),
            Stop::Stuck(_) => prop_assert!(session.warned),
            _ => {}
        }
        // Every call the model made got exactly one answer, under its name,
        // as long as the conversation went on.
        let mut open: Vec<String> = Vec::new();
        for message in &session.messages {
            match message {
                Message::Assistant { tool_calls, .. } => {
                    prop_assert!(open.is_empty(), "calls left unanswered: {open:?}");
                    open = tool_calls.iter().map(|call| call.id.clone()).collect();
                }
                Message::Tool { call_id, .. } => {
                    prop_assert_eq!(Some(call_id), open.first());
                    open.remove(0);
                }
                Message::User(_) | Message::System(_) => prop_assert!(open.is_empty()),
            }
        }
        // The exceptions: the time ran out between an answer and its
        // calls, or the answer was given without the whole conversation.
        // Nothing is asked after that, so nothing is left hanging.
        prop_assert!(
            open.is_empty() || matches!(session.stop, Stop::TimeLimit | Stop::ContextFull),
            "{open:?}"
        );
    }
}

fn tool(id: &str, content: &str) -> Message {
    Message::Tool {
        call_id: id.to_owned(),
        content: content.to_owned(),
    }
}

fn asked(calls: &[(&str, &str, &str)]) -> Message {
    Message::Assistant {
        content: String::new(),
        tool_calls: calls
            .iter()
            .map(|(id, name, arguments)| ToolCall {
                id: (*id).to_owned(),
                name: (*name).to_owned(),
                arguments: (*arguments).to_owned(),
            })
            .collect(),
    }
}

#[test]
fn room_is_made_by_taking_out_old_results_and_what_was_written_into_old_calls() {
    let written = json!({"path": "a.txt", "content": LONG}).to_string();
    let original = vec![
        Message::System("Use the functions.".to_owned()),
        Message::User(LONG.to_owned()),
        asked(&[("c1", "read_file", r#"{"path":"a.txt"}"#)]),
        tool("c1", LONG),
        asked(&[("c2", "write_file", &written), ("c3", "list_dir", "{}")]),
        tool("c2", "wrote a.txt"),
        tool("c3", LONG),
        Message::User("You are going in circles.".to_owned()),
        asked(&[("c4", "write_file", &written)]),
        tool("c4", LONG),
    ];

    let mut messages = original.clone();
    let saved = compact(&mut messages, 1);

    let before: usize = original.iter().map(|m| m.to_json().to_string().len()).sum();
    let after: usize = messages.iter().map(|m| m.to_json().to_string().len()).sum();
    assert!(saved > 1000, "{saved}");
    assert_eq!(before - after, saved);
    // What a person and the engine said stays, however long.
    assert_eq!(messages[..3], original[..3]);
    assert_eq!(messages[7], original[7]);
    // Old results are replaced by a note of their length; short ones stay.
    assert_eq!(
        messages[3],
        tool(
            "c1",
            "[removed to make room: this result was 500 bytes long. Call the function again if \
             you need it.]"
        )
    );
    assert_eq!(messages[5], original[5]);
    assert_ne!(messages[6], original[6]);
    // The long text written into an old call goes too, and the arguments
    // stay an object with the short ones as they were.
    let Message::Assistant { tool_calls, .. } = &messages[4] else {
        panic!()
    };
    let arguments: Value = serde_json::from_str(&tool_calls[0].arguments).unwrap();
    assert_eq!(arguments["path"], "a.txt");
    assert_eq!(arguments["content"], "[removed to make room: 500 bytes]");
    assert_eq!(tool_calls[1].arguments, "{}");
    // The latest call and its result are untouched.
    assert_eq!(messages[8..], original[8..]);

    // Nothing is taken twice.
    let once = messages.clone();
    assert_eq!(compact(&mut messages, 1), 0);
    assert_eq!(messages, once);
    // With every result kept there is nothing to take.
    let mut messages = original.clone();
    assert_eq!(compact(&mut messages, 4), 0);
    assert_eq!(messages, original);
    // An answer whose calls are not all old keeps what it wrote: one of
    // its results is still there to be read against it.
    let mut messages = original.clone();
    assert!(compact(&mut messages, 2) > 0);
    assert_ne!(messages[3], original[3]);
    assert_eq!(messages[4..], original[4..]);
    let mut messages = original.clone();
    // With none kept, the last one goes as well.
    assert!(compact(&mut messages, 0) > saved);
    assert!(
        matches!(&messages[9], Message::Tool { content, .. } if content.starts_with("[removed"))
    );
}

#[test]
fn a_conversation_that_gets_full_loses_its_old_results_before_the_next_question() {
    let limits = Limits {
        context_window: Some(1000),
        compact_percent: 70,
        keep_results: 1,
        ..Limits::default()
    };
    let long = |tokens| {
        reply(
            "",
            &[("ok", &json!({"x": LONG}).to_string())],
            Some((tokens, 10)),
        )
    };
    let played = play(
        vec![
            long(100),
            long(300),
            long(695),
            long(400),
            call("finish", "Done."),
        ],
        &limits,
    );

    assert_eq!(played.session.stop, Stop::Finished("Done.".to_owned()));
    assert_eq!(played.session.compactions, 1);
    assert_eq!(played.calls, ["ok", "ok", "ok", "ok", "finish"]);
    let results = |request: &ChatRequest| -> Vec<bool> {
        request
            .messages
            .iter()
            .filter_map(|message| match message {
                Message::Tool { content, .. } => Some(content.starts_with("[removed")),
                _ => None,
            })
            .collect()
    };
    // Up to the third question nothing is taken: 310 of 1000 tokens is
    // not full. The third answer was given at 705.
    assert_eq!(results(&played.seen[2]), [false, false]);
    // The fourth question has the latest result and notes for the others.
    assert_eq!(results(&played.seen[3]), [true, true, false]);
    // Nothing more is taken while there is room again.
    assert_eq!(results(&played.seen[4]), [true, true, false, false]);

    // Switched off, nothing is taken.
    let off = Limits {
        compact_percent: 100,
        ..limits
    };
    let played = play(
        vec![long(100), long(300), long(695), call("finish", "")],
        &off,
    );
    assert_eq!(played.session.compactions, 0);
    assert_eq!(results(&played.seen[3]), [false, false, false]);
}

#[test]
fn a_result_the_model_has_not_seen_is_taken_out_only_when_nothing_else_helps() {
    let limits = Limits {
        context_window: Some(1000),
        compact_percent: 70,
        keep_results: 1,
        ..Limits::default()
    };
    let argument = json!({"x": LONG}).to_string();
    let calls = |count: usize, tokens| {
        reply(
            "",
            &vec![("ok", argument.as_str()); count],
            Some((tokens, 10)),
        )
    };
    let results = |request: &ChatRequest| -> Vec<bool> {
        request
            .messages
            .iter()
            .filter_map(|message| match message {
                Message::Tool { content, .. } => Some(content.starts_with("[removed")),
                _ => None,
            })
            .collect()
    };
    // The answer that filled the conversation made three calls at once.
    let played = play(
        vec![calls(1, 100), calls(3, 700), call("finish", "Done.")],
        &limits,
    );
    assert_eq!(results(&played.seen[2]), [true, false, false, false]);

    // The server will not take it: what was read goes first, and what was
    // not only when the server still says no.
    let too_long = || refused(ApiErrorKind::ContextOverflow, None);
    let played = play(
        vec![
            calls(1, 100),
            calls(3, 200),
            too_long(),
            too_long(),
            call("finish", "Done."),
        ],
        &limits,
    );
    assert_eq!(played.session.stop, Stop::Finished("Done.".to_owned()));
    assert_eq!(results(&played.seen[3]), [true, false, false, false]);
    assert_eq!(results(&played.seen[4]), [true, true, true, false]);
}

#[test]
fn a_conversation_the_server_will_not_take_is_shortened_and_sent_again() {
    let long = || {
        reply(
            "",
            &[("ok", &json!({"x": LONG}).to_string())],
            Some((100, 10)),
        )
    };
    // The server says it is too long.
    let played = play(
        vec![
            long(),
            long(),
            long(),
            refused(ApiErrorKind::ContextOverflow, None),
            call("finish", "Done."),
        ],
        &Limits::default(),
    );
    assert_eq!(played.session.stop, Stop::Finished("Done.".to_owned()));
    assert_eq!((played.session.turns, played.session.asks), (4, 5));
    assert_eq!(played.session.compactions, 1);
    let size = |request: &ChatRequest| request.to_json().to_string().len();
    assert!(size(&played.seen[4]) + 1500 < size(&played.seen[3]));
    // Not at once: the question waits for nothing, and it is the same one.
    assert_eq!(played.slept, Vec::<Duration>::new());

    // It says so again and again: when nothing is left to take, that is
    // the end.
    let played = play(
        vec![
            long(),
            long(),
            long(),
            refused(ApiErrorKind::ContextOverflow, None),
        ],
        &Limits::default(),
    );
    assert_eq!(played.session.stop, Stop::ContextFull);
    assert_eq!((played.session.turns, played.session.asks), (3, 5));

    // The server cut the conversation without a word. The answer it gave
    // then is thrown away with its calls, and asked for again.
    let limits = Limits {
        context_window: Some(4096),
        ..Limits::default()
    };
    let played = play(
        vec![
            long(),
            long(),
            reply("", &[("count", "{}")], Some((4096, 5))),
            call("finish", "Done."),
        ],
        &limits,
    );
    assert_eq!(played.session.stop, Stop::Finished("Done.".to_owned()));
    assert_eq!(played.calls, ["ok", "ok", "finish"]);
    assert_eq!(played.session.compactions, 1);
    assert!(
        !played.session.messages.iter().any(|message| matches!(
            message,
            Message::Assistant { tool_calls, .. } if tool_calls.iter().any(|call| call.name == "count")
        )),
        "the answer given without the whole conversation is on record"
    );
}
