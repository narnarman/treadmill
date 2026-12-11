//! Making two reports of the same failure read the same.
//!
//! A test run that fails twice for the same reason rarely prints the same
//! bytes twice: the durations differ, the process ids differ, the temporary
//! directory differs, the colours come and go. [`normalize_output`] removes
//! what varies and keeps what identifies the failure, so that the result can
//! be compared and hashed.
//!
//! The rules lean towards keeping too much rather than too little. Output
//! that is normalized too little makes two equal failures look different,
//! and the attempt limit still ends the loop. Output that is normalized too
//! much makes two different failures look equal, and the loop would be
//! stopped while the agent was in fact getting somewhere. That is why a
//! number is only replaced where it stands by itself: `test_case_3` and
//! `E0308` name things and stay as they are.

/// Returns `text` without the parts that vary between runs.
///
/// * Terminal escape sequences and control characters are removed; carriage
///   returns become line breaks.
/// * Each of `roots` (absolute directory names, such as the working tree) is
///   replaced by `.` where it begins a path.
/// * A word that starts with a digit has its digit runs replaced by `<n>`:
///   counts, durations (`12ms`), line numbers, timestamps.
/// * `0x…` numbers and words of eight or more hexadecimal digits (addresses,
///   commit ids) become `<hex>`.
/// * Runs of blanks become one space, lines are trimmed, and empty lines are
///   dropped.
///
/// The function is idempotent: normalizing a normalized text changes nothing.
#[must_use]
pub fn normalize_output(text: &str, roots: &[&str]) -> String {
    let mut text = strip_control_sequences(text);

    let mut roots: Vec<&str> = roots
        .iter()
        .map(|root| root.trim_end_matches('/'))
        .filter(|root| !root.is_empty())
        .collect();
    // Longest first, so that a root inside another root cannot pre-empt it.
    roots.sort_by_key(|root| std::cmp::Reverse(root.len()));
    roots.dedup();
    for root in roots {
        text = replace_root(&text, root);
    }

    let mut out = String::with_capacity(text.len());
    for line in text.lines() {
        let before = out.len();
        normalize_line(line, &mut out);
        if out.len() > before {
            out.push('\n');
        }
    }
    out.pop();
    out
}

/// Removes terminal escape sequences and control characters, keeping line
/// breaks and tabs. A carriage return that is not part of a line break
/// becomes one.
///
/// This is the first step of [`normalize_output`], and useful by itself for
/// showing captured output on a terminal: whatever a command printed, the
/// result cannot move the cursor, change colours or set the window title.
#[must_use]
pub fn strip_control_sequences(text: &str) -> String {
    const ESCAPE: char = '\u{1b}';
    const BELL: char = '\u{07}';

    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(character) = chars.next() {
        match character {
            ESCAPE => match chars.next() {
                // Control sequence: parameters, then one final byte.
                Some('[') => {
                    for next in chars.by_ref() {
                        if ('\u{40}'..='\u{7e}').contains(&next) {
                            break;
                        }
                    }
                }
                // Operating system command (titles, hyperlinks): up to a
                // bell or the two-character string terminator.
                Some(']') => {
                    while let Some(next) = chars.next() {
                        if next == BELL {
                            break;
                        }
                        if next == ESCAPE {
                            chars.next_if_eq(&'\\');
                            break;
                        }
                    }
                }
                // Any other escape is two characters long, or the text ends.
                Some(_) | None => {}
            },
            '\r' => {
                // A lone carriage return redraws a line (progress bars); the
                // drawings are separate lines as far as comparing goes.
                if chars.peek() != Some(&'\n') {
                    out.push('\n');
                }
            }
            '\n' | '\t' => out.push(character),
            other if other.is_control() => {}
            other => out.push(other),
        }
    }
    out
}

fn is_path_character(character: char) -> bool {
    character.is_alphanumeric() || matches!(character, '.' | '_' | '-')
}

