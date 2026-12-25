//! Running the git command line under supervision.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::RwLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use treadmill_proc::{Cancel, Capture, End, Env, Limits, Spec, Stdin};

use crate::error::Error;
use crate::link::Place;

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
    /// What git presents when a remote asks who is there. `None` leaves
    /// that to the git configuration of the machine.
    pub credential: Option<Credential>,
}

/// A user name and a password for the remotes at one address.
///
/// git gets them from a credential helper that this crate sets up for the
/// commands that talk to a remote, and for those only. The helper answers
/// for `url` and for nothing else, so a remote at another host, a
/// submodule's for example, is never offered them. The password travels in
/// the environment of the git process, not in its argument list, and the
/// helpers configured on the machine are not asked for this address, so
/// none of them stores it either.
#[derive(Clone, PartialEq, Eq)]
pub struct Credential {
    url: String,
    username: String,
    password: String,
}

impl Credential {
    /// A credential for the remotes at `url`, which is a scheme and a host
    /// and may have a port: `https://github.com`.
    ///
    /// Returns `None` when `url` is not of that form, or when one of the
    /// three has a character in it that cannot be handed to git: a space or
    /// a control character, or an `=` in the address.
    #[must_use]
    pub fn new(url: &str, username: &str, password: &str) -> Option<Self> {
        let plain = |text: &str| {
            !text.is_empty()
                && !text
                    .chars()
                    .any(|character| character.is_control() || character.is_whitespace())
        };
        let host = url
            .strip_prefix("https://")
            .or_else(|| url.strip_prefix("http://"))?;
        if !plain(host)
            || host.contains(['/', '=', '@', '?', '#', '\\', '"', '\''])
            || !plain(username)
            || !plain(password)
        {
            return None;
        }
        Some(Self {
            url: url.to_owned(),
            username: username.to_owned(),
            password: password.to_owned(),
        })
    }

    /// The scheme and the host of a remote's address, which is what a
    /// credential is for: `https://github.com` for
    /// `https://github.com/owner/name.git`. `None` when the address is not
    /// an `https` one, or carries a user name of its own.
    #[must_use]
    pub fn origin_of(remote: &str) -> Option<String> {
        let rest = remote.trim().strip_prefix("https://")?;
        let host = rest.split(['/', '?', '#']).next()?;
        if host.is_empty() || host.contains('@') {
            return None;
        }
        Some(format!("https://{host}"))
    }
}

impl std::fmt::Debug for Credential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Credential")
            .field("url", &self.url)
            .field("username", &self.username)
            .field("password", &"<hidden>")
            .finish()
    }
}

/// The variables the credential helper reads. They exist in the
/// environment of a git command that talks to a remote, and nowhere else.
const USERNAME_VARIABLE: &str = "TREADMILL_GIT_USERNAME";
const PASSWORD_VARIABLE: &str = "TREADMILL_GIT_PASSWORD";

/// The credential helper: a shell function that answers `get` with the
/// two variables and does nothing for `store` and `erase`.
const CREDENTIAL_HELPER: &str = "!f() { test \"$1\" = get && printf 'username=%s\\npassword=%s\\n' \
                                 \"$TREADMILL_GIT_USERNAME\" \"$TREADMILL_GIT_PASSWORD\"; }; f";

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
            credential: None,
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
    pub(crate) places: RwLock<Vec<Place>>,
}

