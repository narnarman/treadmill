//! Running the git command line under supervision.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use treadmill_proc::{Cancel, Capture, End, Env, Limits, Spec, Stdin};

use crate::error::Error;

/// Most output kept from one git command. Commands whose output is parsed
/// fail instead of working on a cut-off answer.
const MAX_OUTPUT: u64 = 64 * 1024 * 1024;

/// The oldest git release this crate is written for: the one that the oldest
/// supported distribution ships. No option newer than this release is used.
pub const MIN_VERSION: Version = Version {
    major: 2,
    minor: 34,
    patch: 0,
};

/// A git release number.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version {
    /// `2` in `2.43.1`.
    pub major: u32,
    /// `43` in `2.43.1`.
    pub minor: u32,
    /// `1` in `2.43.1`.
    pub patch: u32,
}

impl std::fmt::Display for Version {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

impl Version {
    /// Reads the answer of `git version`, such as `git version 2.43.0` or
    /// `git version 2.39.5 (Apple Git-154)`.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        let numbers = text.trim().strip_prefix("git version ")?;
        let mut parts = numbers
            .split(|character: char| !character.is_ascii_digit())
            .map(str::parse::<u32>);
        let major = parts.next()?.ok()?;
        let minor = parts.next()?.ok()?;
        // Release candidates and vendor builds do not always have a third
        // number.
        let patch = parts.next().and_then(Result::ok).unwrap_or(0);
        Some(Self {
            major,
            minor,
            patch,
        })
    }
}

/// Who the engine's commits are made by.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Identity {
    /// The name in the author and committer fields.
    pub name: String,
    /// The email address in the author and committer fields.
    pub email: String,
}

impl Default for Identity {
    fn default() -> Self {
        Self {
            name: "Treadmill".to_owned(),
            email: "treadmill@localhost".to_owned(),
        }
    }
}

/// How git is run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Options {
    /// The git program. Looked up in `PATH` if it has no slash.
    pub program: OsString,
    /// A directory for the output files of running commands. It is created
    /// if needed; its files are removed as soon as they have been read.
    pub scratch: PathBuf,
    /// The home directory git sees, and with it the user's global
    /// configuration. `None` passes on the engine's own `HOME`.
    pub home: Option<PathBuf>,
    /// Names of further environment variables that git may see, such as
    /// `SSH_AUTH_SOCK`. Everything else in the engine's environment is kept
    /// from it.
    pub env_allow: Vec<String>,
    /// Author and committer of the commits made here.
    pub identity: Identity,
    /// The prefix of the branches the engine owns, such as `treadmill/`.
    /// Branches are created and deleted only under it.
    pub owned_prefix: String,
    /// Time allowed for a command that works on local files only.
    pub local_timeout: Duration,
    /// Time allowed for a command that talks to a remote.
    pub network_timeout: Duration,
    /// Time between `SIGTERM` and `SIGKILL` when a command is cut short.
    pub term_grace: Duration,
}

impl Options {
    /// Defaults for everything but the scratch directory.
    #[must_use]
    pub fn new(scratch: impl Into<PathBuf>) -> Self {
        Self {
            program: "git".into(),
            scratch: scratch.into(),
            home: None,
            env_allow: Vec::new(),
            identity: Identity::default(),
            owned_prefix: "treadmill/".to_owned(),
            local_timeout: Duration::from_secs(2 * 60),
            network_timeout: Duration::from_secs(10 * 60),
            term_grace: Duration::from_secs(10),
        }
    }
}

/// Whether a command stays on this machine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Reach {
    /// Files only.
    Local,
    /// A remote is contacted.
    Network,
}

/// What a finished git command left behind.
#[derive(Debug)]
pub(crate) struct Output {
    /// The exit code.
    pub(crate) code: i32,
    /// Standard output, as written.
    pub(crate) stdout: Vec<u8>,
    /// Standard error, for messages.
    pub(crate) stderr: String,
    /// The command line without the fixed settings, for messages.
    pub(crate) command: String,
}

impl Output {
    /// Standard output as text without the final line break.
    pub(crate) fn text(&self) -> String {
        String::from_utf8_lossy(&self.stdout).trim_end().to_owned()
    }

    /// The error for a command that should have succeeded.
    pub(crate) fn failed(self) -> Error {
        Error::Failed {
            command: self.command,
            code: self.code,
            stderr: last_lines(&self.stderr, 20),
        }
    }

    /// The error for an answer this crate cannot read.
    pub(crate) fn unexpected(&self, what: &str) -> Error {
        Error::Unexpected {
            command: self.command.clone(),
            what: what.to_owned(),
        }
    }
}

fn last_lines(text: &str, count: usize) -> String {
    let lines: Vec<&str> = text.trim_end().lines().collect();
    lines[lines.len().saturating_sub(count)..].join("\n")
}