/// Replaces `root` by `.` wherever it is a whole leading part of a path.
fn replace_root(text: &str, root: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(position) = rest.find(root) {
        let (before, found) = rest.split_at(position);
        let after = &found[root.len()..];
        out.push_str(before);
        // `/work` must not match inside `/home/work` or at the front of
        // `/workshop`.
        let starts_a_path = !out
            .chars()
            .next_back()
            .is_some_and(|previous| is_path_character(previous) || previous == '/');
        let ends_a_component = !after.chars().next().is_some_and(is_path_character);
        out.push_str(if starts_a_path && ends_a_component {
            "."
        } else {
            root
        });
        rest = after;
    }
    out.push_str(rest);
    out
}

/// Appends the normalized form of one line. Appends nothing for a blank line.
fn normalize_line(line: &str, out: &mut String) {
    let start = out.len();
    let mut word = String::new();
    let mut pending_space = false;
    for character in line.chars() {
        if character.is_alphanumeric() || character == '_' {
            word.push(character);
            continue;
        }
        flush_word(&mut word, &mut pending_space, start, out);
        if character.is_whitespace() {
            pending_space = true;
        } else {
            if pending_space && out.len() > start {
                out.push(' ');
            }
            pending_space = false;
            out.push(character);
        }
    }
    flush_word(&mut word, &mut pending_space, start, out);
}

fn flush_word(word: &mut String, pending_space: &mut bool, line_start: usize, out: &mut String) {
    if word.is_empty() {
        return;
    }
    if *pending_space && out.len() > line_start {
        out.push(' ');
    }
    *pending_space = false;
    push_word(word, out);
    word.clear();
}

