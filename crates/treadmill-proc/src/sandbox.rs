//! Confinement: running a child where it sees less of the machine.
//!
//! A [`Sandbox`] turns the [`Spec`] of a program into the `Spec` of the same
//! program inside a confinement. Nothing else changes: the supervisor runs
//! the result like any other child, with the same limits and the same
//! capture.
//!
//! The one mechanism so far is bubblewrap (`bwrap`), which needs no
//! privilege where unprivileged user namespaces are allowed. The child gets
//!
//! - the whole file system read-only, with empty directories in place of
//!   the temporary directories, `/run`, and every directory named as hidden
//!   (the home directory and the engine's state, by the engine's choice);
//! - the directories it is given, writable or read-only;
//! - process ids of its own, so that it sees no process of the machine and
//!   nothing it starts outlives it, whatever session or group that moved
//!   itself to;
//! - no network but a loopback of its own, unless the network is left to it;
//! - no terminal: it is in a session of its own.
//!
//! What this does not do: bound memory, processor time or the number of
//! processes (that takes a cgroup), filter system calls, or hide what is
//! readable to every user of the machine outside the hidden directories.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use crate::supervise::Spec;

/// What a confined child may reach over the network.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Network {
    /// Nothing but a loopback interface of its own.
    #[default]
    Deny,
    /// Whatever the machine reaches.
    Host,
}

/// Directories replaced by empty ones in every confinement, before anything
/// the caller names: what is left lying there by other programs, and the
/// sockets of the machine's services.
pub const ALWAYS_EMPTY: [&str; 3] = ["/tmp", "/var/tmp", "/run"];

/// Where the name service's answers are on a machine that runs
/// `systemd-resolved`. `/etc/resolv.conf` is then a link into here, so a
/// child that is left the network needs it back.
const RESOLVER_DIRECTORY: &str = "/run/systemd/resolve";

/// A confinement by bubblewrap.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Bwrap {
    /// The program. Looked up in the child's `PATH` if it has no slash.
    pub program: OsString,
    /// See [`Network`].
    pub network: Network,
    /// Directories the child finds empty. One that does not exist is left
    /// out: there is nothing to hide.
    pub hidden: Vec<PathBuf>,
    /// Directories or files the child may read although they are below a
    /// hidden directory. One that does not exist is left out.
    pub read_only: Vec<PathBuf>,
    /// Directories or files the child may write. One that does not exist is
    /// left out.
    pub writable: Vec<PathBuf>,
}

impl Default for Bwrap {
    fn default() -> Self {
        Self {
            program: "bwrap".into(),
            network: Network::Deny,
            hidden: Vec::new(),
            read_only: Vec::new(),
            writable: Vec::new(),
        }
    }
}

/// How children are confined.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Sandbox {
    /// Not at all.
    #[default]
    None,
    /// By bubblewrap.
    Bwrap(Bwrap),
}

impl Sandbox {
    /// Whether children run as they are.
    #[must_use]
    pub const fn is_none(&self) -> bool {
        matches!(self, Self::None)
    }

    /// The `Spec` that runs `spec` confined. `workspace` names what this
    /// one child may write in addition to what the sandbox allows every
    /// child: its working tree, the directory it leaves its results in.
    /// Those have to exist.
    ///
    /// Paths are taken as they would be from the supervisor's working
    /// directory.
    #[must_use]
    pub fn wrap(&self, spec: Spec, workspace: &[&Path]) -> Spec {
        match self {
            Self::None => spec,
            Self::Bwrap(bwrap) => bwrap.wrap(spec, workspace),
        }
    }
}

fn absolute(path: &Path) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| path.to_owned())
}

