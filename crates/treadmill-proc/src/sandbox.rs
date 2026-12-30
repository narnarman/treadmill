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
//!   (by the engine's choice: the home directory, the engine's state, and
//!   [`places_of_others`], which is what does not belong to the system);
//! - the directories it is given, writable or read-only;
//! - process ids of its own, so that it sees no process of the machine and
//!   nothing it starts outlives it, whatever session or group that moved
//!   itself to;
//! - no network but a loopback of its own, unless the network is left to
//!   it, or a list of hosts is, which it reaches through a proxy
//!   ([`crate::net`]);
//! - no terminal: it is in a session of its own.
//!
//! A confinement can also carry [`Bounds`]: most memory, processor time and
//! number of tasks for the child and everything it starts together. Those
//! are kept by a control group that the service manager of the user makes
//! for the one run (`systemd-run --user --scope`), with the confinement
//! inside it.
//!
//! What this does not do: filter system calls, or hide what the user can
//! read in the directories of the system itself, `/etc` and `/opt` among
//! them.

use std::collections::HashSet;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::{fs, io};

use crate::supervise::Spec;

/// What a confined child may reach over the network.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub enum Network {
    /// Nothing but a loopback interface of its own.
    #[default]
    Deny,
    /// Whatever the machine reaches.
    Host,
    /// The hosts on a list, through a proxy; see [`crate::net`].
    Allow(Allow),
}

/// The hosts a confined child may reach, and the program that lets it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Allow {
    /// A program that does [`crate::net::outside`] when its first words
    /// are [`HELPER_OUTSIDE`] and [`crate::net::inside`] when they are
    /// [`HELPER_INSIDE`]: the engine's own. An absolute path.
    pub helper: PathBuf,
    /// The rules; see [`crate::net::Rule::parse`].
    pub hosts: Vec<String>,
}

/// The first words of the helper outside the confinement. After them: the
/// rules, one after each `--allow`, then `--` and the command.
pub const HELPER_OUTSIDE: [&str; 2] = ["sandbox-net", "outside"];
/// The first words of the helper inside the confinement. After them: `--`
/// and the command.
pub const HELPER_INSIDE: [&str; 2] = ["sandbox-net", "inside"];

/// Directories replaced by empty ones in every confinement, before anything
/// the caller names: what is left lying there by other programs, and the
/// sockets of the machine's services.
pub const ALWAYS_EMPTY: [&str; 3] = ["/tmp", "/var/tmp", "/run"];

/// Directories of the root that hold the system: programs, libraries,
/// their settings, and what the kernel shows. Names that begin with `lib`
/// belong here as well.
const SYSTEM: [&str; 14] = [
    "bin", "dev", "etc", "gnu", "nix", "opt", "proc", "run", "sbin", "snap", "sys", "tmp", "usr",
    "var",
];
/// Directories of `/var` that programs of the system read. The others hold
/// mail, logs, backups, web sites and, on some systems, the homes.
const SYSTEM_VAR: [&str; 7] = ["cache", "db", "empty", "lib", "lock", "run", "tmp"];
/// Directories in those of the system that hold what services were trusted
/// with: the environment files of the engine's own units, and its state.
const OF_SERVICES: [&str; 2] = ["/etc/treadmill", "/var/lib/treadmill"];

/// The directories of this machine that do not belong to the system: the
/// homes of all users, mounted disks, the data of services. What a program
/// needs in order to run is not there, on a machine that keeps to the usual
/// layout, and what a program that turned against its user looks for is.
///
/// Every directory of the root counts unless it is one of the system's, so
/// that a place nobody thought of is on the list and not off it. A
/// symbolic link in the root is left alone: what it leads to is somewhere
/// itself.
#[must_use]
pub fn places_of_others() -> Vec<PathBuf> {
    let mut places = not_of_the_system(Path::new("/"), |name| {
        SYSTEM.contains(&name) || name.starts_with("lib")
    });
    places.extend(not_of_the_system(Path::new("/var"), |name| {
        SYSTEM_VAR.contains(&name)
    }));
    places.extend(OF_SERVICES.map(PathBuf::from));
    places
}

/// The directories in `parent` whose name `known` does not know, in the
/// order of their names. The kind of an entry is read from the directory:
/// asking a mounted disk that does not answer would wait for it.
fn not_of_the_system(parent: &Path, known: impl Fn(&str) -> bool) -> Vec<PathBuf> {
    let entries = fs::read_dir(parent).into_iter().flatten();
    let mut found: Vec<PathBuf> = entries
        .filter_map(io::Result::ok)
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .filter(|entry| !entry.file_name().to_str().is_some_and(&known))
        .map(|entry| entry.path())
        .collect();
    found.sort();
    found
}

