//! Looking for credentials in what is about to be pushed.
//!
//! A commit that reaches a remote cannot be taken back: whoever can read the
//! remote has read it. So before the engine pushes, it looks through the
//! files a change adds or modifies for things that have the shape of a
//! credential, and for the values of the credentials it was itself trusted
//! with. One hit and nothing is pushed.
//!
//! [`scan_secrets`] is that look, for one file. It is a first cut with few,
//! narrow rules: each one describes a format that its issuer documents and
//! that ordinary text does not produce by accident. It will miss secrets
//! that have no recognizable shape (a database password, say), and it does
//! not replace a dedicated scanner at the forge. What it never does is
//! repeat what it found: a [`SecretFinding`] names the rule and the line,
//! not the text, so that findings can be logged, recorded and shown.

use serde::Serialize;
use serde_json::Value;

/// Most findings reported for one file. A file with more than a handful is
/// not going to be pushed anyway.
pub const MAX_FINDINGS: usize = 20;

/// Shortest value of a known credential that is searched for. Shorter
/// values would match by accident.
pub const MIN_KNOWN_SECRET_LEN: usize = 16;

/// The rule name for a hit on a value the engine was trusted with.
pub const KNOWN_SECRET_RULE: &str = "known-secret";

/// One place that looks like a credential.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SecretFinding {
    /// Which rule matched, such as `private-key` or `github-token`.
    pub rule: &'static str,
    /// The line of the match, counting from 1.
    pub line: u64,
}

const fn is_word(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

const fn is_upper_or_digit(byte: u8) -> bool {
    byte.is_ascii_uppercase() || byte.is_ascii_digit()
}

const fn is_alphanumeric(byte: u8) -> bool {
    byte.is_ascii_alphanumeric()
}

const fn is_key_char(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-'
}

/// The length of the run of bytes from `start` that satisfy `accept`.
fn run(content: &[u8], start: usize, accept: fn(u8) -> bool) -> usize {
    content[start.min(content.len())..]
        .iter()
        .take_while(|byte| accept(**byte))
        .count()
}

/// A token format: a fixed prefix and a body of known characters and length.
struct Shape {
    rule: &'static str,
    prefix: &'static [u8],
    body: fn(u8) -> bool,
    min: usize,
    /// When set, the body must be exactly `min` long: one more character of
    /// its kind and it is something else.
    exact: bool,
}

const SHAPES: [Shape; 15] = [
    Shape {
        rule: "aws-access-key-id",
        prefix: b"AKIA",
        body: is_upper_or_digit,
        min: 16,
        exact: true,
    },
    Shape {
        rule: "aws-access-key-id",
        prefix: b"ASIA",
        body: is_upper_or_digit,
        min: 16,
        exact: true,
    },
    Shape {
        rule: "github-token",
        prefix: b"ghp_",
        body: is_alphanumeric,
        min: 36,
        exact: false,
    },
    Shape {
        rule: "github-token",
        prefix: b"gho_",
        body: is_alphanumeric,
        min: 36,
        exact: false,
    },
    Shape {
        rule: "github-token",
        prefix: b"ghu_",
        body: is_alphanumeric,
        min: 36,
        exact: false,
    },
    Shape {
        rule: "github-token",
        prefix: b"ghs_",
        body: is_alphanumeric,
        min: 36,
        exact: false,
    },
    Shape {
        rule: "github-token",
        prefix: b"ghr_",
        body: is_alphanumeric,
        min: 36,
        exact: false,
    },
    Shape {
        rule: "github-token",
        prefix: b"github_pat_",
        body: is_word,
        min: 60,
        exact: false,
    },
    Shape {
        rule: "anthropic-api-key",
        prefix: b"sk-ant-",
        body: is_key_char,
        min: 32,
        exact: false,
    },
    Shape {
        rule: "openai-api-key",
        prefix: b"sk-proj-",
        body: is_key_char,
        min: 32,
        exact: false,
    },
    Shape {
        rule: "slack-token",
        prefix: b"xoxb-",
        body: is_key_char,
        min: 20,
        exact: false,
    },
    Shape {
        rule: "slack-token",
        prefix: b"xoxp-",
        body: is_key_char,
        min: 20,
        exact: false,
    },
    Shape {
        rule: "google-api-key",
        prefix: b"AIza",
        body: is_key_char,
        min: 35,
        exact: true,
    },
    Shape {
        rule: "stripe-secret-key",
        prefix: b"sk_live_",
        body: is_alphanumeric,
        min: 24,
        exact: false,
    },
    Shape {
        rule: "stripe-secret-key",
        prefix: b"rk_live_",
        body: is_alphanumeric,
        min: 24,
        exact: false,
    },
];

/// The marker in the middle of older `OpenAI` keys.
const OPENAI_MARKER: &[u8] = b"T3BlbkFJ";

fn shape_at(content: &[u8], at: usize) -> Option<&'static str> {
    // A token starts where a word starts.
    if at > 0 && is_word(content[at - 1]) {
        return None;
    }
    let rest = &content[at..];
    for shape in &SHAPES {
        if !rest.starts_with(shape.prefix) {
            continue;
        }
        let length = run(content, at + shape.prefix.len(), shape.body);
        let fits = if shape.exact {
            length == shape.min
        } else {
            length >= shape.min
        };
        if !fits {
            continue;
        }
        // The key that every tutorial prints is not a leak.
        let body = &rest[shape.prefix.len()..shape.prefix.len() + length];
        if shape.rule == "aws-access-key-id" && body.ends_with(b"EXAMPLE") {
            continue;
        }
        return Some(shape.rule);
    }
    // `sk-` followed by a long key with the marker inside.
    if rest.starts_with(b"sk-") {
        let length = run(content, at + 3, is_key_char);
        let body = &rest[3..3 + length];
        if length >= 40
            && body
                .windows(OPENAI_MARKER.len())
                .any(|window| window == OPENAI_MARKER)
        {
            return Some("openai-api-key");
        }
    }
    None
}