/// The git command line, run under the process supervisor with fixed, safe
/// settings.
///
/// One value serves any number of repositories and may be shared between
/// threads. Every operation names the repository or working tree it applies
/// to.
#[derive(Debug)]
pub struct Git {
    options: Options,
    cancel: Cancel,
    serial: AtomicU64,
}

/// Settings given to every command. They are passed on the command line, so
/// they win over whatever the repository's own configuration says.
///
/// The repository's configuration file and hook directory are writable by
/// anything that can write the working tree, which includes the agent. A
/// hook or a helper program named there would run inside the engine's git,
/// with the engine's environment.
const FIXED_SETTINGS: &[&str] = &[
    // No hooks: not on commit, not on push, not on ref updates.
    "core.hooksPath=/dev/null",
    // No file system monitor program.
    "core.fsmonitor=false",
    // No pager and no editor program.
    "core.pager=cat",
    "core.editor=true",
    // No signing: it would start gpg or ssh-keygen and may ask for a key.
    "commit.gpgSign=false",
    "tag.gpgSign=false",
    // No transport that runs an arbitrary command.
    "protocol.ext.allow=never",
    // No background maintenance: it detaches from the process group and
    // would outlive the command that started it.
    "gc.auto=0",
    "gc.autoDetach=false",
    "maintenance.auto=false",
    // Plain, stable output.
    "core.quotePath=false",
    "color.ui=false",
    "advice.detachedHead=false",
    "merge.conflictStyle=merge",
];

impl Git {
    /// Prepares to run git with `options`. `cancel` ends a running command.
    #[must_use]
    pub fn new(options: Options, cancel: Cancel) -> Self {
        Self {
            options,
            cancel,
            serial: AtomicU64::new(0),
        }
    }

    /// The options given to [`new`](Self::new).
    #[must_use]
    pub const fn options(&self) -> &Options {
        &self.options
    }

    /// Whether `branch` is one the engine may create and delete.
    #[must_use]
    pub fn owns(&self, branch: &str) -> bool {
        !self.options.owned_prefix.is_empty()
            && branch.len() > self.options.owned_prefix.len()
            && branch.starts_with(&self.options.owned_prefix)
    }

    /// The release of the git program.
    ///
    /// # Errors
    ///
    /// Returns an error when git cannot be run or its answer is not a
    /// version.
    pub fn version(&self) -> Result<Version, Error> {
        let scratch = self.options.scratch.clone();
        let output = self.run(&scratch, &["version"], Reach::Local)?;
        if output.code != 0 {
            return Err(output.failed());
        }
        Version::parse(&output.text()).ok_or_else(|| output.unexpected("not a version"))
    }

    /// Checks that the git program is at least [`MIN_VERSION`].
    ///
    /// # Errors
    ///
    /// Returns [`Error::TooOld`] when it is older, and the errors of
    /// [`version`](Self::version).
    pub fn check_version(&self) -> Result<Version, Error> {
        let found = self.version()?;
        if found < MIN_VERSION {
            return Err(Error::TooOld {
                found,
                needed: MIN_VERSION,
            });
        }
        Ok(found)
    }