/// Where the name service's answers are on a machine that runs
/// `systemd-resolved`. `/etc/resolv.conf` is then a link into here, so a
/// child that is left the network needs it back.
const RESOLVER_DIRECTORY: &str = "/run/systemd/resolve";

/// What the service manager is told about the session of the user. The
/// program that asks for a control group needs them; the confined child
/// does not get them, and could not reach what they name.
const SESSION_VARIABLES: [&str; 2] = ["XDG_RUNTIME_DIR", "DBUS_SESSION_BUS_ADDRESS"];

/// The files of a control group that say what it is held to.
pub const KEPT_FILES: [&str; 5] = [
    "memory.max",
    "memory.swap.max",
    "memory.oom.group",
    "pids.max",
    "cpu.max",
];

/// Says what is in each of [`KEPT_FILES`] for the group the shell is in.
const PROBE: &str = "dir=/sys/fs/cgroup$(sed -n 's/^0:://p' /proc/self/cgroup)\n\
for file in memory.max memory.swap.max memory.oom.group pids.max cpu.max; do\n\
  printf '%s ' \"$file\"\n\
  cat \"$dir/$file\" 2>/dev/null || echo missing\n\
done\n";

/// Runs the words after the first with a descriptor to the file that the
/// first one names. A shell does it because opening a file for a child, and
/// for no other child that is started meanwhile, is what it is made for.
const TELL: &str = "exec 9>\"$0\" && exec \"$@\"";
/// The descriptor of [`TELL`].
const TELL_DESCRIPTOR: &str = "9";

/// More than the largest page of memory the kernel rounds a bound to.
const MOST_PAGE: u64 = 1 << 16;

/// What a confined child and everything it starts may use together.
///
/// Kept by a control group of the run's own, which takes the service
/// manager of the user (`systemd --user`) and the second version of
/// control groups. With no bound given, no group is asked for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Bounds {
    /// The program that asks for the group. Looked up in the child's
    /// `PATH` if it has no slash.
    pub program: OsString,
    /// Most bytes of memory. Past it the kernel ends everything in
    /// the group; nothing is moved to swap instead.
    pub memory_max: Option<u64>,
    /// Most processor time, in hundredths of one processor: 250 is two
    /// and a half.
    pub cpu_percent: Option<u32>,
    /// Most processes and threads at a time.
    pub tasks_max: Option<u64>,
}

impl Default for Bounds {
    fn default() -> Self {
        Self {
            program: "systemd-run".into(),
            memory_max: None,
            cpu_percent: None,
            tasks_max: None,
        }
    }
}

