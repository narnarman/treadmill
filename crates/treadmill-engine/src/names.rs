//! The names the engine gives to things.
//!
//! Every name is made from the number of the iteration and nothing else. An
//! engine that was killed can therefore find what its predecessor made
//! without having been told: the branch, the working tree, the documents,
//! the comments.

/// The configuration file, at the root of the repository.
pub const CONFIG_FILE: &str = "treadmill.toml";

/// The directory of the engine's own files in the repository.
pub const ENGINE_DIR: &str = ".treadmill";

/// The directory of the backlog items.
pub const BACKLOG_DIR: &str = ".treadmill/backlog";

/// The file a campaign keeps what it learned in: what works in this
/// repository and what does not. Agents add to it, and every prompt
/// carries it.
pub const LEARNINGS_FILE: &str = ".treadmill/LEARNINGS.md";

/// The directory of the documents of all iterations.
pub const ITERATIONS_DIR: &str = ".treadmill/iterations";

/// The directory of prompt templates that replace the built-in ones.
pub const PROMPTS_DIR: &str = ".treadmill/prompts";

/// The name of the remote in the engine's own repository.
pub const REMOTE: &str = "origin";

/// The number of an iteration as it appears in names: `000007`.
///
/// Six digits keep a listing in order for a million iterations; a longer
/// number is simply longer.
#[must_use]
pub fn number(iter: u64) -> String {
    format!("{iter:06}")
}

/// The short name of an iteration: `i000007`.
#[must_use]
pub fn label(iter: u64) -> String {
    format!("i{iter:06}")
}

/// The branch of an iteration: `treadmill/i000007`.
#[must_use]
pub fn branch(iter: u64) -> String {
    format!("treadmill/i{iter:06}")
}

/// The branch that undoes the merge of an iteration: `treadmill/revert-i000007`.
/// It exists at the remote only, and only while that undoing is proposed.
#[must_use]
pub fn revert_branch(iter: u64) -> String {
    format!("treadmill/revert-i{iter:06}")
}

/// The directory of an iteration's documents: `.treadmill/iterations/000007`.
#[must_use]
pub fn iteration_dir(iter: u64) -> String {
    format!("{ITERATIONS_DIR}/{iter:06}")
}

/// The plan for the engine: `.treadmill/iterations/000007/plan.json`.
#[must_use]
pub fn plan_file(iter: u64) -> String {
    format!("{ITERATIONS_DIR}/{iter:06}/plan.json")
}

/// The plan for people: `.treadmill/iterations/000007/plan.md`.
#[must_use]
pub fn plan_doc(iter: u64) -> String {
    format!("{ITERATIONS_DIR}/{iter:06}/plan.md")
}

/// The report: `.treadmill/iterations/000007/report.md`.
#[must_use]
pub fn report_file(iter: u64) -> String {
    format!("{ITERATIONS_DIR}/{iter:06}/report.md")
}

/// The marker of one of the engine's comments on a change:
/// `treadmill:i000007:experiment`. A comment with a marker is written once
/// and replaced afterwards.
#[must_use]
pub fn marker(iter: u64, name: &str) -> String {
    format!("treadmill:i{iter:06}:{name}")
}

/// The marker of the note a campaign keeps at the place it is steered from:
/// `treadmill:control:trpg_engine`. It carries the campaign's name, so that
/// two campaigns steered from one place keep a note each. The hyphens of
/// the name are written as underscores: a marker is kept in an HTML
/// comment, which two hyphens in a row would end, and no campaign name has
/// an underscore of its own.
#[must_use]
pub fn control_marker(campaign: &str) -> String {
    format!("treadmill:control:{}", campaign.replace('-', "_"))
}

/// The directory of all run files, relative to the state directory.
pub const RUNS_DIR: &str = "runs";

/// Where the files of a run are kept, relative to the state directory:
/// `runs/i000007/build`.
#[must_use]
pub fn run_dir(iter: u64, part: &str) -> String {
    format!("runs/i{iter:06}/{part}")
}

