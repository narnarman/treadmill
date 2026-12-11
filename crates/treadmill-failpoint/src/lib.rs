//! Named places where the engine can be made to die on purpose.
//!
//! The engine promises that it can be killed between any two steps and pick
//! up again where it was. A promise like that is only worth what its test is
//! worth, and the test needs the process to die at a chosen place: after the
//! commit and before the push, after the merge and before its record.
//! [`failpoint`] marks such a place. A test sets [`VARIABLE`], runs the
//! engine, watches it die there, runs it again and compares the result with
//! a run that never died.
//!
//! ```text
//! TREADMILL_FAILPOINT=build.after_commit      die the first time the point is reached
//! TREADMILL_FAILPOINT=ledger.after_record@12  die the twelfth time
//! ```
//!
//! Dying means [`std::process::exit`] with [`EXIT_CODE`], right there: no
//! unwinding, no destructors, nothing of the engine's own code runs
//! afterwards. Child processes are left behind exactly as a `SIGKILL` would
//! leave them.
//!
//! **Release builds contain none of this.** Without `debug_assertions` the
//! function is empty, the variable is never read, and the compiler removes
//! the calls.
//!
//! This crate depends on nothing, so every other crate of the workspace may
//! use it.

/// The environment variable that names the point to die at.
pub const VARIABLE: &str = "TREADMILL_FAILPOINT";

/// The exit code of a process that died at a failpoint.
pub const EXIT_CODE: i32 = 99;

/// Dies here when [`VARIABLE`] names this point. Does nothing in release
/// builds.
#[inline]
pub fn failpoint(name: &str) {
    #[cfg(debug_assertions)]
    armed::reach(name);
    #[cfg(not(debug_assertions))]
    let _ = name;
}

/// Whether this build can die at failpoints: true for debug builds.
#[must_use]
pub const fn enabled() -> bool {
    cfg!(debug_assertions)
}

/// Splits `name@count` into its parts. A missing or unreadable count is 1.
#[cfg(any(debug_assertions, test))]
fn parse(spec: &str) -> Option<(&str, u64)> {
    let spec = spec.trim();
    if spec.is_empty() {
        return None;
    }
    match spec.rsplit_once('@') {
        Some((name, count)) if !name.is_empty() => Some((
            name,
            count.parse().ok().filter(|count| *count > 0).unwrap_or(1),
        )),
        _ => Some((spec, 1)),
    }
}

#[cfg(debug_assertions)]
mod armed {
    use std::io::Write as _;
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::{EXIT_CODE, VARIABLE, parse};

    /// The point to die at and how often it may be passed first.
    static TARGET: OnceLock<Option<(String, u64)>> = OnceLock::new();
    static REACHED: AtomicU64 = AtomicU64::new(0);

    pub(super) fn reach(name: &str) {
        let target = TARGET.get_or_init(|| {
            let spec = std::env::var(VARIABLE).ok()?;
            parse(&spec).map(|(name, count)| (name.to_owned(), count))
        });
        let Some((wanted, count)) = target else {
            return;
        };
        if wanted != name {
            return;
        }
        if REACHED.fetch_add(1, Ordering::SeqCst) + 1 < *count {
            return;
        }
        let _ = writeln!(
            std::io::stderr(),
            "treadmill: dying at the failpoint {name} (requested with {VARIABLE})"
        );
        std::process::exit(EXIT_CODE);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_spec_is_a_name_and_an_optional_count() {
        assert_eq!(parse("build.after_commit"), Some(("build.after_commit", 1)));
        assert_eq!(
            parse("ledger.after_record@12"),
            Some(("ledger.after_record", 12))
        );
        assert_eq!(parse("  x@3 "), Some(("x", 3)));
        // A count that cannot be read falls back to the first time.
        assert_eq!(parse("x@0"), Some(("x", 1)));
        assert_eq!(parse("x@many"), Some(("x", 1)));
        assert_eq!(parse("@3"), Some(("@3", 1)));
        assert_eq!(parse(""), None);
        assert_eq!(parse("   "), None);
    }

    #[test]
    fn an_unarmed_point_is_passed() {
        // The test process is not started with the variable set, so this
        // returns. A process that is started with it dies; the crash tests
        // of the command line show that.
        failpoint("failpoint.tests.never_armed");
        assert_eq!(enabled(), cfg!(debug_assertions));
    }
}