impl Bounds {
    /// Whether nothing is bounded.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.memory_max.is_none() && self.cpu_percent.is_none() && self.tasks_max.is_none()
    }

    /// The `Spec` that, run in the place of `spec`, says on its standard
    /// output what the kernel holds a control group with these bounds to:
    /// a line for each of [`KEPT_FILES`], the name of the file and what is
    /// in it, or `missing`. [`Bounds::kept`] reads it.
    ///
    /// Asking for a group is not having its bounds: a service manager that
    /// was not handed a controller starts the group all the same and
    /// leaves the bound of that controller out.
    #[must_use]
    pub fn probe(&self, spec: Spec) -> Spec {
        self.wrap(Spec {
            program: "/bin/sh".into(),
            args: vec!["-c".into(), PROBE.into()],
            ..spec
        })
    }

    /// Whether what a [`Bounds::probe`] said is these bounds.
    ///
    /// # Errors
    ///
    /// Returns the first bound that is not kept, in words.
    pub fn kept(&self, said: &str) -> Result<(), String> {
        let held = |file: &str| -> Option<&str> {
            said.lines()
                .find_map(|line| line.strip_prefix(file)?.strip_prefix(' '))
                .map(str::trim)
                .filter(|value| *value != "missing")
        };
        let not_kept = |what: &str, file: &str, controller: &str| {
            let found = held(file).map_or_else(
                || format!("the group has no {file}"),
                |value| format!("{file} of the group is {value:?}"),
            );
            format!(
                "the bound on {what} is not kept: {found}. The service manager of this user \
                 has to be handed the {controller} controller (`Delegate=` of user@.service)"
            )
        };
        if let Some(bytes) = self.memory_max {
            // The kernel rounds down to whole pages.
            let kept = held("memory.max")
                .and_then(|value| value.parse::<u64>().ok())
                .is_some_and(|value| value <= bytes && bytes - value < MOST_PAGE);
            if !kept {
                return Err(not_kept("memory", "memory.max", "memory"));
            }
            // Where the kernel does not account for swap there is no such
            // file, and nothing to keep.
            if held("memory.swap.max").is_some_and(|value| value != "0") {
                return Err(not_kept("memory", "memory.swap.max", "memory"));
            }
            if held("memory.oom.group") != Some("1") {
                return Err(
                    "the bound on memory is not kept: memory.oom.group of the group is not 1, \
                     so a command could lose one process to the bound and still end well"
                        .to_owned(),
                );
            }
        }
        if let Some(tasks) = self.tasks_max
            && held("pids.max").and_then(|value| value.parse::<u64>().ok()) != Some(tasks)
        {
            return Err(not_kept("tasks", "pids.max", "pids"));
        }
        if let Some(percent) = self.cpu_percent {
            // Microseconds of processor time in each period of so many.
            let kept = held("cpu.max")
                .and_then(|value| {
                    let (quota, period) = value.split_once(' ')?;
                    Some((quota.parse::<u64>().ok()?, period.parse::<u64>().ok()?))
                })
                .is_some_and(|(quota, period)| {
                    let asked = u64::from(percent) * period;
                    period > 0 && (quota * 100).abs_diff(asked) * 100 <= asked
                });
            if !kept {
                return Err(not_kept("processor time", "cpu.max", "cpu"));
            }
        }
        Ok(())
    }

    /// The `Spec` that runs `spec` in a control group with these bounds.
    fn wrap(&self, spec: Spec) -> Spec {
        if self.is_empty() {
            return spec;
        }
        let mut args: Vec<OsString> = ["--user", "--scope", "--quiet", "--collect"]
            .into_iter()
            .map(OsString::from)
            .collect();
        let mut property = |text: String| {
            args.push("--property".into());
            args.push(text.into());
        };
        if let Some(bytes) = self.memory_max {
            property(format!("MemoryMax={bytes}"));
            property("MemorySwapMax=0".to_owned());
            // The kernel ends everything in the group at once. Without this
            // it ends one process, and whether the rest is stopped before
            // it can say that all went well is a race.
            property("OOMPolicy=kill".to_owned());
        }
        if let Some(percent) = self.cpu_percent {
            property(format!("CPUQuota={percent}%"));
        }
        if let Some(tasks) = self.tasks_max {
            property(format!("TasksMax={tasks}"));
        }
        args.push("--".into());
        args.push(spec.program);
        args.extend(spec.args);

        let mut env = spec.env;
        for name in SESSION_VARIABLES {
            if !env.inherit.iter().any(|known| known == name) {
                env.inherit.push(name.into());
            }
        }
        Spec {
            program: self.program.clone(),
            args,
            env,
            ..spec
        }
    }
}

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
    /// See [`Bounds`].
    pub bounds: Bounds,
}

impl Default for Bwrap {
    fn default() -> Self {
        Self {
            program: "bwrap".into(),
            network: Network::Deny,
            hidden: Vec::new(),
            read_only: Vec::new(),
            writable: Vec::new(),
            bounds: Bounds::default(),
        }
    }
}

/// How children are confined.
#[allow(
    clippy::large_enum_variant,
    reason = "there is one of these for a run, not a collection of them"
)]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Sandbox {
    /// Not at all.
    #[default]
    None,
    /// By bubblewrap.
    Bwrap(Bwrap),
}

impl Sandbox {
    /// What a confined child may use, where anything is bounded.
    #[must_use]
    pub fn bounds(&self) -> Option<&Bounds> {
        match self {
            Self::Bwrap(bwrap) if !bwrap.bounds.is_empty() => Some(&bwrap.bounds),
            Self::None | Self::Bwrap(_) => None,
        }
    }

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
        self.wrap_with(spec, workspace, &[])
    }

    /// As [`Sandbox::wrap`], and the one child may also read `readable`:
    /// files the supervisor made for it in a place it does not see
    /// otherwise. Those have to exist.
    #[must_use]
    pub fn wrap_with(&self, spec: Spec, workspace: &[&Path], readable: &[&Path]) -> Spec {
        match self {
            Self::None => spec,
            Self::Bwrap(bwrap) => bwrap.wrap(spec, workspace, readable),
        }
    }

    /// This confinement with more left open: another answer about the
    /// network when `network` is one, and further paths to read and to
    /// write. No confinement stays none.
    #[must_use]
    pub fn opened(
        &self,
        network: Option<Network>,
        read_only: &[PathBuf],
        writable: &[PathBuf],
    ) -> Self {
        match self {
            Self::None => Self::None,
            Self::Bwrap(bwrap) => {
                let mut bwrap = bwrap.clone();
                if let Some(network) = network {
                    bwrap.network = network;
                }
                bwrap.read_only.extend_from_slice(read_only);
                bwrap.writable.extend_from_slice(writable);
                Self::Bwrap(bwrap)
            }
        }
    }
}