fn push_word(word: &str, out: &mut String) {
    let is_hex = |text: &str| !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_hexdigit());
    let prefixed_hex = word
        .strip_prefix("0x")
        .or_else(|| word.strip_prefix("0X"))
        .is_some_and(is_hex);
    let bare_hex = word.len() >= 8
        && is_hex(word)
        && word.bytes().any(|byte| byte.is_ascii_digit())
        && word.bytes().any(|byte| byte.is_ascii_alphabetic());
    if prefixed_hex || bare_hex {
        out.push_str("<hex>");
    } else if word.starts_with(|first: char| first.is_ascii_digit()) {
        let mut in_digits = false;
        for character in word.chars() {
            if character.is_ascii_digit() {
                if !in_digits {
                    out.push_str("<n>");
                }
                in_digits = true;
            } else {
                in_digits = false;
                out.push(character);
            }
        }
    } else {
        out.push_str(word);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plain(text: &str) -> String {
        normalize_output(text, &[])
    }

    #[test]
    fn colours_and_cursor_movement_are_removed() {
        assert_eq!(
            plain("\u{1b}[1m\u{1b}[31merror\u{1b}[0m: mismatched types"),
            "error: mismatched types"
        );
        assert_eq!(plain("\u{1b}[2K\u{1b}[1Gdone"), "done");
        // A hyperlink: the address goes, the label stays.
        assert_eq!(
            plain("see \u{1b}]8;;https://example.test/doc\u{07}the docs\u{1b}]8;;\u{1b}\\ now"),
            "see the docs now"
        );
        // Other escapes are two characters; a lone escape at the end is dropped.
        assert_eq!(plain("a\u{1b}Mb\u{1b}"), "ab");
        // An unfinished sequence swallows the rest instead of leaking it.
        assert_eq!(plain("ok\u{1b}[31"), "ok");
    }

    #[test]
    fn control_characters_go_and_carriage_returns_break_lines() {
        assert_eq!(plain("a\u{08}b\u{07}c\u{00}"), "abc");
        assert_eq!(plain("one\r\ntwo\rthree"), "one\ntwo\nthree");
        assert_eq!(plain("10%\r50%\r100%\n"), "<n>%\n<n>%\n<n>%");
    }

    #[test]
    fn standalone_numbers_become_placeholders() {
        assert_eq!(
            plain("test result: FAILED. 12 passed; 3 failed; finished in 0.31s"),
            "test result: FAILED. <n> passed; <n> failed; finished in <n>.<n>s"
        );
        assert_eq!(
            plain("thread 'main' (48213) panicked at src/lib.rs:42:7:"),
            "thread 'main' (<n>) panicked at src/lib.rs:<n>:<n>:"
        );
        assert_eq!(
            plain("took 12ms, 3rd try, 1e10"),
            "took <n>ms, <n>rd try, <n>e<n>"
        );
        assert_eq!(
            plain("2026-12-10T16:04:35.123456Z warn"),
            "<n>-<n>-<n>T<n>:<n>:<n>.<n>Z warn"
        );
    }

    #[test]
    fn numbers_inside_names_are_kept() {
        let text = "test_case_3 failed: error[E0308] in utf8 on x86_64, see sha256 of v2";
        assert_eq!(plain(text), text);
        // So two different tests failing stay two different failures.
        assert_ne!(plain("test_case_3 failed"), plain("test_case_4 failed"));
    }

    #[test]
    fn addresses_and_ids_become_placeholders() {
        assert_eq!(
            plain("segfault at 0x7ffd1234ABCD, frame 0X1f"),
            "segfault at <hex>, frame <hex>"
        );
        assert_eq!(
            plain("commit 3fa9c1e2b4 differs from 9E107D9D372BB6826BD81D3542A419D6"),
            "commit <hex> differs from <hex>"
        );
        // Too short, or no digit in it: an ordinary word.
        assert_eq!(
            plain("cafe1 beef deadbeef defaced"),
            "cafe1 beef deadbeef defaced"
        );
        // `0x` with nothing hexadecimal after it is not a number.
        assert_eq!(plain("0xyz"), "<n>xyz");
    }

    #[test]
    fn blanks_are_squeezed_and_empty_lines_dropped() {
        assert_eq!(plain("  a   b\t\tc  \n\n\n   \n  d"), "a b c\nd");
        assert_eq!(plain(""), "");
        assert_eq!(plain("\n\n"), "");
        assert_eq!(plain("a ( b )"), "a ( b )");
    }

    #[test]
    fn a_root_directory_is_replaced_where_it_begins_a_path() {
        let roots = ["/home/u/work"];
        assert_eq!(
            normalize_output("error in /home/u/work/src/a.rs:3", &roots),
            "error in ./src/a.rs:<n>"
        );
        assert_eq!(normalize_output("cwd=/home/u/work", &roots), "cwd=.");
        assert_eq!(normalize_output("\"/home/u/work\"", &roots), "\".\"");
        // Not the same directory.
        assert_eq!(
            normalize_output("/home/u/workshop/a /home/u/work-2/a", &roots),
            "/home/u/workshop/a /home/u/work-<n>/a"
        );
        // Not at the start of a path.
        assert_eq!(
            normalize_output("/mnt/home/u/work/a x/home/u/work/a", &roots),
            "/mnt/home/u/work/a x/home/u/work/a"
        );
    }

    #[test]
    fn several_roots_are_tried_longest_first() {
        let roots = ["/w", "/w/tree/", "", "/"];
        assert_eq!(
            normalize_output("/w/tree/src/a.rs and /w/other", &roots),
            "./src/a.rs and ./other"
        );
    }

    #[test]
    fn two_runs_of_the_same_failure_normalize_to_the_same_text() {
        let first = "\u{1b}[31mFAILED\u{1b}[0m tests/api.rs:88:13  (pid 4012, 1.20s)\n\
                     left: Some(Widget { id: 7 })\r\n\
                     at /tmp/build-a/target/debug/deps/api-0a1b2c3d4e5f6071";
        let second = "FAILED tests/api.rs:88:13 (pid 977, 0.98s)\n\n\
                      left: Some(Widget { id: 7 })\n\
                      at /tmp/build-b/target/debug/deps/api-ffeeddcc00112233";
        assert_eq!(
            normalize_output(first, &["/tmp/build-a"]),
            normalize_output(second, &["/tmp/build-b"])
        );
    }

    #[test]
    fn normalizing_twice_changes_nothing() {
        for text in [
            "error at 0xdeadbeef in 12ms\r\n  /w/src/a.rs:1:2  ",
            "<n> <hex> already",
            "\u{1b}[1mbold\u{1b}[0m 3 4 5",
        ] {
            let once = normalize_output(text, &["/w"]);
            assert_eq!(normalize_output(&once, &["/w"]), once);
        }
    }
}