/// `-----BEGIN ... PRIVATE KEY-----`, with whatever kind in between.
fn private_key_at(content: &[u8], at: usize) -> bool {
    const BEGIN: &[u8] = b"-----BEGIN ";
    const KIND: &[u8] = b"PRIVATE KEY";
    let rest = &content[at..];
    if !rest.starts_with(BEGIN) {
        return false;
    }
    let label: Vec<u8> = rest[BEGIN.len()..]
        .iter()
        .copied()
        .take(64)
        .take_while(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit() || *byte == b' ')
        .collect();
    label.windows(KIND.len()).any(|window| window == KIND)
}

/// Looks through the content of one file.
///
/// `known` are values the engine was trusted with, such as the API key it
/// hands to the agent. Each is searched for as it is; values shorter than
/// [`MIN_KNOWN_SECRET_LEN`] are skipped. Findings come in the order of the
/// file, at most one per rule and line and at most [`MAX_FINDINGS`] in all.
#[must_use]
pub fn scan_secrets(content: &[u8], known: &[&[u8]]) -> Vec<SecretFinding> {
    find_secrets(content, known, MAX_FINDINGS)
}

/// What [`scan_secrets`] finds in `content` beyond what was in the file
/// before, when it held `old`: one finding there pays for one of the same
/// rule here. At most [`MAX_FINDINGS`].
///
/// Both are searched to their end. Findings counted up to a limit would be
/// as many in both once a file has more than that, and one that was added
/// would go unnoticed.
#[must_use]
pub fn new_secrets(content: &[u8], old: &[u8], known: &[&[u8]]) -> Vec<SecretFinding> {
    let mut paid: Vec<(&'static str, usize)> = Vec::new();
    for finding in find_secrets(old, known, usize::MAX) {
        match paid.iter_mut().find(|(rule, _)| *rule == finding.rule) {
            Some((_, count)) => *count += 1,
            None => paid.push((finding.rule, 1)),
        }
    }
    let mut findings = find_secrets(content, known, usize::MAX);
    findings.retain(
        |finding| match paid.iter_mut().find(|(rule, _)| *rule == finding.rule) {
            Some((_, count)) if *count > 0 => {
                *count -= 1;
                false
            }
            _ => true,
        },
    );
    findings.truncate(MAX_FINDINGS);
    findings
}

fn find_secrets(content: &[u8], known: &[&[u8]], most: usize) -> Vec<SecretFinding> {
    let known: Vec<&[u8]> = known
        .iter()
        .copied()
        .filter(|value| value.len() >= MIN_KNOWN_SECRET_LEN)
        .collect();
    let mut findings: Vec<SecretFinding> = Vec::new();
    let mut line = 1_u64;
    let mut add = |rule: &'static str, line: u64| {
        let finding = SecretFinding { rule, line };
        // They come line by line.
        let here = findings.iter().rev().take_while(|old| old.line == line);
        if !here.into_iter().any(|old| *old == finding) {
            findings.push(finding);
        }
        findings.len() >= most
    };

    for at in 0..content.len() {
        let byte = content[at];
        if byte == b'\n' {
            line += 1;
            continue;
        }
        let mut full = false;
        if byte == b'-' && private_key_at(content, at) {
            full = add("private-key", line);
        } else if let Some(rule) = shape_at(content, at) {
            full = add(rule, line);
        }
        if !full && known.iter().any(|value| content[at..].starts_with(value)) {
            full = add(KNOWN_SECRET_RULE, line);
        }
        if full {
            break;
        }
    }
    findings
}