fn absolute(path: &Path) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| path.to_owned())
}

impl Bwrap {
    /// The directories the child finds empty, outer ones first.
    fn emptied(&self) -> Vec<PathBuf> {
        // An empty directory can only be put where there is a directory:
        // the file system below it is read-only by then.
        let mut empty: Vec<PathBuf> = ALWAYS_EMPTY
            .iter()
            .map(PathBuf::from)
            .chain(self.hidden.iter().map(|path| absolute(path)))
            .filter(|path| path.is_dir())
            .collect();
        // Outer directories first, so that the order in which they were
        // named changes nothing.
        empty.sort_by_key(|path| path.components().count());
        let mut seen = HashSet::new();
        empty.retain(|path| seen.insert(path.clone()));
        empty
    }

    /// Whether every child looks for `path` in vain: it is in a directory
    /// that is emptied, and is not in one that is given back. A path that
    /// leads through a symbolic link counts by where it leads as well.
    #[must_use]
    pub fn hides(&self, path: &Path) -> bool {
        let empty = self.emptied();
        let given: Vec<PathBuf> = self
            .read_only
            .iter()
            .chain(&self.writable)
            .cloned()
            .collect();
        let within = |path: &Path, places: &[PathBuf]| {
            places.iter().any(|place| {
                path.starts_with(absolute(place))
                    || fs::canonicalize(place).is_ok_and(|place| path.starts_with(place))
            })
        };
        let path = absolute(path);
        let real = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
        [path, real]
            .iter()
            .any(|path| within(path, &empty) && !within(path, &given))
    }

    fn wrap(&self, spec: Spec, workspace: &[&Path], readable: &[&Path]) -> Spec {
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
        // A child with a list has no network either: what it reaches, it
        // reaches through the socket it is shown below.
        if self.network != Network::Host {
            flag("--unshare-net");
        }
        // The child dies with the supervisor, cannot reach a terminal, and
        // holds no capability even where the engine was started as root.
        flag("--die-with-parent");
        flag("--new-session");
        flag("--cap-drop");
        flag("ALL");
        if !self.bounds.is_empty() {
            for name in SESSION_VARIABLES {
                flag("--unsetenv");
                flag(name);
            }
        }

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

        for path in self.emptied() {
            mount("--tmpfs", &[&path]);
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
        for path in readable {
            let path = absolute(path);
            mount("--ro-bind", &[&path, &path]);
        }
        for path in workspace {
            let path = absolute(path);
            mount("--bind", &[&path, &path]);
            // The file through which git finds the repository of a linked
            // working tree. Git outside the confinement goes by it, so the
            // child must not point it elsewhere. A repository of its own, a
            // directory, stays writable.
            let link = path.join(".git");
            if link.symlink_metadata().is_ok_and(|meta| meta.is_file()) {
                mount("--ro-bind", &[&link, &link]);
            }
        }
        if let Network::Allow(allow) = &self.network {
            // The socket of the proxy, wherever the helper will have made
            // it, and the helper itself, which may be installed in a
            // directory the child does not see.
            mount(
                "--ro-bind",
                &[
                    Path::new(crate::net::SOCKET_PLACEHOLDER),
                    Path::new(crate::net::SOCKET_INSIDE),
                ],
            );
            mount("--ro-bind", &[&allow.helper, &allow.helper]);
        }
        if let Some(cwd) = &spec.cwd {
            mount("--chdir", &[&absolute(cwd)]);
        }

        args.push("--".into());
        if let Network::Allow(allow) = &self.network {
            args.push(allow.helper.clone().into());
            args.extend(HELPER_INSIDE.map(OsString::from));
            args.push("--".into());
        }
        args.push(spec.program);
        args.extend(spec.args);

        let mut env = spec.env;
        if matches!(self.network, Network::Allow(_)) {
            let set = crate::net::proxy_environment();
            env.set
                .retain(|(name, _)| !set.iter().any(|(known, _)| known == name));
            env.set.extend(set);
        }
        // The temporary directory the supervisor was told to use is not
        // there for the child.
        env.set.retain(|(name, _)| name != "TMPDIR");
        env.set.push(("TMPDIR".into(), "/tmp".into()));

        // The confinement leaves word of its first process, for the
        // supervisor to see it gone; see `Spec::confinement`. The child
        // sees neither the descriptor nor, below the hidden directories,
        // the file.
        let mut word = spec.capture.stdout.clone().into_os_string();
        word.push(".confinement");
        let word = absolute(Path::new(&word));
        let mut told: Vec<OsString> = vec![
            "-c".into(),
            TELL.into(),
            word.clone().into(),
            self.program.clone(),
            "--info-fd".into(),
            TELL_DESCRIPTOR.into(),
        ];
        told.extend(args);
        let (shell, args) = (OsString::from("/bin/sh"), told);

        // With a list, the helper starts the proxy and then the
        // confinement.
        let (program, args) = match &self.network {
            Network::Allow(allow) => {
                let mut outer: Vec<OsString> = HELPER_OUTSIDE.map(OsString::from).into();
                for host in &allow.hosts {
                    outer.push("--allow".into());
                    outer.push(host.into());
                }
                outer.push("--".into());
                outer.push(shell);
                outer.extend(args);
                (allow.helper.clone().into_os_string(), outer)
            }
            Network::Deny | Network::Host => (shell, args),
        };
        self.bounds.wrap(Spec {
            program,
            args,
            env,
            confinement: Some(word),
            ..spec
        })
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
            confinement: None,
        }
    }