    /// Runs `git <args>` in `dir` and returns what it printed, whatever its
    /// exit code.
    pub(crate) fn run<S: AsRef<OsStr>>(
        &self,
        dir: &Path,
        args: &[S],
        reach: Reach,
    ) -> Result<Output, Error> {
        let options = &self.options;
        let command = describe(args);

        fs::create_dir_all(&options.scratch).map_err(|source| Error::Scratch {
            path: options.scratch.clone(),
            source,
        })?;
        let serial = self.serial.fetch_add(1, Ordering::Relaxed);
        let file = |stream: &str| {
            options
                .scratch
                .join(format!("git-{}-{serial}.{stream}", std::process::id()))
        };
        let (stdout_file, stderr_file) = (file("out"), file("err"));

        let mut full: Vec<OsString> = Vec::with_capacity(FIXED_SETTINGS.len() * 2 + args.len() + 4);
        let identity = &options.identity;
        for setting in FIXED_SETTINGS
            .iter()
            .map(|setting| (*setting).to_owned())
            .chain([
                format!("user.name={}", identity.name),
                format!("user.email={}", identity.email),
            ])
        {
            full.push("-c".into());
            full.push(setting.into());
        }
        full.extend(args.iter().map(|arg| arg.as_ref().to_owned()));

        let mut inherit: Vec<OsString> = vec!["PATH".into(), "XDG_CONFIG_HOME".into()];
        let mut set: Vec<(OsString, OsString)> = vec![
            // Never wait for a person to type a password.
            ("GIT_TERMINAL_PROMPT".into(), "0".into()),
            // Messages are matched and shown; keep them in one language.
            ("LC_ALL".into(), "C".into()),
            ("GIT_PAGER".into(), "cat".into()),
            ("GIT_EDITOR".into(), "true".into()),
            ("GIT_MERGE_AUTOEDIT".into(), "no".into()),
        ];
        match &options.home {
            Some(home) => set.push(("HOME".into(), home.clone().into_os_string())),
            None => inherit.push("HOME".into()),
        }
        inherit.extend(options.env_allow.iter().map(OsString::from));

        let spec = Spec {
            program: options.program.clone(),
            args: full,
            cwd: Some(dir.to_owned()),
            stdin: Stdin::Empty,
            env: Env { inherit, set },
            limits: Limits {
                timeout: match reach {
                    Reach::Local => options.local_timeout,
                    Reach::Network => options.network_timeout,
                },
                idle_timeout: None,
                max_output_bytes: None,
                term_grace: options.term_grace,
                drain_timeout: Duration::from_secs(5),
            },
            capture: Capture {
                stdout: stdout_file.clone(),
                stderr: stderr_file.clone(),
                max_bytes: MAX_OUTPUT,
            },
        };

        let outcome = treadmill_proc::run(&spec, &self.cancel);
        let read = |path: &Path| fs::read(path).unwrap_or_default();
        let (stdout, stderr) = (read(&stdout_file), read(&stderr_file));
        let _ = fs::remove_file(&stdout_file);
        let _ = fs::remove_file(&stderr_file);

        let outcome = outcome.map_err(|source| Error::Run {
            command: command.clone(),
            source,
        })?;
        let stderr = String::from_utf8_lossy(&stderr).into_owned();
        match outcome.end {
            End::Exited { code } => {
                if outcome.stdout.truncated || outcome.stdout.error.is_some() {
                    return Err(Error::Unexpected {
                        command,
                        what: "its output could not be kept in full".to_owned(),
                    });
                }
                Ok(Output {
                    code,
                    stdout,
                    stderr,
                    command,
                })
            }
            End::Cancelled => Err(Error::Cancelled { command }),
            End::TimedOut => Err(Error::TimedOut {
                command,
                after: spec.limits.timeout,
            }),
            other => Err(Error::Abnormal {
                command,
                end: other.name(),
                stderr: last_lines(&stderr, 20),
            }),
        }
    }

    /// Runs a command that must exit with code zero.
    pub(crate) fn run_ok<S: AsRef<OsStr>>(
        &self,
        dir: &Path,
        args: &[S],
        reach: Reach,
    ) -> Result<Output, Error> {
        let output = self.run(dir, args, reach)?;
        if output.code == 0 {
            Ok(output)
        } else {
            Err(output.failed())
        }
    }
}

/// `git fetch origin main`, for messages.
fn describe<S: AsRef<OsStr>>(args: &[S]) -> String {
    let mut text = String::from("git");
    for arg in args {
        text.push(' ');
        text.push_str(&arg.as_ref().to_string_lossy());
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_are_read_from_what_git_prints() {
        let version = |text| Version::parse(text);
        assert_eq!(
            version("git version 2.43.0\n"),
            Some(Version {
                major: 2,
                minor: 43,
                patch: 0
            })
        );
        assert_eq!(
            version("git version 2.39.5 (Apple Git-154)"),
            Some(Version {
                major: 2,
                minor: 39,
                patch: 5
            })
        );
        assert_eq!(
            version("git version 2.47.1.windows.2"),
            Some(Version {
                major: 2,
                minor: 47,
                patch: 1
            })
        );
        assert_eq!(
            version("git version 2.50.rc1"),
            Some(Version {
                major: 2,
                minor: 50,
                patch: 0
            })
        );
        assert_eq!(version("git 2.43.0"), None);
        assert_eq!(version(""), None);
        assert_eq!(version("git version two"), None);
    }

    #[test]
    fn versions_compare_by_number_not_by_text() {
        let version = |minor, patch| Version {
            major: 2,
            minor,
            patch,
        };
        assert!(version(9, 0) < version(34, 0));
        assert!(version(34, 1) > MIN_VERSION);
        assert!(version(33, 8) < MIN_VERSION);
        assert_eq!(MIN_VERSION.to_string(), "2.34.0");
    }

    #[test]
    fn only_branches_under_the_prefix_are_owned() {
        let git = Git::new(Options::new("/nonexistent"), Cancel::new());
        assert!(git.owns("treadmill/i000001-x"));
        assert!(!git.owns("treadmill/"));
        assert!(!git.owns("main"));
        assert!(!git.owns("other/treadmill/x"));

        let mut options = Options::new("/nonexistent");
        options.owned_prefix = String::new();
        let git = Git::new(options, Cancel::new());
        assert!(!git.owns("anything"));
    }

    #[test]
    fn long_error_output_is_cut_to_its_end() {
        let text: String = (1..=30).map(|line| format!("line {line}\n")).collect();
        let kept = last_lines(&text, 20);
        assert!(kept.starts_with("line 11\n"));
        assert!(kept.ends_with("line 30"));
        assert_eq!(last_lines("one\n", 20), "one");
        assert_eq!(last_lines("", 20), "");
    }
}
