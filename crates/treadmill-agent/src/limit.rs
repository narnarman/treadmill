//! Telling a used-up allowance from a failure of the work.
//!
//! A provider that has had enough says so in words, and the words are the
//! only signal most programs pass on. The configuration lists pieces of
//! such messages; this module looks for them.
//!
//! Where it looks matters as much as what it looks for. An agent's output
//! contains whatever the agent read, and a repository can contain the very
//! phrases searched for: this one does, in its preset files. So the search
//! covers only the place where a program's last complaint is: the error
//! text the program reported, or the end of what it printed.

/// How much of the end of an output stream is searched, in bytes.
pub(crate) const TAIL_BYTES: usize = 8 * 1024;

/// The last [`TAIL_BYTES`] of `stream`.
pub(crate) fn tail(stream: &[u8]) -> &[u8] {
    &stream[stream.len().saturating_sub(TAIL_BYTES)..]
}

/// Whether `text` contains one of `patterns`, without regard to ASCII case.
/// A pattern that is empty or blank matches nothing: it would be found
/// everywhere.
pub(crate) fn mentions(patterns: &[String], text: &[u8]) -> bool {
    let text = text.to_ascii_lowercase();
    patterns
        .iter()
        .filter(|pattern| !pattern.trim().is_empty())
        .any(|pattern| {
            let pattern = pattern.to_ascii_lowercase();
            text.windows(pattern.len())
                .any(|window| window == pattern.as_bytes())
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn patterns(list: &[&str]) -> Vec<String> {
        list.iter().map(|pattern| (*pattern).to_owned()).collect()
    }

    #[test]
    fn a_pattern_is_found_anywhere_in_the_text_in_any_case() {
        let list = patterns(&["You've hit your", "rate limit"]);
        assert!(mentions(&list, b"You've hit your session limit"));
        assert!(mentions(&list, b"error: RATE LIMIT exceeded (429)"));
        assert!(mentions(&list, b"...Rate Limit"));
        assert!(!mentions(&list, b"the test failed"));
        assert!(!mentions(&list, b"rate  limit"));
        assert!(!mentions(&list, b""));
        assert!(!mentions(&[], b"rate limit"));
    }

    #[test]
    fn text_that_is_not_ascii_is_compared_byte_for_byte() {
        let list = patterns(&["You\u{2019}ve hit your", "한도 초과"]);
        assert!(mentions(
            &list,
            "You\u{2019}ve hit your weekly limit".as_bytes()
        ));
        assert!(mentions(&list, "오류: 한도 초과".as_bytes()));
        assert!(!mentions(&list, b"You've hit your weekly limit"));
        // Bytes that are no text at all are no trouble.
        assert!(!mentions(&list, &[0xff, 0xfe, 0x00, 0x80]));
    }

    #[test]
    fn a_blank_pattern_matches_nothing() {
        let list = patterns(&["", "   "]);
        assert!(!mentions(&list, b"anything at all"));
        assert!(!mentions(&list, b""));
    }

    #[test]
    fn only_the_end_of_a_stream_is_searched() {
        let mut stream = b"rate limit".to_vec();
        stream.resize(TAIL_BYTES, b'.');
        assert!(mentions(&patterns(&["rate limit"]), tail(&stream)));
        stream.push(b'.');
        assert!(!mentions(&patterns(&["rate limit"]), tail(&stream)));
        assert_eq!(tail(b"short"), b"short");
        assert_eq!(tail(b""), b"");
    }
}