    fn words(spec: &Spec) -> Vec<String> {
        spec.args
            .iter()
            .map(|word| word.to_string_lossy().into_owned())
            .collect()
    }

    /// Whether the command `words` is a shell that hands bubblewrap a file
    /// to say its first process in, and turns into bubblewrap.
    fn starts_bubblewrap(words: &[String], capture: &Capture) -> bool {
        let mut word = absolute(&capture.stdout).to_string_lossy().into_owned();
        word.push_str(".confinement");
        words[..7] == ["/bin/sh", "-c", TELL, &word, "bwrap", "--info-fd", "9"]
    }

    /// The program and its arguments.
    fn command(spec: &Spec) -> Vec<String> {
        let mut all = vec![spec.program.to_string_lossy().into_owned()];
        all.extend(words(spec));
        all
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

        assert!(starts_bubblewrap(&command(&after), &before.capture));
        assert_eq!(
            after.confinement.as_deref().and_then(Path::file_name),
            Some("out.confinement".as_ref())
        );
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
            fs::create_dir_all(directory).unwrap();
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
    fn a_place_that_nobody_knows_is_not_the_systems() {
        let root = tempfile::tempdir().unwrap();
        for name in ["usr", "lib64", "home", "data of somebody", "Usr"] {
            fs::create_dir(root.path().join(name)).unwrap();
        }
        fs::write(root.path().join("a-file"), "").unwrap();
        std::os::unix::fs::symlink("home", root.path().join("a-link")).unwrap();
        let names: Vec<_> = not_of_the_system(root.path(), |name| {
            SYSTEM.contains(&name) || name.starts_with("lib")
        })
        .iter()
        .map(|path| path.strip_prefix(root.path()).unwrap().to_owned())
        .collect();
        assert_eq!(
            names,
            ["Usr", "data of somebody", "home"].map(PathBuf::from)
        );
        assert!(not_of_the_system(&root.path().join("nowhere"), |_| false).is_empty());

        // Of this machine: what a program needs is not among them.
        let here = places_of_others();
        for system in ["/usr", "/etc", "/proc", "/dev", "/var", "/var/lib"] {
            assert!(!here.contains(&PathBuf::from(system)), "{system}");
        }
        for other in ["/home", "/root", "/srv", "/mnt"] {
            let is_there = fs::symlink_metadata(other).is_ok_and(|meta| meta.is_dir());
            assert_eq!(here.contains(&PathBuf::from(other)), is_there, "{other}");
        }
    }

    #[test]
    fn a_path_is_hidden_unless_it_is_given_back() {
        let root = tempfile::tempdir().unwrap();
        let at = |name: &str| fs::canonicalize(root.path()).unwrap().join(name);
        for name in ["home/tools/bin", "home/cache", "home/other", "open"] {
            fs::create_dir_all(at(name)).unwrap();
        }
        std::os::unix::fs::symlink(at("home/other"), at("open/link")).unwrap();
        std::os::unix::fs::symlink(at("home"), at("front")).unwrap();
        // Not a place below `/tmp`, which is always emptied, but its name.
        let bwrap = Bwrap {
            hidden: vec![at("home")],
            read_only: vec![at("front/tools")],
            writable: vec![at("home/cache")],
            ..Bwrap::default()
        };
        assert!(bwrap.hides(&at("home/other")));
        assert!(bwrap.hides(&at("home/not-there")));
        assert!(!bwrap.hides(&at("home/tools/bin")));
        assert!(!bwrap.hides(&at("home/cache")));
        // Where a link leads is what counts.
        assert!(bwrap.hides(&at("open/link")));
        assert!(!bwrap.hides(Path::new("/usr/bin")));
        assert!(bwrap.hides(Path::new("/tmp/anything")));
    }

    #[test]
    fn what_one_child_may_read_is_given_after_the_hiding_and_stays_read_only() {
        let home = tempfile::tempdir().unwrap();
        let tree = home.path().join("tree");
        let prompt = home.path().join("prompt.md");
        fs::create_dir_all(&tree).unwrap();
        fs::write(&prompt, "do it").unwrap();
        let text = |path: &Path| path.to_string_lossy().into_owned();
        let sandbox = Sandbox::Bwrap(Bwrap {
            hidden: vec![home.path().to_owned()],
            ..Bwrap::default()
        });
        let words = words(&sandbox.wrap_with(spec(&tree), &[&tree], &[&prompt]));
        let hide = position(&words, &["--tmpfs", &text(home.path())]).unwrap();
        let read = position(&words, &["--ro-bind", &text(&prompt), &text(&prompt)]).unwrap();
        assert!(hide < read);
        assert!(position(&words, &["--bind", &text(&prompt)]).is_none());

        // Without a confinement there is nothing to give.
        let plain = spec(&tree);
        assert_eq!(
            Sandbox::None.wrap_with(plain.clone(), &[&tree], &[&prompt]),
            plain
        );
    }

    #[test]
    fn a_confinement_can_be_opened_further_for_one_kind_of_child() {
        let base = Sandbox::Bwrap(Bwrap {
            read_only: vec!["/opt/tools".into()],
            writable: vec!["/var/cache".into()],
            ..Bwrap::default()
        });
        let Sandbox::Bwrap(opened) = base.opened(
            Some(Network::Host),
            &["/opt/more".into()],
            &["/var/agent".into()],
        ) else {
            panic!("expected a confinement");
        };
        assert_eq!(opened.network, Network::Host);
        assert_eq!(
            opened.read_only,
            [Path::new("/opt/tools"), Path::new("/opt/more")]
        );
        assert_eq!(
            opened.writable,
            [Path::new("/var/cache"), Path::new("/var/agent")]
        );

        // Nothing said about the network leaves it as it was.
        assert_eq!(base.opened(None, &[], &[]), base);
        // And no confinement is not turned into one.
        assert_eq!(
            Sandbox::None.opened(Some(Network::Deny), &["/a".into()], &[]),
            Sandbox::None
        );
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

    #[test]
    fn bounds_put_the_confinement_in_a_control_group_of_the_run() {
        let tree = tempfile::tempdir().unwrap();
        let bounded = Sandbox::Bwrap(Bwrap {
            bounds: Bounds {
                memory_max: Some(3 << 30),
                cpu_percent: Some(250),
                tasks_max: Some(512),
                ..Bounds::default()
            },
            ..Bwrap::default()
        });
        let wrapped = bounded.wrap(spec(tree.path()), &[tree.path()]);
        assert_eq!(wrapped.program, "systemd-run");
        let words = words(&wrapped);
        let split = words.iter().position(|word| word == "--").unwrap();
        // The group is asked of the user's own service manager, for this
        // one run, and says nothing on the child's standard error.
        assert_eq!(
            words[..split],
            [
                "--user",
                "--scope",
                "--quiet",
                "--collect",
                "--property",
                "MemoryMax=3221225472",
                "--property",
                "MemorySwapMax=0",
                "--property",
                "OOMPolicy=kill",
                "--property",
                "CPUQuota=250%",
                "--property",
                "TasksMax=512",
            ]
        );
        // The confinement is what runs in the group, whole.
        let plain = Sandbox::Bwrap(Bwrap::default()).wrap(spec(tree.path()), &[tree.path()]);
        assert!(starts_bubblewrap(&words[split + 1..], &plain.capture));
        let inside = &words[split + 2..];
        for word in self::words(&plain) {
            assert!(inside.contains(&word), "{word} is missing");
        }
        // The program that asks needs to find the session; the child is
        // not told where it is.
        for name in SESSION_VARIABLES {
            assert!(wrapped.env.inherit.iter().any(|known| known == name));
            assert!(position(inside, &["--unsetenv", name]).is_some());
            assert!(!plain.env.inherit.iter().any(|known| known == name));
        }
        // Everything else about the run is as it was.
        assert_eq!(wrapped.limits, plain.limits);
        assert_eq!(wrapped.capture, plain.capture);
        assert_eq!(wrapped.cwd, plain.cwd);
    }

    #[test]
    fn only_what_is_bounded_is_said_and_nothing_bounded_asks_for_no_group() {
        let tree = tempfile::tempdir().unwrap();
        let with = |bounds: Bounds| {
            Sandbox::Bwrap(Bwrap {
                bounds,
                ..Bwrap::default()
            })
            .wrap(spec(tree.path()), &[tree.path()])
        };
        let none = with(Bounds::default());
        assert!(starts_bubblewrap(&command(&none), &none.capture));
        assert!(position(&words(&none), &["--unsetenv"]).is_none());

        let tasks = with(Bounds {
            tasks_max: Some(64),
            program: "/opt/systemd-run".into(),
            ..Bounds::default()
        });
        assert_eq!(tasks.program, "/opt/systemd-run");
        let said: Vec<String> = words(&tasks)
            .into_iter()
            .filter(|word| word.contains('='))
            .collect();
        assert_eq!(said, ["TasksMax=64"]);

        let memory = with(Bounds {
            memory_max: Some(1 << 20),
            ..Bounds::default()
        });
        let said: Vec<String> = words(&memory)
            .into_iter()
            .filter(|word| word.contains('='))
            .collect();
        assert_eq!(
            said,
            ["MemoryMax=1048576", "MemorySwapMax=0", "OOMPolicy=kill"]
        );

        // Bounds stay when a confinement is opened further.
        let bounds = Bounds {
            cpu_percent: Some(50),
            ..Bounds::default()
        };
        let opened = Sandbox::Bwrap(Bwrap {
            bounds: bounds.clone(),
            ..Bwrap::default()
        })
        .opened(Some(Network::Host), &[], &[]);
        assert!(matches!(opened, Sandbox::Bwrap(bwrap) if bwrap.bounds == bounds));
    }

    #[test]
    fn a_group_is_taken_at_what_the_kernel_says_it_holds() {
        let bounds = Bounds {
            memory_max: Some(64 << 20),
            cpu_percent: Some(150),
            tasks_max: Some(300),
            ..Bounds::default()
        };
        let said = |memory: &str, swap: &str, pids: &str, cpu: &str| {
            format!(
                "memory.max {memory}\nmemory.swap.max {swap}\nmemory.oom.group 1\n\
                 pids.max {pids}\ncpu.max {cpu}\n"
            )
        };
        assert_eq!(
            bounds.kept(&said("67108864", "0", "300", "150000 100000")),
            Ok(())
        );
        // Rounded down to a page; another period; no accounting of swap.
        assert_eq!(
            bounds.kept(&said("67104768", "missing", "300", "75000 50000")),
            Ok(())
        );

        for (answer, what) in [
            (
                said("max", "0", "300", "150000 100000"),
                "memory.max of the group is \"max\"",
            ),
            (
                said("missing", "0", "300", "150000 100000"),
                "the group has no memory.max",
            ),
            (said("134217728", "0", "300", "150000 100000"), "memory.max"),
            (said("1048576", "0", "300", "150000 100000"), "memory.max"),
            (
                said("67108864", "max", "300", "150000 100000"),
                "memory.swap.max",
            ),
            (
                said("67108864", "0", "max", "150000 100000"),
                "pids.max of the group is \"max\"",
            ),
            (said("67108864", "0", "299", "150000 100000"), "pids.max"),
            (
                said("67108864", "0", "300", "max 100000"),
                "cpu.max of the group is \"max 100000\"",
            ),
            (
                said("67108864", "0", "300", "missing"),
                "the group has no cpu.max",
            ),
            (said("67108864", "0", "300", "200000 100000"), "cpu.max"),
            (said("67108864", "0", "300", "100000 100000"), "cpu.max"),
            (String::new(), "the group has no memory.max"),
        ] {
            let why = bounds.kept(&answer).unwrap_err();
            assert!(why.contains(what), "{answer:?}: {why}");
            assert!(why.contains("controller"), "{why}");
        }
        // The bound is there, and the kernel would end only one process.
        for group in ["memory.oom.group 0", "memory.oom.group missing", ""] {
            let answer =
                said("67108864", "0", "300", "150000 100000").replace("memory.oom.group 1", group);
            let why = bounds.kept(&answer).unwrap_err();
            assert!(why.contains("memory.oom.group"), "{answer:?}: {why}");
        }
        // What was not asked for is not looked at.
        let tasks = Bounds {
            tasks_max: Some(300),
            ..Bounds::default()
        };
        assert_eq!(tasks.kept(&said("max", "max", "300", "max 100000")), Ok(()));
        assert_eq!(Bounds::default().kept(""), Ok(()));

        // The probe runs in the group and outside the confinement.
        let tree = tempfile::tempdir().unwrap();
        let probe = bounds.probe(spec(tree.path()));
        assert_eq!(probe.program, "systemd-run");
        let words = words(&probe);
        let split = words.iter().position(|word| word == "--").unwrap();
        assert!(words[..split].contains(&"TasksMax=300".to_owned()));
        assert_eq!(words[split + 1..split + 3], ["/bin/sh", "-c"]);
        for file in KEPT_FILES {
            assert!(words[split + 3].contains(file));
        }
        let sandbox = Sandbox::Bwrap(Bwrap {
            bounds: bounds.clone(),
            ..Bwrap::default()
        });
        assert_eq!(sandbox.bounds(), Some(&bounds));
        assert_eq!(Sandbox::Bwrap(Bwrap::default()).bounds(), None);
        assert_eq!(Sandbox::None.bounds(), None);
    }

    #[test]
    fn a_list_of_hosts_puts_the_helper_around_and_inside_the_confinement() {
        let tree = tempfile::tempdir().unwrap();
        let helper = PathBuf::from("/opt/treadmill/bin/treadmill");
        let listed = Sandbox::Bwrap(Bwrap {
            network: Network::Allow(Allow {
                helper: helper.clone(),
                hosts: vec!["crates.io".to_owned(), "*.crates.io:443".to_owned()],
            }),
            ..Bwrap::default()
        });
        let mut given = spec(tree.path());
        given
            .env
            .set
            .push(("HTTPS_PROXY".into(), "http://elsewhere:1".into()));
        let wrapped = listed.wrap(given, &[tree.path()]);
        assert_eq!(wrapped.program, helper);
        let words = words(&wrapped);
        let helper = helper.to_string_lossy().into_owned();

        // Outside: the helper with the rules, then the confinement.
        let first = words.iter().position(|word| word == "--").unwrap();
        assert_eq!(
            words[..first],
            [
                "sandbox-net",
                "outside",
                "--allow",
                "crates.io",
                "--allow",
                "*.crates.io:443"
            ]
        );
        assert!(starts_bubblewrap(&words[first + 1..], &wrapped.capture));
        let confinement = &words[first + 2..];
        let second = confinement.iter().position(|word| word == "--").unwrap();
        // The child has no network of its own, and is shown the socket,
        // wherever that will be, and the helper.
        assert!(confinement[..second].contains(&"--unshare-net".to_owned()));
        assert!(
            position(
                &confinement[..second],
                &[
                    "--ro-bind",
                    crate::net::SOCKET_PLACEHOLDER,
                    crate::net::SOCKET_INSIDE
                ]
            )
            .is_some()
        );
        assert!(position(&confinement[..second], &["--ro-bind", &helper, &helper]).is_some());
        assert!(
            position(
                &confinement[..second],
                &["--ro-bind-try", RESOLVER_DIRECTORY]
            )
            .is_none()
        );
        // Inside: the helper again, then the program as it was.
        assert_eq!(
            confinement[second + 1..],
            [
                helper.as_str(),
                "sandbox-net",
                "inside",
                "--",
                "/bin/sh",
                "-c",
                "make test"
            ]
        );
        // The child is told where its proxy is, whatever it was told before.
        let told: Vec<_> = wrapped
            .env
            .set
            .iter()
            .filter(|(name, _)| name == "HTTPS_PROXY")
            .collect();
        assert_eq!(told.len(), 1);
        assert_eq!(told[0].1, "http://127.0.0.1:3128");

        // Without a list there is no helper and no word about a proxy.
        let plain = Sandbox::Bwrap(Bwrap::default()).wrap(spec(tree.path()), &[tree.path()]);
        assert!(starts_bubblewrap(&command(&plain), &plain.capture));
        assert!(!plain.env.set.iter().any(|(name, _)| name == "HTTPS_PROXY"));
        assert!(!self::words(&plain).contains(&"sandbox-net".to_owned()));

        // Bounds go around the helper as around everything else.
        let Sandbox::Bwrap(mut bwrap) = listed else {
            unreachable!()
        };
        bwrap.bounds.tasks_max = Some(64);
        let bounded = Sandbox::Bwrap(bwrap).wrap(spec(tree.path()), &[tree.path()]);
        assert_eq!(bounded.program, "systemd-run");
        let words = self::words(&bounded);
        let first = words.iter().position(|word| word == "--").unwrap();
        assert_eq!(
            words[first + 1..first + 4],
            [helper.as_str(), "sandbox-net", "outside"]
        );
    }
}