impl Bwrap {
    fn wrap(&self, spec: Spec, workspace: &[&Path]) -> Spec {
        let mut args: Vec<OsString> = Vec::new();
        let mut flag = |name: &str| args.push(name.into());
        for name in [
            "--unshare-user",
            "--unshare-pid",
            "--unshare-ipc",
            "--unshare-uts",
            "--unshare-cgroup-try",
        ] {
            flag(name);
        }
        if self.network == Network::Deny {
            flag("--unshare-net");
        }
        // The child dies with the supervisor, cannot reach a terminal, and
        // holds no capability even where the engine was started as root.
        flag("--die-with-parent");
        flag("--new-session");
        flag("--cap-drop");
        flag("ALL");

        let mut mount = |kind: &str, paths: &[&Path]| {
            args.push(kind.into());
            for path in paths {
                args.push(path.as_os_str().to_owned());
            }
        };
        let root = Path::new("/");
        mount("--ro-bind", &[root, root]);
        mount("--dev", &[Path::new("/dev")]);
        mount("--proc", &[Path::new("/proc")]);

        // An empty directory can only be put where there is a directory:
        // the file system below it is read-only by now.
        let mut empty: Vec<PathBuf> = ALWAYS_EMPTY
            .iter()
            .map(PathBuf::from)
            .chain(self.hidden.iter().map(|path| absolute(path)))
            .filter(|path| path.is_dir())
            .collect();
        // Outer directories first, so that the order in which they were
        // named changes nothing.
        empty.sort_by_key(|path| path.components().count());
        empty.dedup();
        for path in &empty {
            mount("--tmpfs", &[path]);
        }
        if self.network == Network::Host {
            let resolver = Path::new(RESOLVER_DIRECTORY);
            mount("--ro-bind-try", &[resolver, resolver]);
        }

        // What is given back comes after what is hidden, and what may be
        // written after what may only be read.
        for path in &self.read_only {
            let path = absolute(path);
            mount("--ro-bind-try", &[&path, &path]);
        }
        for path in &self.writable {
            let path = absolute(path);
            mount("--bind-try", &[&path, &path]);
        }
        for path in workspace {
            let path = absolute(path);
            mount("--bind", &[&path, &path]);
        }
        if let Some(cwd) = &spec.cwd {
            mount("--chdir", &[&absolute(cwd)]);
        }

        args.push("--".into());
        args.push(spec.program);
        args.extend(spec.args);

        let mut env = spec.env;
        // The temporary directory the supervisor was told to use is not
        // there for the child.
        env.set.retain(|(name, _)| name != "TMPDIR");
        env.set.push(("TMPDIR".into(), "/tmp".into()));

        Spec {
            program: self.program.clone(),
            args,
            env,
            ..spec
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "test code")]

    use std::time::Duration;

    use super::*;
    use crate::supervise::{Capture, Env, Limits, Stdin};

    fn spec(cwd: &Path) -> Spec {
        Spec {
            program: "/bin/sh".into(),
            args: vec!["-c".into(), "make test".into()],
            cwd: Some(cwd.to_owned()),
            stdin: Stdin::Empty,
            env: Env {
                inherit: vec!["PATH".into(), "TMPDIR".into()],
                set: vec![
                    ("TMPDIR".into(), "/somewhere/else".into()),
                    ("NAME".into(), "value".into()),
                ],
            },
            limits: Limits {
                timeout: Duration::from_secs(5),
                idle_timeout: None,
                max_output_bytes: None,
                term_grace: Duration::from_secs(1),
                drain_timeout: Duration::from_secs(1),
            },
            capture: Capture {
                stdout: "out".into(),
                stderr: "err".into(),
                max_bytes: 100,
            },
        }
    }

    fn words(spec: &Spec) -> Vec<String> {
        spec.args
            .iter()
            .map(|word| word.to_string_lossy().into_owned())
            .collect()
    }

    /// Where `needle` starts in `words`.
    fn position(words: &[String], needle: &[&str]) -> Option<usize> {
        words
            .windows(needle.len())
            .position(|window| window.iter().map(String::as_str).eq(needle.iter().copied()))
    }

    #[test]
    fn without_a_sandbox_the_child_is_run_as_it_is() {
        let tree = tempfile::tempdir().unwrap();
        let before = spec(tree.path());
        assert_eq!(Sandbox::None.wrap(before.clone(), &[tree.path()]), before);
        assert!(Sandbox::None.is_none());
        assert!(!Sandbox::Bwrap(Bwrap::default()).is_none());
    }

    #[test]
    fn the_program_and_its_arguments_follow_the_confinement_unchanged() {
        let tree = tempfile::tempdir().unwrap();
        let before = spec(tree.path());
        let after = Sandbox::Bwrap(Bwrap::default()).wrap(before.clone(), &[tree.path()]);

        assert_eq!(after.program, "bwrap");
        let words = words(&after);
        let split = words.iter().position(|word| word == "--").unwrap();
        assert_eq!(&words[split + 1..], ["/bin/sh", "-c", "make test"]);
        // Nothing before the separator can be taken for the program.
        assert_eq!(words.iter().filter(|word| *word == "--").count(), 1);

        // Limits, capture, input and the working directory are the
        // supervisor's business and stay.
        assert_eq!(after.limits, before.limits);
        assert_eq!(after.capture, before.capture);
        assert_eq!(after.stdin, before.stdin);
        assert_eq!(after.cwd, before.cwd);
        let tree_path = tree.path().to_string_lossy().into_owned();
        assert!(position(&words[..split], &["--chdir", &tree_path]).is_some());
        assert!(position(&words[..split], &["--bind", &tree_path, &tree_path]).is_some());

        // The temporary directory is the one inside.
        assert_eq!(after.env.inherit, before.env.inherit);
        assert_eq!(
            after.env.set,
            [
                (OsString::from("NAME"), OsString::from("value")),
                (OsString::from("TMPDIR"), OsString::from("/tmp")),
            ]
        );
    }