/// What a text that held a credential is replaced with before it is
/// recorded.
pub const REMOVED_SECRET: &str = "[removed: this text held something shaped like a credential]";

/// Replaces every text in `value` in which [`scan_secrets`] finds
/// something with [`REMOVED_SECRET`], and returns how many were replaced.
/// The names of fields are left alone: the engine chooses those.
///
/// The whole text goes, not the part that matched: a finding says where a
/// credential begins and not where it ends, and half a credential is too
/// much to keep.
pub fn scrub_secrets(value: &mut Value, known: &[&[u8]]) -> usize {
    match value {
        Value::String(text) => {
            if scan_secrets(text.as_bytes(), known).is_empty() {
                0
            } else {
                REMOVED_SECRET.clone_into(text);
                1
            }
        }
        Value::Array(items) => items
            .iter_mut()
            .map(|item| scrub_secrets(item, known))
            .sum(),
        Value::Object(fields) => fields
            .values_mut()
            .map(|field| scrub_secrets(field, known))
            .sum(),
        Value::Null | Value::Bool(_) | Value::Number(_) => 0,
    }
}

/// What a line of a text that goes to the forge is replaced with when it
/// held a credential.
pub const MASKED_LINE: &str = "[removed: this line held something shaped like a credential]";

/// What the end of such a text is replaced with, from the line on where a
/// credential of several lines begins.
pub const MASKED_REST: &str =
    "[removed: from here on this text held something shaped like a credential]";

