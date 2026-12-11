//! Object ids and branch names: the two kinds of text that end up as
//! arguments of git commands.
//!
//! Both are checked before they are used. Commands are started with an
//! argument array and never through a shell, so there is nothing to quote;
//! what the checks keep out is text that git itself would read as something
//! else, such as a branch name that looks like an option.

use std::fmt;
use std::str::FromStr;

/// The id of a git object: 40 (SHA-1) or 64 (SHA-256) lowercase hex digits.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Oid(String);

impl Oid {
    /// The hex digits.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The first `len` hex digits, for messages.
    #[must_use]
    pub fn short(&self, len: usize) -> &str {
        &self.0[..len.min(self.0.len())]
    }
}

impl fmt::Display for Oid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// The text is not an object id.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{0:?} is not a git object id")]
pub struct ParseOidError(String);

impl FromStr for Oid {
    type Err = ParseOidError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let hex = |byte: u8| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte);
        if matches!(text.len(), 40 | 64) && text.bytes().all(hex) {
            Ok(Self(text.to_owned()))
        } else {
            Err(ParseOidError(text.to_owned()))
        }
    }
}

/// Longest branch name the engine uses, in bytes. Git itself allows more;
/// file systems that store a ref as a file do not always.
pub const MAX_BRANCH_LEN: usize = 200;

/// Whether `name` can be used as a branch name in every command of this
/// crate.
///
/// The rule is stricter than git's own (`git check-ref-format --branch`), so
/// that a name that passes here is safe everywhere: it cannot be read as an
/// option, a revision expression, a refspec or a path that leaves `refs/`.
/// Letters outside ASCII are allowed.
#[must_use]
pub fn is_valid_branch_name(name: &str) -> bool {
    const FORBIDDEN: &[char] = &[' ', '~', '^', ':', '?', '*', '[', '\\', '\x7f'];
    if name.is_empty() || name.len() > MAX_BRANCH_LEN || name == "HEAD" || name == "@" {
        return false;
    }
    if name.starts_with('-') || name.contains("..") || name.contains("@{") {
        return false;
    }
    if name
        .chars()
        .any(|character| character.is_control() || FORBIDDEN.contains(&character))
    {
        return false;
    }
    name.split('/').all(|part| {
        !part.is_empty()
            && !part.starts_with('.')
            && !part.ends_with('.')
            && !part.ends_with(".lock")
    })
}

/// The full ref name of a local branch.
pub(crate) fn branch_ref(name: &str) -> String {
    format!("refs/heads/{name}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn object_ids_are_forty_or_sixty_four_lowercase_hex_digits() {
        let sha1 = "0123456789abcdef0123456789abcdef01234567";
        let oid: Oid = sha1.parse().unwrap();
        assert_eq!(oid.as_str(), sha1);
        assert_eq!(oid.to_string(), sha1);
        assert_eq!(oid.short(7), "0123456");
        assert_eq!(oid.short(100), sha1);
        assert!(format!("{sha1}{}", &sha1[..24]).parse::<Oid>().is_ok());

        for bad in [
            "",
            "0123",
            "0123456789ABCDEF0123456789abcdef01234567",
            "0123456789abcdef0123456789abcdef0123456g",
            "0123456789abcdef0123456789abcdef012345678",
            "HEAD",
            "--help",
        ] {
            assert!(bad.parse::<Oid>().is_err(), "{bad:?}");
        }
    }

    #[test]
    fn ordinary_branch_names_pass() {
        for good in [
            "main",
            "treadmill/i000007-dice-roller",
            "feature/a.b_c-1",
            "release-1.0",
            "treadmill/i000001-주사위",
            "a",
        ] {
            assert!(is_valid_branch_name(good), "{good:?}");
        }
    }

    #[test]
    fn names_that_git_would_read_as_something_else_are_refused() {
        for bad in [
            "",
            "-D",
            "--force",
            "HEAD",
            "@",
            "a..b",
            "a@{1}",
            "a b",
            "a~1",
            "a^",
            "a:b",
            "a?",
            "a*",
            "a[0]",
            "a\\b",
            "a\nb",
            "a\tb",
            "a\x7fb",
            "/a",
            "a/",
            "a//b",
            ".hidden",
            "a/.hidden",
            "a.",
            "a/b.",
            "a.lock",
            "a.lock/b",
        ] {
            assert!(!is_valid_branch_name(bad), "{bad:?}");
        }
        assert!(!is_valid_branch_name(&"x".repeat(MAX_BRANCH_LEN + 1)));
        assert!(is_valid_branch_name(&"x".repeat(MAX_BRANCH_LEN)));
    }
}
