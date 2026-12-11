//! Reading what a call consumed from what the program printed.
//!
//! Each reader knows one program's output format. The formats belong to
//! other people and change without notice, so the readers take what they
//! recognize and ignore the rest: an unknown line, a missing field or a
//! value of an unexpected type costs that one piece of information and
//! nothing else. Nothing here can fail.
//!
//! The field names were taken from the programs' documentation; see the
//! preset files in `treadmill-core` for the pages and the day they were
//! read.

use serde_json::Value;
use treadmill_core::UsageParser;

use crate::AgentUsage;

/// What a reader found in a program's output.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Report {
    /// What the call consumed.
    pub(crate) usage: AgentUsage,
    /// The agent's last message.
    pub(crate) final_message: Option<String>,
    /// True when the program's own structured report says the call failed.
    pub(crate) failed: bool,
    /// The program's name for the failure, such as `error_max_turns`.
    pub(crate) error: Option<String>,
    /// Everything the program said about a failure. When `failed` is set,
    /// this is where a message about a used-up allowance is looked for.
    pub(crate) error_text: Option<String>,
    /// True when the program reported that its provider refused the request
    /// for being over a limit (HTTP 429).
    pub(crate) throttled: bool,
}

/// Reads `stdout` the way `parser` says.
pub(crate) fn read(parser: UsageParser, stdout: &[u8]) -> Report {
    match parser {
        UsageParser::None => Report::default(),
        UsageParser::ClaudeJson => claude(stdout),
        UsageParser::CodexJsonl => codex(stdout),
    }
}

/// The JSON objects that stand on a line of their own. Anything else on a
/// line is skipped: a notice printed by a wrapper script, the marker the
/// capture leaves where it cut a long stream, the half line next to it.
fn json_lines(output: &[u8]) -> impl Iterator<Item = Value> {
    output
        .split(|byte| *byte == b'\n')
        .map(<[u8]>::trim_ascii)
        .filter(|line| line.first() == Some(&b'{'))
        .filter_map(|line| serde_json::from_slice::<Value>(line).ok())
        .filter(Value::is_object)
}

fn text<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

/// A count: a whole number that is not negative, however it is written.
fn count(value: &Value, key: &str) -> Option<u64> {
    let number = value.get(key)?;
    number.as_u64().or_else(|| {
        let float = number.as_f64()?;
        // 2^53: every whole number up to here is exact in a float.
        let exact = float.fract() == 0.0 && (0.0..=9_007_199_254_740_992.0).contains(&float);
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "checked to be a whole number in range"
        )]
        exact.then_some(float as u64)
    })
}

/// Dollars to millionths of a dollar, rounded to the nearest one.
fn micro_dollars(dollars: f64) -> Option<u64> {
    let micros = (dollars * 1_000_000.0).round();
    // Far more than any call can cost, and exact in a float.
    let sane = micros.is_finite() && (0.0..=9_007_199_254_740_992.0).contains(&micros);
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "checked to be in range"
    )]
    sane.then_some(micros as u64)
}

/// Adds up the fields named `keys` of `value` that are there. `None` when
/// none of them is.
fn sum(value: &Value, keys: &[&str]) -> Option<u64> {
    keys.iter()
        .filter_map(|key| count(value, key))
        .reduce(u64::saturating_add)
}

fn add(total: &mut Option<u64>, more: Option<u64>) {
    if let Some(more) = more {
        *total = Some(total.unwrap_or(0).saturating_add(more));
    }
}

// ---------------------------------------------------------------------------
// Claude Code: `claude -p --output-format json` or `stream-json`
// ---------------------------------------------------------------------------

fn is_claude_result(value: &Value) -> bool {
    text(value, "type") == Some("result")
}