/// A text as it may be sent to a forge: every line in which
/// [`scan_secrets`] finds something is replaced with [`MASKED_LINE`], and
/// from a private key on, which has lines of its own, all that follows is
/// replaced with [`MASKED_REST`]. `None` when nothing was found, and the
/// text can go as it is.
///
/// A description or a comment is long and written for people; the engine
/// replaces whole texts in its journal ([`scrub_secrets`]) and lines
/// here. A line is as much as a finding stands for: none of the shapes
/// goes across the end of a line, and a value the engine was trusted with
/// that does is treated like a private key.
#[must_use]
pub fn mask_secrets(text: &str, known: &[&[u8]]) -> Option<String> {
    let mut lines: Vec<&str> = text.split('\n').collect();
    // From which line on everything goes.
    let mut rest: Option<usize> = None;

    // A value the engine was trusted with that has lines of its own is
    // looked for in the text as it came, before any line is replaced:
    // with its first line gone the rest of it would not be found again.
    let across_lines: Vec<&[u8]> = known
        .iter()
        .copied()
        .filter(|value| value.len() >= MIN_KNOWN_SECRET_LEN && value.contains(&b'\n'))
        .collect();
    let bytes = text.as_bytes();
    for value in &across_lines {
        if let Some(at) = bytes
            .windows(value.len())
            .position(|window| window == *value)
        {
            let line = bytes[..at].iter().filter(|byte| **byte == b'\n').count();
            rest = Some(rest.map_or(line, |earlier| earlier.min(line)));
        }
    }
    if let Some(from) = rest {
        lines.truncate(from);
    }

    let mut replaced = vec![false; lines.len()];
    loop {
        // A line that was replaced is left out of the next look: what it
        // is replaced with is the engine's own wording, and a value the
        // engine was trusted with may happen to be part of that wording.
        // Every round replaces a line that was not replaced before, or it
        // is the last one.
        let current: Vec<&str> = lines
            .iter()
            .zip(&replaced)
            .map(|(line, replaced)| if *replaced { "" } else { *line })
            .collect();
        let findings = scan_secrets(current.join("\n").as_bytes(), known);
        let mut progress = false;
        for finding in &findings {
            let at = usize::try_from(finding.line.saturating_sub(1)).unwrap_or(usize::MAX);
            if at >= lines.len() || replaced[at] {
                continue;
            }
            progress = true;
            // The scan stops at so many findings, and the one it stopped
            // at can share its line with the beginning of a private key.
            // The line is looked at by itself: a line has fewer kinds of
            // finding than the scan lists.
            let goes_on = |rule: &str| {
                rule == "private-key" || (rule == KNOWN_SECRET_RULE && !across_lines.is_empty())
            };
            let to_the_end = goes_on(finding.rule)
                || scan_secrets(lines[at].as_bytes(), known)
                    .iter()
                    .any(|found| goes_on(found.rule));
            if to_the_end {
                lines.truncate(at);
                replaced.truncate(at);
                rest = Some(at);
                break;
            }
            replaced[at] = true;
        }
        // The scan lists so many findings and no more: what is left is
        // found the next time round.
        if !progress {
            break;
        }
    }

    if rest.is_none() && !replaced.contains(&true) {
        return None;
    }
    let mut masked: Vec<&str> = lines
        .iter()
        .zip(&replaced)
        .map(|(line, replaced)| if *replaced { MASKED_LINE } else { *line })
        .collect();
    if rest.is_some() {
        masked.push(MASKED_REST);
    }
    Some(masked.join("\n"))
}

/// Whether the address of a remote carries a credential of its own: a user
/// name in an `http` or `https` address, where a token is given that way
/// as often as a name, or a password in any address with a scheme.
///
/// Such an address is written down wherever the repository is named, the
/// journal included, so the engine does not take one. `ssh://git@host/x`
/// and `git@host:x` name a user and no secret, and are fine.
#[must_use]
pub fn address_holds_credential(address: &str) -> bool {
    let Some((scheme, rest)) = address.trim().split_once("://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let Some((user, _host)) = authority.rsplit_once('@') else {
        return false;
    };
    scheme.eq_ignore_ascii_case("http")
        || scheme.eq_ignore_ascii_case("https")
        || user.contains(':')
}

#[cfg(test)]
mod tests {
    use super::*;

    // Every sample is put together at run time. Nothing in this file has
    // the shape of a credential, so no scanner has a reason to stop at it.
    fn token(prefix: &str, body: char, length: usize) -> String {
        format!("{prefix}{}", body.to_string().repeat(length))
    }

