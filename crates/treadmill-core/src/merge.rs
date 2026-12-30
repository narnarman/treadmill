//! Deciding what becomes of a finished change: merged, left for a person,
//! or closed.
//!
//! [`evaluate`] is a pure function of what the engine measured. It never
//! looks at what the agent said about its work, and the same input always
//! gives the same answer, with the reasons spelled out so that they can be
//! written to the ledger and shown on the change.
//!
//! The policy knows the engine's own gates, protected paths, dependency
//! files, the size of the change, repositories nested in the tree, removed
//! tests, and a hold placed by a person. The checks of a forge are waited
//! for by the engine after this has said "merge".
//!
//! # Protected paths
//!
//! Some files decide what the engine, the agent's own program or a person's
//! tools will *run*: the engine's configuration and prompts, the scripts
//! that judge the work, continuous-integration definitions, the hook and
//! server settings of agent programs, tasks an editor starts by itself. A
//! change to one of them is never merged without a person
//! ([`DEFAULT_PROTECTED_PATHS`]).
//!
//! Patterns are matched against the path from the root of the repository,
//! ignoring ASCII case:
//!
//! * `*` stands for any characters within one path segment, `?` for one.
//! * A pattern without `/` is compared with the last segment of the path,
//!   at any depth: `LICENSE*` covers `LICENSE` and `vendor/x/LICENSE.txt`.
//! * A pattern with `/` starts at the root. A segment `**` stands for any
//!   number of segments, none included: `.github/**` covers everything
//!   under `.github` and a file called `.github` as well.

use std::fmt;
use std::time::Duration;

use serde::Serialize;

/// Paths that are protected in every campaign.
///
/// The groups: the engine's own inputs; continuous integration; settings of
/// agent programs that start hooks, servers or plugins; settings that make
/// an editor, a shell or a commit on a person's machine run something;
/// files that change how git treats the repository; licence texts.
pub const DEFAULT_PROTECTED_PATHS: [&str; 42] = [
    // What the engine itself reads and obeys.
    "treadmill.toml",
    ".treadmill/MISSION.md",
    ".treadmill/prompts/**",
    ".treadmill/oracle/**",
    ".treadmill/surface.toml",
    // Continuous integration: runs with the forge's secrets.
    ".github/**",
    ".gitlab-ci.yml",
    ".gitlab/**",
    ".forgejo/**",
    ".gitea/**",
    ".circleci/**",
    ".buildkite/**",
    ".woodpecker.yml",
    ".woodpecker/**",
    ".travis.yml",
    "Jenkinsfile",
    "azure-pipelines.yml",
    "bitbucket-pipelines.yml",
    // Agent programs: hooks, servers and plugins they start by themselves.
    "**/.claude/**",
    ".mcp.json",
    "**/.codex/**",
    "**/.gemini/**",
    "**/.cursor/**",
    "**/.opencode/**",
    "opencode.json",
    "opencode.jsonc",
    ".aider.conf.yml",
    // Editors, shells and commits on a person's machine.
    "**/.vscode/**",
    "**/.idea/**",
    "**/.zed/**",
    "**/.devcontainer/**",
    ".devcontainer.json",
    ".envrc",
    ".pre-commit-config.yaml",
    "**/.husky/**",
    "lefthook.yml",
    ".lefthook.yml",
    // How git treats the repository.
    ".gitmodules",
    ".gitattributes",
    // Licence texts.
    "LICENSE*",
    "COPYING*",
    "NOTICE*",
];

/// Files that say what a project depends on, in every campaign: the
/// manifests and lock files of common package managers, the files that say
/// where packages come from, and directories that hold copies of other
/// people's code.
///
/// A change to one of them changes what is downloaded and run when the
/// project is built: by the gates, by continuous integration and on a
/// person's machine. What becomes of such a change is the campaign's
/// choice ([`DependencyPolicy`]).
///
/// The match is by path alone. A manifest changes for other reasons too, a
/// version number or a new script, and such a change is taken for a change
/// of dependencies all the same. The mesh is wide on purpose: a false
/// alarm costs a look by a person, and a miss costs code nobody chose.
pub const DEFAULT_DEPENDENCY_PATHS: &[&str] = &[
    // Rust
    "Cargo.toml",
    "Cargo.lock",
    "**/.cargo/**",
    // JavaScript and TypeScript
    "package.json",
    "package-lock.json",
    "npm-shrinkwrap.json",
    "yarn.lock",
    "pnpm-lock.yaml",
    "pnpm-workspace.yaml",
    "bun.lock",
    "bun.lockb",
    "deno.json",
    "deno.jsonc",
    "deno.lock",
    ".npmrc",
    ".yarnrc",
    ".yarnrc.yml",
    // Python
    "pyproject.toml",
    "setup.py",
    "setup.cfg",
    "requirements*.txt",
    "**/requirements/*.txt",
    "constraints*.txt",
    "Pipfile",
    "Pipfile.lock",
    "poetry.lock",
    "uv.lock",
    "pdm.lock",
    "environment.yml",
    "environment.yaml",
    "pip.conf",
    // Go
    "go.mod",
    "go.sum",
    "go.work",
    "go.work.sum",
    // Java, Kotlin, Scala
    "pom.xml",
    "build.gradle",
    "build.gradle.kts",
    "settings.gradle",
    "settings.gradle.kts",
    "gradle.lockfile",
    "libs.versions.toml",
    "gradle-wrapper.properties",
    "build.sbt",
    // Ruby
    "Gemfile",
    "Gemfile.lock",
    "*.gemspec",
    // PHP
    "composer.json",
    "composer.lock",
    // .NET
    "*.csproj",
    "*.fsproj",
    "*.vbproj",
    "packages.config",
    "packages.lock.json",
    "Directory.Packages.props",
    "nuget.config",
    "paket.dependencies",
    "paket.lock",
    // Elixir and Erlang
    "mix.exs",
    "mix.lock",
    "rebar.config",
    "rebar.lock",
    // Swift and Objective-C
    "Package.swift",
    "Package.resolved",
    "Podfile",
    "Podfile.lock",
    // Dart
    "pubspec.yaml",
    "pubspec.lock",
    // C and C++
    "conanfile.txt",
    "conanfile.py",
    "vcpkg.json",
    // Haskell
    "*.cabal",
    "cabal.project",
    "cabal.project.freeze",
    "stack.yaml",
    "stack.yaml.lock",
    // Nix
    "flake.nix",
    "flake.lock",
    // Copies of other people's code.
    "**/vendor/**",
    "**/node_modules/**",
    "**/third_party/**",
];

