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
    let known: Vec<&[u8]> = known
        .iter()
        .copied()
        .filter(|value| value.len() >= MIN_KNOWN_SECRET_LEN)
        .collect();
    let mut findings: Vec<SecretFinding> = Vec::new();
    let mut line = 1_u64;
    let mut add = |rule: &'static str, line: u64| {
        let finding = SecretFinding { rule, line };
        if !findings.contains(&finding) {
            findings.push(finding);
        }
        findings.len() >= MAX_FINDINGS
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
}