/// Claude Code ends a run with an object of type `result`. With
/// `stream-json` it is the last of many lines; with `json` it is the only
/// output, alone or as the last element of an array of messages. A run can
/// print more than one; the last one counts.
fn claude(stdout: &[u8]) -> Report {
    let result = json_lines(stdout)
        .filter(is_claude_result)
        .last()
        .or_else(|| match serde_json::from_slice::<Value>(stdout).ok()? {
            Value::Array(messages) => messages.into_iter().rev().find(is_claude_result),
            value => is_claude_result(&value).then_some(value),
        });
    let Some(result) = result else {
        return Report::default();
    };

    let mut usage = AgentUsage {
        turns: count(&result, "num_turns"),
        ..AgentUsage::default()
    };

    // `modelUsage` covers every model the run called, the ones called by
    // sub-agents too. `usage` covers the main conversation only, so it is
    // the second choice.
    let models: Vec<&Value> = result
        .get("modelUsage")
        .and_then(Value::as_object)
        .map(|models| models.values().collect())
        .unwrap_or_default();
    let mut model_cost: Option<f64> = None;
    for model in &models {
        add(
            &mut usage.tokens_in,
            sum(
                model,
                &[
                    "inputTokens",
                    "cacheReadInputTokens",
                    "cacheCreationInputTokens",
                ],
            ),
        );
        add(&mut usage.tokens_out, count(model, "outputTokens"));
        add(
            &mut usage.cached_tokens_in,
            count(model, "cacheReadInputTokens"),
        );
        if let Some(cost) = model.get("costUSD").and_then(Value::as_f64) {
            model_cost = Some(model_cost.unwrap_or(0.0) + cost);
        }
    }
    if usage.tokens_in.is_none()
        && usage.tokens_out.is_none()
        && let Some(main) = result.get("usage")
    {
        usage.tokens_in = sum(
            main,
            &[
                "input_tokens",
                "cache_read_input_tokens",
                "cache_creation_input_tokens",
            ],
        );
        usage.tokens_out = count(main, "output_tokens");
        usage.cached_tokens_in = count(main, "cache_read_input_tokens");
    }

    // The program computes the cost itself from a price list it carries.
    // It is an estimate of the bill, not the bill.
    usage.cost_micros = result
        .get("total_cost_usd")
        .and_then(Value::as_f64)
        .or(model_cost)
        .and_then(micro_dollars);
    usage.cost_is_estimate = usage.cost_micros.is_some();

    let failed = result.get("is_error").and_then(Value::as_bool) == Some(true);
    let message = text(&result, "result").map(str::to_owned);
    let errors: Vec<&str> = result
        .get("errors")
        .and_then(Value::as_array)
        .map(|errors| errors.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let error_text = failed
        .then(|| {
            message
                .as_deref()
                .into_iter()
                .chain(errors.iter().copied())
                .collect::<Vec<_>>()
                .join("\n")
        })
        .filter(|said| !said.is_empty());
    let status = result.get("api_error_status");
    let throttled = status.and_then(Value::as_u64) == Some(429)
        || status.and_then(Value::as_str) == Some("429");

    Report {
        usage,
        final_message: message,
        failed,
        error: failed.then(|| text(&result, "subtype").unwrap_or("error").to_owned()),
        error_text,
        throttled,
    }
}

// ---------------------------------------------------------------------------
// Codex CLI: `codex exec --json`
// ---------------------------------------------------------------------------

/// Codex prints one event per line. `turn.completed` carries the token
/// counts of the turn, `turn.failed` and `error` carry a message, and an
/// `item.completed` of type `agent_message` carries what the agent said.
/// It reports no cost.
///
/// Two things the documentation leaves open are decided on the careful
/// side. The counts of several turns are added up; `codex exec` runs one
/// turn, so this only matters if that changes, and then counting too much
/// stops a campaign earlier than counting too little. And `input_tokens` is
/// taken to include `cached_input_tokens`, as in the API the program
/// calls.
fn codex(stdout: &[u8]) -> Report {
    let mut report = Report::default();
    let mut failure: Option<String> = None;
    let mut notice: Option<String> = None;

    for event in json_lines(stdout) {
        match text(&event, "type") {
            Some("turn.completed") => {
                report.failed = false;
                failure = None;
                if let Some(turn) = event.get("usage") {
                    add(&mut report.usage.tokens_in, count(turn, "input_tokens"));
                    add(&mut report.usage.tokens_out, count(turn, "output_tokens"));
                    add(
                        &mut report.usage.cached_tokens_in,
                        count(turn, "cached_input_tokens"),
                    );
                }
            }
            Some("turn.failed") => {
                report.failed = true;
                failure = Some(
                    event
                        .get("error")
                        .and_then(|error| text(error, "message"))
                        .unwrap_or_default()
                        .to_owned(),
                );
            }
            // Also printed for trouble the program gets over by itself, such
            // as a dropped connection it retries. Only the last one is kept.
            Some("error") => notice = text(&event, "message").map(str::to_owned),
            Some("item.completed") => {
                if let Some(item) = event.get("item")
                    && text(item, "type") == Some("agent_message")
                    && let Some(message) = text(item, "text")
                {
                    report.final_message = Some(message.to_owned());
                }
            }
            _ => {}
        }
    }

    if report.failed {
        report.error = Some("turn.failed".to_owned());
    }
    let said: Vec<String> = failure
        .into_iter()
        .chain(notice)
        .filter(|message| !message.is_empty())
        .collect();
    if !said.is_empty() {
        report.error_text = Some(said.join("\n"));
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A `result` line in the shape the Claude Code documentation shows.
    const CLAUDE_RESULT: &str = r#"{"type":"result","subtype":"success","is_error":false,"duration_ms":81234,"duration_api_ms":70211,"num_turns":7,"result":"Added the test and it passes.","stop_reason":"end_turn","session_id":"0b0e","total_cost_usd":0.2573415,"usage":{"input_tokens":41,"cache_creation_input_tokens":9000,"cache_read_input_tokens":120000,"output_tokens":2100},"modelUsage":{"big-model":{"inputTokens":41,"outputTokens":2100,"cacheReadInputTokens":120000,"cacheCreationInputTokens":9000,"costUSD":0.25},"small-model":{"inputTokens":900,"outputTokens":50,"cacheReadInputTokens":0,"cacheCreationInputTokens":0,"costUSD":0.0073415}},"permission_denials":[]}"#;

    fn stream(lines: &[&str]) -> Vec<u8> {
        let mut out = lines.join("\n").into_bytes();
        out.push(b'\n');
        out
    }

    #[test]
    fn no_reader_reports_nothing() {
        assert_eq!(
            read(UsageParser::None, CLAUDE_RESULT.as_bytes()),
            Report::default()
        );
    }

    #[test]
    fn claude_counts_every_model_of_the_run() {
        let report = read(
            UsageParser::ClaudeJson,
            &stream(&[
                r#"{"type":"system","subtype":"init","session_id":"0b0e"}"#,
                r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Looking."}]}}"#,
                CLAUDE_RESULT,
            ]),
        );
        assert_eq!(
            report,
            Report {
                usage: AgentUsage {
                    // Both models; cached and newly cached tokens are input.
                    tokens_in: Some(41 + 120_000 + 9000 + 900),
                    tokens_out: Some(2150),
                    cached_tokens_in: Some(120_000),
                    cost_micros: Some(257_342),
                    cost_is_estimate: true,
                    turns: Some(7),
                },
                final_message: Some("Added the test and it passes.".into()),
                failed: false,
                error: None,
                error_text: None,
                throttled: false,
            }
        );
    }

    #[test]
    fn claude_falls_back_to_the_main_conversation_and_to_summed_costs() {
        let report = read(
            UsageParser::ClaudeJson,
            br#"{"type":"result","usage":{"input_tokens":10,"cache_read_input_tokens":5,"output_tokens":7}}"#,
        );
        assert_eq!(report.usage.tokens_in, Some(15));
        assert_eq!(report.usage.tokens_out, Some(7));
        assert_eq!(report.usage.cached_tokens_in, Some(5));
        assert_eq!(report.usage.cost_micros, None);
        assert!(!report.usage.cost_is_estimate);
        assert_eq!(report.usage.turns, None);

        let report = read(
            UsageParser::ClaudeJson,
            br#"{"type":"result","modelUsage":{"a":{"outputTokens":1,"costUSD":0.5},"b":{"costUSD":0.25}}}"#,
        );
        assert_eq!(report.usage.tokens_in, None);
        assert_eq!(report.usage.tokens_out, Some(1));
        assert_eq!(report.usage.cost_micros, Some(750_000));
        assert!(report.usage.cost_is_estimate);
    }

    #[test]
    fn claude_takes_the_last_result_of_a_run() {
        let report = read(
            UsageParser::ClaudeJson,
            &stream(&[
                r#"{"type":"result","num_turns":1,"total_cost_usd":0.01,"result":"first"}"#,
                r#"{"type":"assistant"}"#,
                r#"{"type":"result","num_turns":4,"total_cost_usd":0.05,"result":"second"}"#,
            ]),
        );
        assert_eq!(report.usage.turns, Some(4));
        assert_eq!(report.usage.cost_micros, Some(50_000));
        assert_eq!(report.final_message.as_deref(), Some("second"));
    }

    #[test]
    fn claude_output_as_one_value_is_read_too() {
        // --output-format json: the result alone, on one line or several.
        let pretty = "{\n  \"type\": \"result\",\n  \"num_turns\": 2,\n  \"result\": \"done\"\n}\n";
        let report = read(UsageParser::ClaudeJson, pretty.as_bytes());
        assert_eq!(report.usage.turns, Some(2));
        assert_eq!(report.final_message.as_deref(), Some("done"));

        // Or every message of the run in one array.
        let array = r#"[{"type":"system"},{"type":"result","num_turns":3},{"type":"other"}]"#;
        let report = read(UsageParser::ClaudeJson, array.as_bytes());
        assert_eq!(report.usage.turns, Some(3));
    }

    #[test]
    fn claude_failures_carry_the_programs_word_on_them() {
        let report = read(
            UsageParser::ClaudeJson,
            br#"{"type":"result","subtype":"error_max_turns","is_error":true,"num_turns":50,"total_cost_usd":1.5,"errors":["Reached the turn limit"]}"#,
        );
        assert!(report.failed);
        assert_eq!(report.error.as_deref(), Some("error_max_turns"));
        assert_eq!(report.error_text.as_deref(), Some("Reached the turn limit"));
        assert!(!report.throttled);
        // What a failed run consumed still counts.
        assert_eq!(report.usage.cost_micros, Some(1_500_000));

        let report = read(
            UsageParser::ClaudeJson,
            "{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":true,\"api_error_status\":429,\"result\":\"You've hit your session limit \u{b7} resets 3:45pm\"}".as_bytes(),
        );
        assert!(report.failed);
        assert!(report.throttled);
        assert_eq!(
            report.error_text.as_deref(),
            Some("You've hit your session limit \u{b7} resets 3:45pm")
        );

        // A flag without a name for the failure still counts as one.
        let report = read(
            UsageParser::ClaudeJson,
            br#"{"type":"result","is_error":true}"#,
        );
        assert_eq!(report.error.as_deref(), Some("error"));
        assert_eq!(report.error_text, None);
    }

    #[test]
    fn claude_output_that_is_damaged_or_strange_costs_only_what_is_missing() {
        // No result at all.
        for output in [
            &b""[..],
            b"not json\n",
            b"{\"type\":\"assistant\"}\n",
            b"{\"type\":\"result\"",
            b"[1, 2, 3]",
            b"\"result\"",
        ] {
            assert_eq!(read(UsageParser::ClaudeJson, output), Report::default());
        }

        // The capture cut the middle out of a long stream: a half line, a
        // marker, then the end.
        let cut = stream(&[
            r#"{"type":"system","subtype":"init"}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"te"#,
            "[treadmill: 5000000 bytes omitted]",
            r#"xt","text":"{\"type\":\"result\",\"num_turns\":99}"}]}}"#,
            r#"{"type":"result","num_turns":12,"total_cost_usd":0.4}"#,
        ]);
        let report = read(UsageParser::ClaudeJson, &cut);
        assert_eq!(report.usage.turns, Some(12));
        assert_eq!(report.usage.cost_micros, Some(400_000));

        // Values of the wrong kind are left out one by one.
        let report = read(
            UsageParser::ClaudeJson,
            br#"{"type":"result","num_turns":"many","total_cost_usd":"free","is_error":"no","result":17,"errors":"none","usage":{"input_tokens":-5,"output_tokens":12.0,"cache_read_input_tokens":1.5},"modelUsage":[1]}"#,
        );
        assert_eq!(
            report,
            Report {
                usage: AgentUsage {
                    tokens_out: Some(12),
                    ..AgentUsage::default()
                },
                ..Report::default()
            }
        );

        // A cost that is no amount of money is no cost.
        for cost in ["-0.5", "1e300"] {
            let line = format!(r#"{{"type":"result","total_cost_usd":{cost}}}"#);
            let report = read(UsageParser::ClaudeJson, line.as_bytes());
            assert_eq!(report.usage.cost_micros, None, "{cost}");
            assert!(!report.usage.cost_is_estimate);
        }
    }

    #[test]
    fn counts_that_would_overflow_stop_at_the_largest_number() {
        let line = format!(
            r#"{{"type":"result","modelUsage":{{"a":{{"inputTokens":{max}}},"b":{{"inputTokens":{max}}}}}}}"#,
            max = u64::MAX
        );
        let report = read(UsageParser::ClaudeJson, line.as_bytes());
        assert_eq!(report.usage.tokens_in, Some(u64::MAX));
    }

    #[test]
    fn codex_adds_up_the_turns_and_reports_no_cost() {
        let report = read(
            UsageParser::CodexJsonl,
            &stream(&[
                r#"{"type":"thread.started","thread_id":"0199"}"#,
                r#"{"type":"turn.started"}"#,
                r#"{"type":"item.completed","item":{"id":"item_0","type":"reasoning","text":"thinking"}}"#,
                r#"{"type":"item.completed","item":{"id":"item_1","type":"command_execution","command":"ls","status":"completed"}}"#,
                r#"{"type":"item.completed","item":{"id":"item_2","type":"agent_message","text":"Looking at the tests."}}"#,
                r#"{"type":"item.completed","item":{"id":"item_3","type":"agent_message","text":"The repository has docs and a library."}}"#,
                r#"{"type":"turn.completed","usage":{"input_tokens":24763,"cached_input_tokens":24448,"output_tokens":122,"reasoning_output_tokens":0}}"#,
            ]),
        );
        assert_eq!(
            report,
            Report {
                usage: AgentUsage {
                    tokens_in: Some(24763),
                    tokens_out: Some(122),
                    cached_tokens_in: Some(24448),
                    cost_micros: None,
                    cost_is_estimate: false,
                    turns: None,
                },
                final_message: Some("The repository has docs and a library.".into()),
                ..Report::default()
            }
        );

        let two = stream(&[
            r#"{"type":"turn.completed","usage":{"input_tokens":100,"cached_input_tokens":40,"output_tokens":10}}"#,
            r#"{"type":"turn.completed","usage":{"input_tokens":200,"output_tokens":20}}"#,
            r#"{"type":"turn.completed"}"#,
        ]);
        let report = read(UsageParser::CodexJsonl, &two);
        assert_eq!(report.usage.tokens_in, Some(300));
        assert_eq!(report.usage.tokens_out, Some(30));
        assert_eq!(report.usage.cached_tokens_in, Some(40));
    }

    #[test]
    fn codex_failures_carry_the_message_and_passing_trouble_does_not_count() {
        let report = read(
            UsageParser::CodexJsonl,
            &stream(&[
                r#"{"type":"turn.started"}"#,
                r#"{"type":"error","message":"stream disconnected, retrying 1/5"}"#,
                r#"{"type":"error","message":"stream disconnected, retrying 2/5"}"#,
                r#"{"type":"turn.failed","error":{"message":"You have reached your usage limit."}}"#,
            ]),
        );
        assert!(report.failed);
        assert_eq!(report.error.as_deref(), Some("turn.failed"));
        assert_eq!(
            report.error_text.as_deref(),
            Some("You have reached your usage limit.\nstream disconnected, retrying 2/5")
        );
        assert_eq!(report.usage, AgentUsage::default());

        // Trouble the program got over is not a failure of the call.
        let report = read(
            UsageParser::CodexJsonl,
            &stream(&[
                r#"{"type":"turn.failed","error":{"message":"first try"}}"#,
                r#"{"type":"error","message":"stream disconnected, retrying 1/5"}"#,
                r#"{"type":"turn.completed","usage":{"input_tokens":5,"output_tokens":1}}"#,
            ]),
        );
        assert!(!report.failed);
        assert_eq!(report.error, None);
        assert_eq!(
            report.error_text.as_deref(),
            Some("stream disconnected, retrying 1/5")
        );

        for output in [
            &b""[..],
            b"plain text\n",
            b"{\"type\":17}\n{\"no\":\"type\"}\n",
        ] {
            assert_eq!(read(UsageParser::CodexJsonl, output), Report::default());
        }
        // A failure without a message is still a failure.
        let report = read(UsageParser::CodexJsonl, br#"{"type":"turn.failed"}"#);
        assert!(report.failed);
        assert_eq!(report.error_text, None);
    }
}