/// Longest accepted pattern, in bytes.
pub const MAX_PATTERN_LEN: usize = 255;

/// Most paths a single [`Concern`] lists by name. The rest are counted.
pub const MAX_LISTED_PATHS: usize = 20;

/// Who merges.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MergeMode {
    /// The engine merges a change that meets every condition, and leaves
    /// the others to a person.
    Auto,
    /// The engine merges nothing. Every change waits for a person.
    Review,
}

impl MergeMode {
    /// `auto` or `review`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Review => "review",
        }
    }
}

/// What becomes of a change that touches the files that say what the
/// project depends on ([`DEFAULT_DEPENDENCY_PATHS`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum DependencyPolicy {
    /// It is judged like any other change.
    Allow,
    /// It is left for a person.
    #[default]
    Review,
    /// It is closed.
    Deny,
}

impl DependencyPolicy {
    /// `allow`, `review` or `deny`, as the configuration file spells it.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Allow => "allow",
            Self::Review => "review",
            Self::Deny => "deny",
        }
    }
}

/// The `[merge]` table, checked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MergeConfig {
    /// Who merges.
    pub mode: MergeMode,
    /// Most lines, added and deleted together, that are merged without a
    /// person. The engine's own documents about the iteration do not count.
    pub max_changed_lines: u64,
    /// Most files that are merged without a person, counted the same way.
    pub max_changed_files: u64,
    /// Most bytes a file that is not text may have. A change with a larger
    /// one is not pushed at all (see [`crate::refused_file`]).
    pub max_binary_bytes: u64,
    /// Protected patterns in addition to [`DEFAULT_PROTECTED_PATHS`].
    pub protected_paths: Vec<String>,
    /// Most test files a change may delete without a person looking.
    pub test_removal_limit: u64,
    /// Whether the forge's own checks have to succeed on the commit before
    /// the engine merges it.
    pub require_ci: bool,
    /// How long the engine waits for those checks before it leaves the
    /// change to a person.
    pub ci_timeout: Duration,
    /// Whether the engine merges by itself the change that undoes a merge
    /// of its own, when that merge left the base branch failing the gates.
    /// When this is off the undoing is proposed and left to a person.
    pub auto_revert: bool,
    /// What becomes of a change that touches dependency files.
    pub dependencies: DependencyPolicy,
    /// Dependency patterns in addition to [`DEFAULT_DEPENDENCY_PATHS`].
    pub dependency_paths: Vec<String>,
}

/// Most bytes of a file that is not text, unless the campaign says
/// otherwise: a mebibyte.
pub const DEFAULT_MAX_BINARY_BYTES: u64 = 1024 * 1024;

impl Default for MergeConfig {
    /// Review mode, 800 lines, 40 files, no extra patterns, no test file
    /// may go, no checks of the forge to wait for, an hour of patience
    /// where there are, a merge that broke the base branch is undone
    /// without asking, and a change of dependencies waits for a person.
    fn default() -> Self {
        Self {
            mode: MergeMode::Review,
            max_changed_lines: 800,
            max_changed_files: 40,
            max_binary_bytes: DEFAULT_MAX_BINARY_BYTES,
            protected_paths: Vec::new(),
            test_removal_limit: 0,
            require_ci: false,
            ci_timeout: Duration::from_secs(60 * 60),
            auto_revert: true,
            dependencies: DependencyPolicy::Review,
            dependency_paths: Vec::new(),
        }
    }
}

impl MergeConfig {
    /// Every dependency pattern: the defaults, then the campaign's own.
    pub fn dependency_patterns(&self) -> impl Iterator<Item = &str> {
        DEFAULT_DEPENDENCY_PATHS
            .iter()
            .copied()
            .chain(self.dependency_paths.iter().map(String::as_str))
    }

    /// The first dependency pattern that covers `path`, if one does.
    #[must_use]
    pub fn depending(&self, path: &str) -> Option<&str> {
        self.dependency_patterns()
            .find(|pattern| pattern_matches(pattern, path))
    }