    fn rules(text: &str) -> Vec<&'static str> {
        scan_secrets(text.as_bytes(), &[])
            .into_iter()
            .map(|finding| finding.rule)
            .collect()
    }

    #[test]
    fn each_documented_shape_is_found() {
        let cases = [
            (token("AKIA", 'Q', 16), "aws-access-key-id"),
            (token("ASIA", '7', 16), "aws-access-key-id"),
            (token("ghp_", 'a', 36), "github-token"),
            (token("gho_", 'B', 36), "github-token"),
            (token("ghu_", '1', 40), "github-token"),
            (token("ghs_", 'x', 36), "github-token"),
            (token("ghr_", 'x', 36), "github-token"),
            (token("github_pat_", 'a', 82), "github-token"),
            (token("sk-ant-", 'a', 40), "anthropic-api-key"),
            (token("sk-proj-", 'b', 48), "openai-api-key"),
            (
                format!("sk-{}T3BlbkFJ{}", "a".repeat(20), "b".repeat(20)),
                "openai-api-key",
            ),
            (token("xoxb-", '1', 30), "slack-token"),
            (token("xoxp-", 'a', 30), "slack-token"),
            (token("AIza", 'S', 35), "google-api-key"),
            (token("sk_live_", 'a', 24), "stripe-secret-key"),
            (token("rk_live_", 'a', 30), "stripe-secret-key"),
        ];
        for (secret, rule) in cases {
            for text in [
                secret.clone(),
                format!("KEY={secret}\n"),
                format!("key: \"{secret}\","),
                format!("export TOKEN='{secret}'"),
                format!("url = https://user:{secret}@example.com/"),
            ] {
                assert_eq!(rules(&text), [rule], "{text}");
            }
        }
    }

    #[test]
    fn private_keys_of_every_kind_are_found() {
        for kind in ["", "RSA ", "EC ", "DSA ", "OPENSSH ", "ENCRYPTED ", "PGP "] {
            let text = format!("-----BEGIN {kind}{} KEY-----\nMIIE...\n", "PRIVATE");
            assert_eq!(rules(&text), ["private-key"], "{kind}");
        }
        let block = format!("-----BEGIN PGP {} KEY BLOCK-----", "PRIVATE");
        assert_eq!(rules(&block), ["private-key"]);
        // Public material is not a secret.
        assert!(rules("-----BEGIN PUBLIC KEY-----\n").is_empty());
        assert!(rules("-----BEGIN CERTIFICATE-----\n").is_empty());
        assert!(rules("-----BEGIN private key-----\n").is_empty());
    }

    #[test]
    fn near_misses_are_left_alone() {
        let cases = [
            // Too short.
            token("AKIA", 'Q', 15),
            token("ghp_", 'a', 35),
            token("sk-ant-", 'a', 10),
            token("AIza", 'S', 34),
            // Too long for a format of fixed length.
            token("AKIA", 'Q', 17),
            token("AIza", 'S', 36),
            // In the middle of a word.
            format!("x{}", token("AKIA", 'Q', 16)),
            format!("task_{}", token("ghp_", 'a', 36)),
            format!("a{}", token("sk-ant-", 'a', 40)),
            // The wrong characters.
            token("AKIA", 'q', 16),
            token("ghp_", '-', 36),
            // The key from the tutorials.
            format!("AKIA{}EXAMPLE", "IOSFODNN7"),
            // Ordinary prose and code.
            "sk-learn is a library; task-runner; ghp_ is a prefix".to_owned(),
            "let akia = AKIA_PREFIX; // -----BEGIN-----".to_owned(),
            format!("sk-{}", "a".repeat(60)),
        ];
        for text in cases {
            assert!(rules(&text).is_empty(), "{text}");
        }
    }

    #[test]
    fn findings_carry_the_line_and_never_the_text() {
        let secret = token("ghp_", 'z', 36);
        let text = format!("line one\nline two\ntoken = {secret}\nline four\n");
        let findings = scan_secrets(text.as_bytes(), &[]);
        assert_eq!(
            findings,
            [SecretFinding {
                rule: "github-token",
                line: 3
            }]
        );
        let shown = format!("{findings:?} {}", serde_json::to_string(&findings).unwrap());
        assert!(!shown.contains(&secret));
        assert!(!shown.contains("zzzz"));
    }

    #[test]
    fn what_a_file_held_before_pays_for_as_much_and_no_more() {
        let one = |fill: char| format!("{}\n", token("ghp_", fill, 36));
        let lines = |text: &str, old: &str| -> Vec<u64> {
            new_secrets(text.as_bytes(), old.as_bytes(), &[])
                .into_iter()
                .map(|finding| finding.line)
                .collect()
        };
        let text = format!("{}{}", one('a'), one('b'));
        assert_eq!(lines(&text, ""), [1, 2]);
        assert_eq!(lines(&text, &one('a')), [2]);
        assert_eq!(lines(&text, &text), [0_u64; 0]);
        // One of another kind pays for nothing.
        let key = format!("{}\n", token("sk-ant-", 'k', 40));
        assert_eq!(lines(&text, &key), [1, 2]);

        // A file with more of them than are ever reported: one more is
        // still one more, and what is reported stays bounded.
        let many = one('a').repeat(MAX_FINDINGS * 3);
        assert_eq!(
            lines(&format!("{many}{}", one('b')), &many),
            [MAX_FINDINGS as u64 * 3 + 1]
        );
        assert_eq!(lines(&many, "").len(), MAX_FINDINGS);
    }

    #[test]
    fn values_the_engine_was_trusted_with_are_found_as_they_are() {
        let secret = "correct-horse-battery-staple-42";
        let text = format!("# notes\npassword: {secret}\n");
        assert!(scan_secrets(text.as_bytes(), &[]).is_empty());
        assert_eq!(
            scan_secrets(text.as_bytes(), &[secret.as_bytes()]),
            [SecretFinding {
                rule: KNOWN_SECRET_RULE,
                line: 2
            }]
        );
        // Short values would match half the file and are not searched for.
        assert!(scan_secrets(b"path = /usr/bin\n", &[b"/usr/bin"]).is_empty());
        assert!(scan_secrets(b"anything", &[b""]).is_empty());
        // A known value that also has a known shape is reported as both.
        let key = token("sk-ant-", 'k', 40);
        let found: Vec<&str> = scan_secrets(key.as_bytes(), &[key.as_bytes()])
            .into_iter()
            .map(|finding| finding.rule)
            .collect();
        assert_eq!(found, ["anthropic-api-key", KNOWN_SECRET_RULE]);
    }

    #[test]
    fn repeats_on_a_line_count_once_and_the_list_is_bounded() {
        let secret = token("ghp_", 'a', 36);
        let twice = format!("{secret} {secret}\n{secret}\n");
        assert_eq!(scan_secrets(twice.as_bytes(), &[]).len(), 2);

        let many: String = (0..100).map(|_| format!("{secret}\n")).collect();
        let findings = scan_secrets(many.as_bytes(), &[]);
        assert_eq!(findings.len(), MAX_FINDINGS);
        assert_eq!(findings.last().unwrap().line, MAX_FINDINGS as u64);
    }

    #[test]
    fn bytes_that_are_not_text_are_scanned_too() {
        let mut content = vec![0_u8, 0xff, 0xfe, b'\n', 0x80];
        content.extend_from_slice(token("AKIA", 'Z', 16).as_bytes());
        content.extend_from_slice(&[0xff, 0x00]);
        assert_eq!(
            scan_secrets(&content, &[]),
            [SecretFinding {
                rule: "aws-access-key-id",
                line: 2
            }]
        );
        assert!(scan_secrets(&[], &[]).is_empty());
        assert!(scan_secrets(b"-----BEGIN ", &[]).is_empty());
        assert!(scan_secrets(b"sk-", &[]).is_empty());
    }

    #[test]
    fn a_text_with_a_credential_is_replaced_whole_and_everything_else_stays() {
        let secret = token("ghp_", 'a', 36);
        let known = "a-value-the-engine-was-trusted-with";
        let mut value = serde_json::json!({
            "status": "failed",
            "reason": format!("the agent said: bad token {secret}, try again"),
            "commit": "0123456789abcdef0123456789abcdef01234567",
            "count": 3,
            "nested": {"lines": ["fine", format!("export KEY={known}"), "fine too"]},
        });
        let replaced = scrub_secrets(&mut value, &[known.as_bytes()]);
        assert_eq!(replaced, 2);
        assert_eq!(
            value,
            serde_json::json!({
                "status": "failed",
                "reason": REMOVED_SECRET,
                "commit": "0123456789abcdef0123456789abcdef01234567",
                "count": 3,
                "nested": {"lines": ["fine", REMOVED_SECRET, "fine too"]},
            })
        );
        // What it is replaced with is not itself a finding.
        assert_eq!(scrub_secrets(&mut value, &[known.as_bytes()]), 0);
        assert!(!value.to_string().contains(&secret));
    }

    #[test]
    fn a_text_for_the_forge_loses_the_lines_with_a_credential_and_keeps_the_rest() {
        let github = token("ghp_", 'a', 36);
        let entrusted = "an-entrusted-value-of-some-length";
        let known: [&[u8]; 1] = [entrusted.as_bytes()];

        // Nothing to mask: the text goes as it is.
        assert_eq!(
            mask_secrets("## Report\n\nAll gates passed.\n", &known),
            None
        );
        assert_eq!(mask_secrets("", &known), None);

        // A line with a credential goes, whichever kind it is, and the
        // lines around it stay as they were, the ends of lines included.
        let text = format!(
            "## Gates\r\n\n- build: error: bad token {github}\n- test: ok\n\
             - deploy: denied for {entrusted}!\n"
        );
        assert_eq!(
            mask_secrets(&text, &known).unwrap(),
            format!("## Gates\r\n\n{MASKED_LINE}\n- test: ok\n{MASKED_LINE}\n")
        );
        // A text of one line, such as a title.
        assert_eq!(
            mask_secrets(&format!("Use {github}"), &[]).as_deref(),
            Some(MASKED_LINE)
        );

        // A private key has lines of its own: all that follows goes.
        let key = format!(
            "before\n{} PRIVATE KEY-----\nMIIEvQIBADANBg\nkqhkiG9w0BAQEF\n-----END\nafter\n",
            ["-----BEGIN", " RSA"].concat()
        );
        let masked = mask_secrets(&key, &[]).unwrap();
        assert_eq!(masked, format!("before\n{MASKED_REST}"));
        // So does a value the engine was trusted with when it has lines.
        let two_lines = "first-half-of-a-value\nsecond-half-of-it";
        let known_lines: [&[u8]; 1] = [two_lines.as_bytes()];
        assert_eq!(
            mask_secrets(&format!("a\nb {two_lines} c\nd\n"), &known_lines).unwrap(),
            format!("a\n{MASKED_REST}")
        );

        // More lines with a credential than one scan lists.
        let many: String = (0..MAX_FINDINGS * 2 + 3)
            .map(|line| format!("{line}: {}\n", token("ghp_", 'b', 36)))
            .collect();
        let masked = mask_secrets(&format!("top\n{many}bottom\n"), &[]).unwrap();
        assert_eq!(masked.lines().count(), MAX_FINDINGS * 2 + 5);
        assert_eq!(
            masked.lines().filter(|line| *line == MASKED_LINE).count(),
            MAX_FINDINGS * 2 + 3
        );
        assert!(masked.starts_with("top\n") && masked.ends_with("\nbottom\n"));

        // The scan lists so many findings and no more. When the last one
        // it lists stands on the line where a private key begins, the key
        // goes all the same.
        let key_line = format!("{} PRIVATE KEY-----", ["-----BEGIN", " RSA"].concat());
        let crowded: String = (0..MAX_FINDINGS - 1)
            .map(|line| format!("{line}: {}\n", token("ghp_", 'c', 36)))
            .collect();
        let capped = format!(
            "{crowded}last: {} {key_line}\nMIIEvQIBADANBg\nkqhkiG9w0BAQEF\n",
            token("ghp_", 'd', 36)
        );
        assert_eq!(
            scan_secrets(capped.as_bytes(), &[]).len(),
            MAX_FINDINGS,
            "the sample has to fill the list before the key"
        );
        assert!(
            scan_secrets(capped.as_bytes(), &[])
                .iter()
                .all(|finding| finding.rule != "private-key")
        );
        let masked = mask_secrets(&capped, &[]).unwrap();
        assert!(!masked.contains("MIIEvQIBADANBg"), "{masked}");
        assert!(masked.ends_with(&format!("\n{MASKED_REST}")), "{masked}");
        assert_eq!(masked.lines().count(), MAX_FINDINGS);

        // The same with a value of two lines the engine was trusted with:
        // its first line stands where the scan stops listing, and its
        // second line goes all the same.
        let capped_known = format!(
            "{crowded}last: {} b {two_lines} c\nd\n",
            token("ghp_", 'd', 36)
        );
        let found = scan_secrets(capped_known.as_bytes(), &known_lines);
        assert_eq!(found.len(), MAX_FINDINGS);
        assert!(
            found
                .iter()
                .all(|finding| finding.rule != KNOWN_SECRET_RULE)
        );
        let masked = mask_secrets(&capped_known, &known_lines).unwrap();
        assert!(!masked.contains("second-half-of-it"), "{masked}");
        assert!(masked.ends_with(&format!("\n{MASKED_REST}")), "{masked}");
        assert_eq!(masked.lines().count(), MAX_FINDINGS);
        // Of two such values the one that begins first decides.
        let other = "another-value-with\ntwo-lines-of-its-own";
        let both: [&[u8]; 2] = [other.as_bytes(), two_lines.as_bytes()];
        assert_eq!(
            mask_secrets(&format!("a\nb {two_lines}\nc {other}\nd\n"), &both).unwrap(),
            format!("a\n{MASKED_REST}")
        );

        // A value the engine was trusted with can be part of the very
        // words a line is replaced with. The line is replaced once, and
        // that is the end of it.
        let wording = &MASKED_LINE[20..];
        assert!(wording.len() >= MIN_KNOWN_SECRET_LEN);
        let unlucky: [&[u8]; 1] = [wording.as_bytes()];
        assert_eq!(
            mask_secrets(&format!("failure: {wording}\nfine\n"), &unlucky).unwrap(),
            format!("{MASKED_LINE}\nfine\n")
        );
        // More such lines than one scan lists, and a real one after them.
        let unlucky_many: String = (0..MAX_FINDINGS + 2)
            .map(|line| format!("{line}: {wording}\n"))
            .collect();
        let masked =
            mask_secrets(&format!("{unlucky_many}then {github}\nend\n"), &unlucky).unwrap();
        assert!(!masked.contains(&github), "{masked}");
        assert_eq!(
            masked.lines().filter(|line| *line == MASKED_LINE).count(),
            MAX_FINDINGS + 3
        );
        assert!(masked.ends_with("\nend\n"));

        // What is put in place of a line is no finding itself, and what
        // comes out has none.
        for text in [text, key, many, capped] {
            let masked = mask_secrets(&text, &known).unwrap();
            assert!(scan_secrets(masked.as_bytes(), &known).is_empty());
            assert_eq!(mask_secrets(&masked, &known), None);
        }
    }

    #[test]
    fn an_address_with_a_credential_in_it_is_told_from_one_that_names_a_user() {
        // Put together here, so that no line of this file is an address
        // with a password in it.
        let with =
            |scheme: &str, user: &str| format!("{scheme}://{user}@example.com/owner/name.git");
        for bad in [
            with("https", "user:word"),
            with("https", "token-as-the-user-name"),
            with("http", "user"),
            with("HTTPS", "user"),
            with("ssh", "git:word"),
            with("ftp", "a:b"),
        ] {
            assert!(address_holds_credential(&bad), "{bad}");
        }
        for good in [
            "https://example.com/owner/name.git".to_owned(),
            "https://example.com/owner/n@me.git".to_owned(),
            "https://example.com/owner/name.git?ref=a@b".to_owned(),
            with("ssh", "git"),
            "git@example.com:owner/name.git".to_owned(),
            "/srv/git/name.git".to_owned(),
            "../name.git".to_owned(),
            "file:///srv/git/name.git".to_owned(),
            String::new(),
        ] {
            assert!(!address_holds_credential(&good), "{good}");
        }
    }
}