/// Settings given to every command. They are passed on the command line, so
/// they win over whatever the repository's own configuration says.
///
/// Without a sandbox, the repository's configuration file and hook directory
/// are writable by the agent. A hook or a helper program named there would
/// run inside the engine's git, with the engine's environment. With one, the
/// repository is out of reach, and [`Git::own_trees`] keeps the engine's git
/// from being led to another.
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
    // No command goes on into a repository inside the working tree, whatever
    // the settings of the machine's user say: git run in there would go by
    // that repository's configuration, which an agent can have written.
    "submodule.recurse=false",
    "fetch.recurseSubmodules=false",
    "push.recurseSubmodules=no",
    "diff.ignoreSubmodules=dirty",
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
            places: RwLock::new(Vec::new()),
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
        self.run_fed(dir, args, reach, Stdin::Empty)
    }

    /// [`run`](Self::run) for a command that reads its standard input.
    pub(crate) fn run_fed<S: AsRef<OsStr>>(
        &self,
        dir: &Path,
        args: &[S],
        reach: Reach,
        stdin: Stdin,
    ) -> Result<Output, Error> {
        let options = &self.options;
        let command = describe(args);
        let linked = self.linked(dir)?;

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
        let credential = options
            .credential
            .as_ref()
            .filter(|_| reach == Reach::Network);
        if let Some(credential) = credential {
            // An empty value first: it empties the list of helpers that the
            // machine's configuration has for this address.
            for helper in ["", CREDENTIAL_HELPER] {
                full.push("-c".into());
                full.push(format!("credential.{}.helper={helper}", credential.url).into());
            }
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
        if let Some(linked) = linked {
            // Not looked up through the working tree, which others write in.
            set.push(("GIT_DIR".into(), linked.git_dir.into()));
            set.push(("GIT_WORK_TREE".into(), linked.tree.into()));
        }
        inherit.extend(options.env_allow.iter().map(OsString::from));
        if let Some(credential) = credential {
            set.push((USERNAME_VARIABLE.into(), credential.username.clone().into()));
            set.push((PASSWORD_VARIABLE.into(), credential.password.clone().into()));
        }

        let spec = Spec {
            program: options.program.clone(),
            args: full,
            cwd: Some(dir.to_owned()),
            stdin,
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
            confinement: None,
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
    #![allow(clippy::unwrap_used, reason = "test code")]

    use std::io::{Read as _, Write as _};
    use std::net::TcpListener;
    use std::thread;

    use super::*;

    /// A server that asks who is there, once, and then says that there is
    /// no such repository. Joining it gives the requests it got.
    fn asking_server() -> (String, thread::JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let handle = thread::spawn(move || {
            let mut requests = Vec::new();
            for answer in [
                "HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"test\"\r\n\
                 Content-Length: 0\r\nConnection: close\r\n\r\n",
                "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            ] {
                let (mut stream, _) = listener.accept().unwrap();
                let mut bytes = Vec::new();
                let mut buffer = [0_u8; 4096];
                while !bytes.windows(4).any(|window| window == b"\r\n\r\n") {
                    let count = stream.read(&mut buffer).unwrap();
                    if count == 0 {
                        break;
                    }
                    bytes.extend_from_slice(&buffer[..count]);
                }
                requests.push(String::from_utf8_lossy(&bytes).into_owned());
                stream.write_all(answer.as_bytes()).unwrap();
            }
            requests
        });
        (origin, handle)
    }

    #[test]
    fn a_remote_that_asks_is_given_the_credential() {
        let dir = tempfile::tempdir().unwrap();
        let (origin, server) = asking_server();
        // Put together here, so that this file has nothing in it that
        // looks like a credential.
        let password = ["pass", "word", "0123456789"].join("-");
        let mut options = Options::new(dir.path().join("scratch"));
        options.home = Some(dir.path().to_owned());
        options.credential = Credential::new(&origin, "x-access-token", &password);
        assert!(options.credential.is_some());
        let git = Git::new(options, Cancel::new());

        let url = format!("{origin}/acme/widgets.git");
        let output = git
            .run(dir.path(), &["ls-remote", url.as_str()], Reach::Network)
            .unwrap();
        assert_ne!(output.code, 0, "the server has no repository to list");

        let requests = server.join().unwrap();
        assert!(!requests[0].to_ascii_lowercase().contains("authorization:"));
        // "x-access-token:pass-word-0123456789" in base64.
        let expected = "Authorization: Basic eC1hY2Nlc3MtdG9rZW46cGFzcy13b3JkLTAxMjM0NTY3ODk=";
        assert!(requests[1].contains(expected), "{}", requests[1]);
        // The password is in no message and no description of the command.
        assert!(!output.stderr.contains(&password), "{}", output.stderr);
        assert!(!output.command.contains(&password));
        assert!(!format!("{git:?}").contains(&password));
    }

    #[test]
    fn a_command_that_stays_on_the_machine_does_not_see_the_credential() {
        let dir = tempfile::tempdir().unwrap();
        let password = ["pass", "word", "0123456789"].join("-");
        let mut options = Options::new(dir.path().join("scratch"));
        options.home = Some(dir.path().to_owned());
        options.credential = Credential::new("https://forge.example", "user", &password);
        let git = Git::new(options, Cancel::new());
        // An alias that is a shell command shows what git was started with.
        let show = "!env; git config --get-regexp '^credential\\.' || true";
        let local = git
            .run(
                dir.path(),
                &["-c", &format!("alias.seen={show}"), "seen"],
                Reach::Local,
            )
            .unwrap();
        assert_eq!(local.code, 0, "{}", local.stderr);
        assert!(!local.text().contains("TREADMILL_GIT_"));
        assert!(!local.text().contains("credential."));

        let network = git
            .run(
                dir.path(),
                &["-c", &format!("alias.seen={show}"), "seen"],
                Reach::Network,
            )
            .unwrap();
        let shown = network.text();
        assert!(shown.contains(&format!("TREADMILL_GIT_PASSWORD={password}")));
        assert!(shown.contains("credential.https://forge.example.helper"));
    }

    #[test]
    fn a_credential_is_for_one_address_and_made_of_plain_text() {
        assert!(Credential::new("https://github.com", "x-access-token", "t0ken").is_some());
        assert!(Credential::new("https://ghe.example:8443", "u", "p").is_some());
        for (url, username, password) in [
            ("github.com", "u", "p"),
            ("ssh://github.com", "u", "p"),
            ("https://", "u", "p"),
            ("https://github.com/owner", "u", "p"),
            ("https://user@github.com", "u", "p"),
            ("https://github.com=x", "u", "p"),
            ("https://git hub.com", "u", "p"),
            ("https://github.com", "", "p"),
            ("https://github.com", "u", ""),
            ("https://github.com", "u", "p\nusername=other"),
            ("https://github.com", "u v", "p"),
        ] {
            assert!(Credential::new(url, username, password).is_none(), "{url}");
        }
        let printed = format!("{:?}", Credential::new("https://github.com", "u", "t0ken"));
        assert!(!printed.contains("t0ken"), "{printed}");
    }

    #[test]
    fn the_address_a_credential_is_for_is_read_from_a_remote() {
        let cases = [
            (
                "https://github.com/acme/widgets.git",
                Some("https://github.com"),
            ),
            (
                "https://ghe.example:8443/acme/widgets",
                Some("https://ghe.example:8443"),
            ),
            ("https://user@github.com/acme/widgets.git", None),
            ("http://github.com/acme/widgets.git", None),
            ("git@github.com:acme/widgets.git", None),
            ("ssh://git@github.com/acme/widgets.git", None),
            ("/srv/git/widgets.git", None),
            ("https:///x", None),
        ];
        for (remote, expected) in cases {
            assert_eq!(
                Credential::origin_of(remote).as_deref(),
                expected,
                "{remote}"
            );
        }
    }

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