    /// Every protected pattern: the defaults, then the campaign's own.
    pub fn protected_patterns(&self) -> impl Iterator<Item = &str> {
        DEFAULT_PROTECTED_PATHS
            .into_iter()
            .chain(self.protected_paths.iter().map(String::as_str))
    }

    /// The first protected pattern that covers `path`.
    #[must_use]
    pub fn protecting(&self, path: &str) -> Option<&str> {
        self.protected_patterns()
            .find(|pattern| pattern_matches(pattern, path))
    }
}

/// Why `pattern` cannot be used, or `None` when it can.
#[must_use]
pub fn pattern_problem(pattern: &str) -> Option<&'static str> {
    if pattern.is_empty() {
        return Some("must not be empty");
    }
    if pattern.len() > MAX_PATTERN_LEN {
        return Some("is too long");
    }
    if pattern.starts_with('/') || pattern.ends_with('/') {
        return Some("must be relative to the root of the repository and name files, not end in /");
    }
    if pattern.chars().any(char::is_control) {
        return Some("must not contain control characters");
    }
    for segment in pattern.split('/') {
        match segment {
            "" => return Some("must not contain an empty path segment"),
            "." | ".." => return Some("must not contain . or .. as a path segment"),
            "**" => {}
            other if other.contains("**") => {
                return Some("may use ** only as a whole path segment");
            }
            _ => {}
        }
    }
    None
}

/// Whether `pattern` covers `path`, by the rules at the top of this module.
///
/// A pattern that [`pattern_problem`] refuses matches nothing useful; check
/// patterns when they are read, not here.
#[must_use]
pub fn pattern_matches(pattern: &str, path: &str) -> bool {
    let path: Vec<&str> = path
        .split('/')
        .filter(|segment| !segment.is_empty())
        .collect();
    if path.is_empty() {
        return false;
    }
    if !pattern.contains('/') {
        return path
            .last()
            .is_some_and(|name| segment_matches(pattern.as_bytes(), name.as_bytes()));
    }
    let pattern: Vec<&str> = pattern.split('/').collect();
    segments_match(&pattern, &path)
}

fn segments_match(pattern: &[&str], path: &[&str]) -> bool {
    match pattern.split_first() {
        None => path.is_empty(),
        Some((&"**", rest)) => {
            // Zero or more whole segments.
            (0..=path.len()).any(|skipped| segments_match(rest, &path[skipped..]))
        }
        Some((first, rest)) => match path.split_first() {
            Some((name, path_rest)) => {
                segment_matches(first.as_bytes(), name.as_bytes())
                    && segments_match(rest, path_rest)
            }
            None => false,
        },
    }
}

/// `*` and `?` within one segment, ASCII case ignored.
fn segment_matches(pattern: &[u8], name: &[u8]) -> bool {
    // The classic two-pointer walk with one remembered star.
    let (mut p, mut n) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while n < name.len() {
        if p < pattern.len()
            && (pattern[p] == b'?' || pattern[p].eq_ignore_ascii_case(&name[n]))
            && pattern[p] != b'*'
        {
            p += 1;
            n += 1;
        } else if p < pattern.len() && pattern[p] == b'*' {
            star = Some((p, n));
            p += 1;
        } else if let Some((star_p, star_n)) = star {
            p = star_p + 1;
            n = star_n + 1;
            star = Some((star_p, star_n + 1));
        } else {
            return false;
        }
    }
    pattern[p..].iter().all(|byte| *byte == b'*')
}

/// Whether a path looks like a test by the conventions of common languages:
/// a `test`, `tests`, `__tests__`, `spec` or `specs` directory, or a file
/// name such as `test_x.py`, `x_test.go`, `x.test.ts`, `x.spec.js`,
/// `XTest.java`, `XTests.cs` or `x_spec.rb`.
///
/// This is a net with wide meshes on purpose. It is used for one thing: a
/// change that *deletes* such files goes to a person.
#[must_use]
pub fn looks_like_test(path: &str) -> bool {
    let mut segments: Vec<&str> = path
        .split('/')
        .filter(|segment| !segment.is_empty())
        .collect();
    let Some(file) = segments.pop() else {
        return false;
    };
    let in_test_directory = segments.iter().any(|segment| {
        ["test", "tests", "__tests__", "spec", "specs"]
            .iter()
            .any(|name| segment.eq_ignore_ascii_case(name))
    });
    if in_test_directory {
        return true;
    }
    let (stem, extension) = file.rsplit_once('.').unwrap_or((file, ""));
    if extension.is_empty() {
        return false;
    }
    let lower = stem.to_ascii_lowercase();
    lower.starts_with("test_")
        || lower.ends_with("_test")
        || lower.ends_with("_spec")
        || lower.ends_with(".test")
        || lower.ends_with(".spec")
        || (stem.ends_with("Test") || stem.ends_with("Tests")) && stem.len() > 5
}

/// What happened to one path of a change.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PathChange {
    /// The path is new.
    Added,
    /// The path existed and its content or mode changed.
    Modified,
    /// The path is gone.
    Deleted,
}