    #[test]
    fn the_child_is_cut_off_in_every_way_that_was_not_left_open() {
        let tree = tempfile::tempdir().unwrap();
        let closed = words(&Sandbox::Bwrap(Bwrap::default()).wrap(spec(tree.path()), &[]));
        for flag in [
            "--unshare-user",
            "--unshare-pid",
            "--unshare-ipc",
            "--unshare-uts",
            "--unshare-net",
            "--die-with-parent",
            "--new-session",
        ] {
            assert!(closed.iter().any(|word| word == flag), "{flag} is missing");
        }
        assert!(position(&closed, &["--cap-drop", "ALL"]).is_some());
        assert!(position(&closed, &["--ro-bind", "/", "/"]).is_some());
        assert!(position(&closed, &["--ro-bind-try", RESOLVER_DIRECTORY]).is_none());

        let open = words(
            &Sandbox::Bwrap(Bwrap {
                network: Network::Host,
                ..Bwrap::default()
            })
            .wrap(spec(tree.path()), &[]),
        );
        assert!(!open.iter().any(|word| word == "--unshare-net"));
        // The name service's directory comes back after `/run` was emptied.
        let emptied = position(&open, &["--tmpfs", "/run"]).unwrap();
        let back = position(
            &open,
            &["--ro-bind-try", RESOLVER_DIRECTORY, RESOLVER_DIRECTORY],
        )
        .unwrap();
        assert!(emptied < back);
    }

    #[test]
    fn what_is_given_comes_after_what_is_hidden() {
        let home = tempfile::tempdir().unwrap();
        let state = home.path().join("state");
        let tree = state.join("tree");
        let tools = home.path().join("tools");
        let cache = home.path().join("cache");
        for directory in [&tree, &tools, &cache] {
            std::fs::create_dir_all(directory).unwrap();
        }
        let missing = home.path().join("missing");
        let text = |path: &Path| path.to_string_lossy().into_owned();

        let sandbox = Sandbox::Bwrap(Bwrap {
            // Inner before outer, and one that is not there.
            hidden: vec![state.clone(), home.path().to_owned(), missing.clone()],
            read_only: vec![tools.clone()],
            writable: vec![cache.clone()],
            ..Bwrap::default()
        });
        let words = words(&sandbox.wrap(spec(&tree), &[&tree]));
        let at = |needle: &[&str]| position(&words, needle);

        let root = at(&["--ro-bind", "/", "/"]).unwrap();
        let hide_home = at(&["--tmpfs", &text(home.path())]).unwrap();
        let hide_state = at(&["--tmpfs", &text(&state)]).unwrap();
        let read = at(&["--ro-bind-try", &text(&tools), &text(&tools)]).unwrap();
        let write = at(&["--bind-try", &text(&cache), &text(&cache)]).unwrap();
        let work = at(&["--bind", &text(&tree), &text(&tree)]).unwrap();

        assert!(root < hide_home, "the root is laid first");
        assert!(
            hide_home < hide_state,
            "outer directories are emptied first"
        );
        assert!(hide_state < read && read < write && write < work);
        // Nothing can be put where there is no directory.
        assert!(at(&["--tmpfs", &text(&missing)]).is_none());
        for always in ALWAYS_EMPTY {
            if Path::new(always).is_dir() {
                assert!(at(&["--tmpfs", always]).unwrap() < read);
            }
        }
    }

    #[test]
    fn relative_paths_are_made_whole() {
        let sandbox = Sandbox::Bwrap(Bwrap::default());
        let mut relative = spec(Path::new("tree"));
        relative.cwd = Some("tree".into());
        let words = words(&sandbox.wrap(relative, &[Path::new("tree")]));
        let here = std::env::current_dir().unwrap().join("tree");
        let here = here.to_string_lossy().into_owned();
        assert!(position(&words, &["--bind", &here, &here]).is_some());
        assert!(position(&words, &["--chdir", &here]).is_some());
    }
}