/// The iteration a directory below `runs` belongs to: 7 for `i000007`.
/// `None` for a name the engine did not give.
#[must_use]
pub fn run_of(name: &str) -> Option<u64> {
    let digits = name.strip_prefix('i')?;
    if digits.len() < 6 || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

/// The summary of a finished iteration, relative to the state directory:
/// `runs/i000007/summary.json`.
#[must_use]
pub fn summary_file(iter: u64) -> String {
    format!("runs/i{iter:06}/summary.json")
}

/// What was measured on a commit, relative to the state directory:
/// `metrics/<commit>.json`. The name is the commit's and not an
/// iteration's: the commit a change starts from was measured, as often as
/// not, when an earlier iteration proposed it.
#[must_use]
pub fn measurement_file(commit: &str) -> String {
    format!("metrics/{commit}.json")
}

/// The engine's own account of an iteration, relative to the state
/// directory: `runs/i000007/report.md`.
#[must_use]
pub fn run_report_file(iter: u64) -> String {
    format!("runs/i{iter:06}/report.md")
}

/// Whether `path` is one of the files an iteration keeps its own books in:
/// its documents, the backlog and the lessons. The planning phase may
/// write nothing else, and a commit that changes nothing else does not
/// need to be judged again.
#[must_use]
pub fn is_bookkeeping(path: &str, iter: u64) -> bool {
    let under = |dir: &str| {
        path.strip_prefix(dir)
            .is_some_and(|rest| rest.starts_with('/') && rest.len() > 1)
    };
    under(&iteration_dir(iter)) || under(BACKLOG_DIR) || path == LEARNINGS_FILE
}

/// Whether `path` is a document the engine writes about the iteration
/// `iter`: its plan in both forms and its report. Narrower than
/// [`is_bookkeeping`]: what an agent adds to the backlog, to the lessons or
/// beside these documents is its own work.
#[must_use]
pub fn is_record(path: &str, iter: u64) -> bool {
    path == plan_file(iter) || path == plan_doc(iter) || path == report_file(iter)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_run_directory_names_its_iteration_and_nothing_else_does() {
        assert_eq!(run_of("i000007"), Some(7));
        assert_eq!(run_of("i1234567"), Some(1_234_567));
        assert_eq!(run_dir(7, "build"), format!("{RUNS_DIR}/i000007/build"));
        for other in ["", "i", "i7", "000007", "i00000x", "i000007.bak", "notes"] {
            assert_eq!(run_of(other), None, "{other:?}");
        }
    }

    #[test]
    fn every_name_comes_from_the_number() {
        assert_eq!(number(7), "000007");
        assert_eq!(label(7), "i000007");
        assert_eq!(branch(7), "treadmill/i000007");
        assert_eq!(iteration_dir(7), ".treadmill/iterations/000007");
        assert_eq!(plan_file(7), ".treadmill/iterations/000007/plan.json");
        assert_eq!(plan_doc(7), ".treadmill/iterations/000007/plan.md");
        assert_eq!(report_file(7), ".treadmill/iterations/000007/report.md");
        assert_eq!(marker(7, "experiment"), "treadmill:i000007:experiment");
        assert_eq!(
            control_marker("trpg-engine"),
            "treadmill:control:trpg_engine"
        );
        assert_eq!(control_marker("a--b"), "treadmill:control:a__b");
        assert_eq!(run_dir(7, "build"), "runs/i000007/build");
        assert_eq!(summary_file(7), "runs/i000007/summary.json");
        assert_eq!(run_report_file(7), "runs/i000007/report.md");
        // Past a million the names get longer and stay distinct.
        assert_eq!(branch(1_234_567), "treadmill/i1234567");
    }

    #[test]
    fn bookkeeping_is_the_iterations_own_documents_the_backlog_and_the_lessons() {
        for path in [
            ".treadmill/iterations/000007/plan.json",
            ".treadmill/iterations/000007/notes/more.md",
            ".treadmill/backlog/0001-dice.md",
            ".treadmill/LEARNINGS.md",
        ] {
            assert!(is_bookkeeping(path, 7), "{path}");
        }
        for path in [
            "src/lib.rs",
            "treadmill.toml",
            ".treadmill/prompts/plan.md",
            ".treadmill/iterations/000008/plan.json",
            ".treadmill/iterations/0000071/plan.json",
            ".treadmill/backlog",
            ".treadmill/backlog/",
            ".treadmill/backlogs/x.md",
            ".treadmill/LEARNINGS.md/x",
            "docs/.treadmill/LEARNINGS.md",
        ] {
            assert!(!is_bookkeeping(path, 7), "{path}");
            assert!(!is_record(path, 7), "{path}");
        }
        for name in ["plan.json", "plan.md", "report.md"] {
            assert!(is_record(&format!("{}/{name}", iteration_dir(7)), 7));
            assert!(!is_record(&format!("{}/{name}", iteration_dir(8)), 7));
        }
        assert!(!is_record(".treadmill/iterations/000007/notes/more.md", 7));
        assert!(!is_record(".treadmill/backlog/0001-dice.md", 7));
    }
}