/// One path of a change, as the policy needs to see it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChangedPath<'a> {
    /// The path from the root of the repository.
    pub path: &'a str,
    /// What happened to it.
    pub change: PathChange,
    /// Lines added and deleted, or `None` when lines cannot be counted, as
    /// for a binary file.
    pub lines: Option<(u64, u64)>,
    /// True when the path is another repository recorded as a pointer: its
    /// files are not part of the change and nobody measured them.
    pub nested_repository: bool,
    /// True when the path is a document the engine keeps about the
    /// iteration, such as its plan. How large the work is does not depend
    /// on it, so the size limits leave it out. Everything else holds for it
    /// as for any path.
    pub record: bool,
}

/// What the engine measured about a change.
#[derive(Clone, Copy, Debug)]
pub struct MergeInput<'a> {
    /// Whether every required gate passed on exactly the commit that would
    /// be merged.
    pub gates_passed: bool,
    /// The paths the change touches.
    pub paths: &'a [ChangedPath<'a>],
    /// Whether a person asked that the change be left alone.
    pub held: bool,
}

/// A reason to leave a change to a person.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "concern", rename_all = "snake_case")]
pub enum Concern {
    /// The change touches protected paths.
    ProtectedPaths {
        /// The paths, each with the pattern that covers it, at most
        /// [`MAX_LISTED_PATHS`].
        paths: Vec<ProtectedHit>,
        /// How many more there are.
        more: u64,
    },
    /// The tree contains other repositories. Their files were neither
    /// measured nor judged.
    NestedRepositories {
        /// Where they are, at most [`MAX_LISTED_PATHS`].
        paths: Vec<String>,
        /// How many more there are.
        more: u64,
    },
    /// The change touches the files that say what the project depends on.
    Dependencies {
        /// The files, at most [`MAX_LISTED_PATHS`].
        paths: Vec<String>,
        /// How many more there are.
        more: u64,
    },
    /// The change deletes more test files than the campaign allows.
    TestsRemoved {
        /// The deleted files, at most [`MAX_LISTED_PATHS`].
        paths: Vec<String>,
        /// How many test files the change deletes.
        count: u64,
        /// How many it may delete.
        limit: u64,
    },
    /// The change adds and deletes more lines than the campaign allows.
    TooManyLines {
        /// Lines added and deleted.
        lines: u64,
        /// The limit.
        limit: u64,
    },
    /// The change touches more files than the campaign allows.
    TooManyFiles {
        /// Files touched.
        files: u64,
        /// The limit.
        limit: u64,
    },
    /// A person asked that the change be left alone.
    Held,
    /// The campaign is in review mode: the engine merges nothing.
    ReviewMode,
}

/// A protected path and the pattern that covers it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ProtectedHit {
    /// The path.
    pub path: String,
    /// The pattern.
    pub pattern: String,
}

fn listed(paths: &[String], more: u64, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.write_str(&paths.join(", "))?;
    if more > 0 {
        write!(f, " and {more} more")?;
    }
    Ok(())
}

impl fmt::Display for Concern {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ProtectedPaths { paths, more } => {
                f.write_str("it touches protected paths: ")?;
                let shown: Vec<String> = paths
                    .iter()
                    .map(|hit| format!("{} (protected by {})", hit.path, hit.pattern))
                    .collect();
                listed(&shown, *more, f)
            }
            Self::NestedRepositories { paths, more } => {
                f.write_str("it contains other repositories, whose files were not looked at: ")?;
                listed(paths, *more, f)
            }
            Self::Dependencies { paths, more } => {
                f.write_str("it changes what the project depends on: ")?;
                listed(paths, *more, f)
            }
            Self::TestsRemoved {
                paths,
                count,
                limit,
            } => {
                let files = if *count == 1 { "file" } else { "files" };
                write!(f, "it deletes {count} test {files}, where {limit} may go: ")?;
                listed(paths, count.saturating_sub(paths.len() as u64), f)
            }
            Self::TooManyLines { lines, limit } => {
                write!(
                    f,
                    "it changes {lines} lines; up to {limit} are merged unseen"
                )
            }
            Self::TooManyFiles { files, limit } => {
                write!(
                    f,
                    "it touches {files} files; up to {limit} are merged unseen"
                )
            }
            Self::Held => f.write_str("a person put it on hold"),
            Self::ReviewMode => {
                f.write_str("the campaign is in review mode, where the engine merges nothing")
            }
        }
    }
}

/// What becomes of a change.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum MergeDecision {
    /// Merge it.
    Merge,
    /// Leave it open for a person.
    Escalate {
        /// Every reason, most serious first.
        concerns: Vec<Concern>,
    },
    /// Close it. With no concern the gates did not pass on the commit that
    /// would be merged. With concerns the campaign does not take a change
    /// of this kind, whoever looks at it.
    Reject {
        /// Why, when it is not the gates.
        concerns: Vec<Concern>,
    },
}

impl MergeDecision {
    /// `merge`, `escalate` or `reject`.
    #[must_use]
    pub const fn name(&self) -> &'static str {
        match self {
            Self::Merge => "merge",
            Self::Escalate { .. } => "escalate",
            Self::Reject { .. } => "reject",
        }
    }
}

fn first_paths<'a>(paths: impl Iterator<Item = &'a str>) -> (Vec<String>, u64) {
    let mut listed = Vec::new();
    let mut more = 0_u64;
    for path in paths {
        if listed.len() < MAX_LISTED_PATHS {
            listed.push(path.to_owned());
        } else {
            more += 1;
        }
    }
    (listed, more)
}

/// Decides what becomes of a change.
///
/// A change whose gates did not pass is closed, whatever else is true of
/// it, and so is a change of dependencies in a campaign that denies them.
/// Otherwise every reason to involve a person is collected; with none, and
/// in [`MergeMode::Auto`], the change is merged.
#[must_use]
pub fn evaluate(config: &MergeConfig, input: &MergeInput<'_>) -> MergeDecision {
    if !input.gates_passed {
        return MergeDecision::Reject {
            concerns: Vec::new(),
        };
    }
    let dependencies = match config.dependencies {
        DependencyPolicy::Allow => None,
        DependencyPolicy::Review | DependencyPolicy::Deny => {
            let (paths, more) = first_paths(
                input
                    .paths
                    .iter()
                    .filter(|changed| config.depending(changed.path).is_some())
                    .map(|changed| changed.path),
            );
            (!paths.is_empty()).then_some(Concern::Dependencies { paths, more })
        }
    };
    if config.dependencies == DependencyPolicy::Deny
        && let Some(concern) = dependencies
    {
        return MergeDecision::Reject {
            concerns: vec![concern],
        };
    }
    let mut concerns = Vec::new();

    let mut hits = Vec::new();
    let mut more_hits = 0_u64;
    for changed in input.paths {
        if let Some(pattern) = config.protecting(changed.path) {
            if hits.len() < MAX_LISTED_PATHS {
                hits.push(ProtectedHit {
                    path: changed.path.to_owned(),
                    pattern: pattern.to_owned(),
                });
            } else {
                more_hits += 1;
            }
        }
    }
    if !hits.is_empty() {
        concerns.push(Concern::ProtectedPaths {
            paths: hits,
            more: more_hits,
        });
    }

    let (nested, more_nested) = first_paths(
        input
            .paths
            .iter()
            .filter(|changed| changed.nested_repository)
            .map(|changed| changed.path),
    );
    if !nested.is_empty() {
        concerns.push(Concern::NestedRepositories {
            paths: nested,
            more: more_nested,
        });
    }

    concerns.extend(dependencies);

    let removed_tests = || {
        input
            .paths
            .iter()
            .filter(|changed| {
                changed.change == PathChange::Deleted && looks_like_test(changed.path)
            })
            .map(|changed| changed.path)
    };
    let removed = removed_tests().count() as u64;
    if removed > config.test_removal_limit {
        let (paths, _) = first_paths(removed_tests());
        concerns.push(Concern::TestsRemoved {
            paths,
            count: removed,
            limit: config.test_removal_limit,
        });
    }

    let counted = || input.paths.iter().filter(|changed| !changed.record);
    let lines = counted()
        .filter_map(|changed| changed.lines)
        .fold(0_u64, |sum, (added, deleted)| {
            sum.saturating_add(added).saturating_add(deleted)
        });
    if lines > config.max_changed_lines {
        concerns.push(Concern::TooManyLines {
            lines,
            limit: config.max_changed_lines,
        });
    }
    let files = counted().count() as u64;
    if files > config.max_changed_files {
        concerns.push(Concern::TooManyFiles {
            files,
            limit: config.max_changed_files,
        });
    }

    if input.held {
        concerns.push(Concern::Held);
    }
    if config.mode == MergeMode::Review {
        concerns.push(Concern::ReviewMode);
    }

    if concerns.is_empty() {
        MergeDecision::Merge
    } else {
        MergeDecision::Escalate { concerns }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn auto() -> MergeConfig {
        MergeConfig {
            mode: MergeMode::Auto,
            ..MergeConfig::default()
        }
    }

    fn modified(path: &str, added: u64, deleted: u64) -> ChangedPath<'_> {
        ChangedPath {
            path,
            change: PathChange::Modified,
            lines: Some((added, deleted)),
            nested_repository: false,
            record: false,
        }
    }

    fn deleted(path: &str) -> ChangedPath<'_> {
        ChangedPath {
            path,
            change: PathChange::Deleted,
            lines: Some((0, 10)),
            nested_repository: false,
            record: false,
        }
    }

    fn decide(config: &MergeConfig, paths: &[ChangedPath<'_>]) -> MergeDecision {
        evaluate(
            config,
            &MergeInput {
                gates_passed: true,
                paths,
                held: false,
            },
        )
    }

    fn concerns(decision: MergeDecision) -> Vec<Concern> {
        match decision {
            MergeDecision::Escalate { concerns } => concerns,
            other => panic!("not escalated: {other:?}"),
        }
    }

    #[test]
    fn every_default_pattern_is_usable() {
        for pattern in DEFAULT_PROTECTED_PATHS {
            assert_eq!(pattern_problem(pattern), None, "{pattern}");
        }
        let unique: std::collections::BTreeSet<_> = DEFAULT_PROTECTED_PATHS.into_iter().collect();
        assert_eq!(unique.len(), DEFAULT_PROTECTED_PATHS.len());
    }

    #[test]
    fn patterns_follow_the_documented_rules() {
        let cases = [
            // Without a slash: the last segment, at any depth.
            ("LICENSE*", "LICENSE", true),
            ("LICENSE*", "LICENSE.md", true),
            ("LICENSE*", "vendor/dep/LICENSE-MIT", true),
            ("LICENSE*", "docs/licenses.md", true),
            ("LICENSE*", "src/unlicensed.rs", false),
            (".gitattributes", "a/b/.gitattributes", true),
            (".gitattributes", ".gitattributes.bak", false),
            ("treadmill.toml", "treadmill.toml", true),
            ("treadmill.toml", "examples/treadmill.toml", true),
            // With a slash: from the root.
            (".treadmill/MISSION.md", ".treadmill/MISSION.md", true),
            (".treadmill/MISSION.md", "x/.treadmill/MISSION.md", false),
            (".github/**", ".github/workflows/ci.yml", true),
            (".github/**", ".github", true),
            (".github/**", ".githubx/workflows/ci.yml", false),
            (".github/**", "docs/.github/x", false),
            // A leading ** makes a directory count at any depth.
            ("**/.claude/**", ".claude/settings.json", true),
            ("**/.claude/**", "packages/a/.claude/hooks/x.sh", true),
            ("**/.claude/**", "packages/a/.claude", true),
            ("**/.claude/**", "claude/settings.json", false),
            // Wildcards stay inside a segment.
            ("src/*.rs", "src/lib.rs", true),
            ("src/*.rs", "src/a/lib.rs", false),
            ("src/?.rs", "src/a.rs", true),
            ("src/?.rs", "src/ab.rs", false),
            ("a/**/z", "a/z", true),
            ("a/**/z", "a/b/c/z", true),
            ("a/**/z", "a/b/c/zz", false),
            ("*a*b*", "xxaxxbxx", true),
            ("*a*b*", "xxbxxaxx", false),
            // Case is ignored: on some machines `.GITHUB` is `.github`.
            (".github/**", ".GitHub/workflows/ci.yml", true),
            ("license*", "LICENSE", true),
            ("Jenkinsfile", "jenkinsfile", true),
        ];
        for (pattern, path, expected) in cases {
            assert_eq!(
                pattern_matches(pattern, path),
                expected,
                "{pattern} against {path}"
            );
        }
        assert!(!pattern_matches("*", ""));
    }

    #[test]
    fn unusable_patterns_are_named() {
        for bad in [
            "",
            "/etc/passwd",
            "dir/",
            "a//b",
            "a/../b",
            "./a",
            "a/**b",
            "a\nb",
        ] {
            assert!(pattern_problem(bad).is_some(), "{bad:?}");
        }
        assert!(pattern_problem(&"x".repeat(MAX_PATTERN_LEN + 1)).is_some());
        for good in ["a", "a/b", "**/a", "a/**", "a/**/b", "*.md", "a*b?c"] {
            assert_eq!(pattern_problem(good), None, "{good:?}");
        }
    }

    #[test]
    fn a_plain_change_is_merged_in_auto_mode_only() {
        let paths = [modified("src/dice.rs", 30, 2), modified("README.md", 3, 0)];
        assert_eq!(decide(&auto(), &paths), MergeDecision::Merge);
        assert_eq!(
            concerns(decide(&MergeConfig::default(), &paths)),
            [Concern::ReviewMode]
        );
    }

    #[test]
    fn failed_gates_close_the_change_whatever_else_is_true() {
        let paths = [modified("treadmill.toml", 1, 1)];
        for config in [auto(), MergeConfig::default()] {
            assert_eq!(
                evaluate(
                    &config,
                    &MergeInput {
                        gates_passed: false,
                        paths: &paths,
                        held: true
                    }
                ),
                MergeDecision::Reject {
                    concerns: Vec::new()
                }
            );
        }
    }

    #[test]
    fn a_change_of_dependencies_follows_the_campaigns_choice() {
        let paths = [
            modified("src/dice.rs", 30, 2),
            modified("Cargo.toml", 1, 0),
            modified("crates/dice/Cargo.lock", 12, 3),
        ];
        let concern = Concern::Dependencies {
            paths: vec!["Cargo.toml".into(), "crates/dice/Cargo.lock".into()],
            more: 0,
        };
        assert_eq!(
            concern.to_string(),
            "it changes what the project depends on: Cargo.toml, crates/dice/Cargo.lock"
        );

        // By default a person looks.
        assert_eq!(
            concerns(decide(&auto(), &paths)),
            std::slice::from_ref(&concern)
        );
        // A campaign can take such changes like any other, or not at all.
        let with = |dependencies| MergeConfig {
            dependencies,
            ..auto()
        };
        assert_eq!(
            decide(&with(DependencyPolicy::Allow), &paths),
            MergeDecision::Merge
        );
        assert_eq!(
            decide(&with(DependencyPolicy::Deny), &paths),
            MergeDecision::Reject {
                concerns: vec![concern.clone()]
            }
        );
        // Denied is denied in review mode too: no person is asked.
        assert_eq!(
            decide(
                &MergeConfig {
                    dependencies: DependencyPolicy::Deny,
                    ..MergeConfig::default()
                },
                &paths
            ),
            MergeDecision::Reject {
                concerns: vec![concern]
            }
        );
        // A change that touches none of those files is not held up.
        let plain = [modified("src/dice.rs", 30, 2)];
        for policy in [
            DependencyPolicy::Allow,
            DependencyPolicy::Review,
            DependencyPolicy::Deny,
        ] {
            assert_eq!(decide(&with(policy), &plain), MergeDecision::Merge);
        }
    }

    #[test]
    fn dependency_files_are_known_by_name_at_any_depth() {
        let config = MergeConfig {
            dependency_paths: vec!["deps/**".into(), "*.lockfile".into()],
            ..MergeConfig::default()
        };
        for path in [
            "Cargo.toml",
            "crates/core/Cargo.toml",
            "cargo.lock",
            ".cargo/config.toml",
            "web/package.json",
            "web/pnpm-lock.yaml",
            "requirements.txt",
            "requirements-dev.txt",
            "services/api/requirements/prod.txt",
            "go.sum",
            "app/build.gradle.kts",
            "gradle/wrapper/gradle-wrapper.properties",
            "gradle/libs.versions.toml",
            "tool.gemspec",
            "src/App/App.csproj",
            "flake.lock",
            "vendor/github.com/x/y/z.go",
            "web/node_modules/left-pad/index.js",
            "third_party/zlib/zlib.h",
            // The campaign's own.
            "deps/list.txt",
            "tools/x.lockfile",
        ] {
            assert!(config.depending(path).is_some(), "{path}");
        }
        for path in [
            "src/cargo.rs",
            "docs/Cargo.toml.md",
            "src/package.json.ts",
            "src/requirements.rs",
            "vendor.txt",
            "src/vendored.rs",
            "README.md",
        ] {
            assert_eq!(config.depending(path), None, "{path}");
        }
        // Every pattern of the list is one the matcher takes.
        for pattern in DEFAULT_DEPENDENCY_PATHS {
            assert_eq!(pattern_problem(pattern), None, "{pattern}");
        }
        assert_eq!(DependencyPolicy::default(), DependencyPolicy::Review);
        assert_eq!(DependencyPolicy::Deny.as_str(), "deny");
    }

    #[test]
    fn protected_paths_go_to_a_person() {
        let paths = [
            modified("src/lib.rs", 1, 0),
            modified(".github/workflows/ci.yml", 1, 1),
            modified(".claude/settings.json", 4, 0),
            deleted("LICENSE"),
        ];
        let found = concerns(decide(&auto(), &paths));
        assert_eq!(
            found,
            [Concern::ProtectedPaths {
                paths: vec![
                    ProtectedHit {
                        path: ".github/workflows/ci.yml".into(),
                        pattern: ".github/**".into()
                    },
                    ProtectedHit {
                        path: ".claude/settings.json".into(),
                        pattern: "**/.claude/**".into()
                    },
                    ProtectedHit {
                        path: "LICENSE".into(),
                        pattern: "LICENSE*".into()
                    },
                ],
                more: 0
            }]
        );
        let text = found[0].to_string();
        assert!(
            text.contains(".claude/settings.json (protected by **/.claude/**)"),
            "{text}"
        );
    }

    #[test]
    fn the_campaign_adds_patterns_and_cannot_remove_the_defaults() {
        let config = MergeConfig {
            protected_paths: vec!["db/migrations/**".into()],
            ..auto()
        };
        assert_eq!(
            config.protecting("db/migrations/0001.sql"),
            Some("db/migrations/**")
        );
        assert_eq!(config.protecting("treadmill.toml"), Some("treadmill.toml"));
        assert_eq!(config.protecting("src/lib.rs"), None);
        assert!(matches!(
            decide(&config, &[modified("db/migrations/0001.sql", 1, 0)]),
            MergeDecision::Escalate { .. }
        ));
    }

    #[test]
    fn long_lists_are_cut_and_counted() {
        let names: Vec<String> = (0..25).map(|n| format!(".github/f{n}")).collect();
        let paths: Vec<ChangedPath<'_>> = names.iter().map(|name| modified(name, 1, 0)).collect();
        let found = concerns(decide(&auto(), &paths));
        let Concern::ProtectedPaths { paths, more } = &found[0] else {
            panic!("{found:?}");
        };
        assert_eq!(paths.len(), MAX_LISTED_PATHS);
        assert_eq!(*more, 5);
        assert!(found[0].to_string().ends_with("and 5 more"));
    }

    #[test]
    fn size_limits_count_lines_both_ways_and_every_file() {
        let config = MergeConfig {
            max_changed_lines: 100,
            max_changed_files: 3,
            ..auto()
        };
        // Exactly at the limits: merged.
        let at_limit = [
            modified("a", 60, 0),
            modified("b", 0, 40),
            ChangedPath {
                path: "logo.png",
                change: PathChange::Added,
                lines: None,
                nested_repository: false,
                record: false,
            },
        ];
        assert_eq!(decide(&config, &at_limit), MergeDecision::Merge);

        // What the engine writes about the iteration is not work.
        let record = |path: &'static str| ChangedPath {
            record: true,
            ..modified(path, 90, 0)
        };
        let with_records = [
            at_limit[0],
            at_limit[1],
            at_limit[2],
            record(".treadmill/iterations/000007/plan.json"),
            record(".treadmill/iterations/000007/report.md"),
        ];
        assert_eq!(decide(&config, &with_records), MergeDecision::Merge);

        let one_line_more = [modified("a", 60, 0), modified("b", 1, 40)];
        assert_eq!(
            concerns(decide(&config, &one_line_more)),
            [Concern::TooManyLines {
                lines: 101,
                limit: 100
            }]
        );
        let one_file_more = [
            modified("a", 1, 0),
            modified("b", 1, 0),
            modified("c", 1, 0),
            modified("d", 1, 0),
        ];
        assert_eq!(
            concerns(decide(&config, &one_file_more)),
            [Concern::TooManyFiles { files: 4, limit: 3 }]
        );
        // Counts that would overflow saturate instead.
        let huge = [modified("a", u64::MAX, u64::MAX)];
        assert!(matches!(
            concerns(decide(&config, &huge))[0],
            Concern::TooManyLines {
                lines: u64::MAX,
                ..
            }
        ));
    }

    #[test]
    fn nested_repositories_and_holds_go_to_a_person() {
        let paths = [ChangedPath {
            path: "tools/kit",
            change: PathChange::Added,
            lines: None,
            nested_repository: true,
            record: false,
        }];
        assert_eq!(
            concerns(decide(&auto(), &paths)),
            [Concern::NestedRepositories {
                paths: vec!["tools/kit".into()],
                more: 0
            }]
        );
        let held = evaluate(
            &auto(),
            &MergeInput {
                gates_passed: true,
                paths: &[modified("a", 1, 0)],
                held: true,
            },
        );
        assert_eq!(concerns(held), [Concern::Held]);
    }

    #[test]
    fn deleting_tests_goes_to_a_person() {
        let paths = [deleted("tests/dice.rs"), deleted("src/old.rs")];
        assert_eq!(
            concerns(decide(&auto(), &paths)),
            [Concern::TestsRemoved {
                paths: vec!["tests/dice.rs".into()],
                count: 1,
                limit: 0
            }]
        );
        // Changing a test, or adding one, is the ordinary work.
        let ordinary = [
            modified("tests/dice.rs", 5, 5),
            ChangedPath {
                path: "tests/new.rs",
                change: PathChange::Added,
                lines: Some((20, 0)),
                nested_repository: false,
                record: false,
            },
            deleted("src/old.rs"),
        ];
        assert_eq!(decide(&auto(), &ordinary), MergeDecision::Merge);
        // The limit is the campaign's to raise.
        let lenient = MergeConfig {
            test_removal_limit: 1,
            ..auto()
        };
        assert_eq!(decide(&lenient, &paths), MergeDecision::Merge);
    }

    #[test]
    fn test_files_are_recognized_by_common_conventions() {
        for path in [
            "tests/a.rs",
            "crates/x/tests/it.rs",
            "src/__tests__/a.js",
            "spec/models/user_spec.rb",
            "test/unit.c",
            "pkg/dice_test.go",
            "app/test_dice.py",
            "web/dice.test.ts",
            "web/dice.spec.js",
            "src/main/DiceTest.java",
            "src/DiceTests.cs",
            "Tests/Thing.swift",
        ] {
            assert!(looks_like_test(path), "{path}");
        }
        for path in [
            "src/dice.rs",
            "src/contest.rs",
            "src/latest.py",
            "docs/testing.md",
            "src/attestation/mod.rs",
            "Test",
            "src/Test.java",
            "",
        ] {
            assert!(!looks_like_test(path), "{path}");
        }
    }

    #[test]
    fn several_concerns_come_in_a_fixed_order() {
        let config = MergeConfig {
            max_changed_lines: 1,
            ..MergeConfig::default()
        };
        let paths = [
            modified(".mcp.json", 5, 0),
            modified("Cargo.lock", 1, 1),
            deleted("tests/a.rs"),
        ];
        let found = concerns(evaluate(
            &config,
            &MergeInput {
                gates_passed: true,
                paths: &paths,
                held: true,
            },
        ));
        let names: Vec<&str> = found
            .iter()
            .map(|concern| match concern {
                Concern::ProtectedPaths { .. } => "protected",
                Concern::NestedRepositories { .. } => "nested",
                Concern::Dependencies { .. } => "dependencies",
                Concern::TestsRemoved { .. } => "tests",
                Concern::TooManyLines { .. } => "lines",
                Concern::TooManyFiles { .. } => "files",
                Concern::Held => "held",
                Concern::ReviewMode => "review",
            })
            .collect();
        assert_eq!(
            names,
            [
                "protected",
                "dependencies",
                "tests",
                "lines",
                "held",
                "review"
            ]
        );
    }

    #[test]
    fn decisions_and_concerns_serialize_for_the_ledger() {
        let decision = MergeDecision::Escalate {
            concerns: vec![
                Concern::TooManyFiles {
                    files: 41,
                    limit: 40,
                },
                Concern::ReviewMode,
            ],
        };
        assert_eq!(
            serde_json::to_value(&decision).unwrap(),
            serde_json::json!({
                "decision": "escalate",
                "concerns": [
                    {"concern": "too_many_files", "files": 41, "limit": 40},
                    {"concern": "review_mode"}
                ]
            })
        );
        assert_eq!(MergeDecision::Merge.name(), "merge");
        let rejected = MergeDecision::Reject {
            concerns: vec![Concern::Dependencies {
                paths: vec!["go.mod".into()],
                more: 0,
            }],
        };
        assert_eq!(rejected.name(), "reject");
        assert_eq!(
            serde_json::to_value(&rejected).unwrap(),
            serde_json::json!({
                "decision": "reject",
                "concerns": [{"concern": "dependencies", "paths": ["go.mod"], "more": 0}]
            })
        );
        assert_eq!(MergeMode::Auto.as_str(), "auto");
        assert_eq!(MergeMode::Review.as_str(), "review");
    }
}
