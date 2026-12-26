//! Running one child process to a definite end.

use std::ffi::OsString;
use std::fmt;
use std::fs::File;
use std::io::{self, Read, Write as _};
use std::os::fd::AsFd;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::io::Errno;
use rustix::process::{Pid, Signal, WaitId, WaitIdOptions, waitid};

use crate::capture::{CaptureWriter, StreamReport};
use crate::group::{group_has_live_members, is_running, signal_group};

/// How often the supervisor looks at the cancel flag and the readers look at
/// the stop flag when nothing else wakes them.
const TICK: Duration = Duration::from_millis(50);

/// How long to wait for the leader to die after `SIGKILL` before giving up.
/// Only a process stuck inside the kernel survives that signal.
const UNKILLABLE_AFTER: Duration = Duration::from_secs(30);

/// How long to wait for a program that somebody has open for writing.
const BUSY_FOR: Duration = Duration::from_secs(5);

/// How long to wait for killed group members to actually be gone.
const SETTLE: Duration = Duration::from_secs(5);

/// A request to stop, shared between whoever decides and the supervisor.
///
/// Cloning gives another handle to the same flag. Once cancelled it stays
/// cancelled.
#[derive(Clone, Debug, Default)]
pub struct Cancel(Arc<AtomicBool>);

impl Cancel {
    /// A flag that is not set.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Asks every supervisor that watches this flag to end its child.
    pub fn cancel(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    /// Whether [`cancel`](Self::cancel) was called.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }

    /// The flag itself, for code that can only set an `AtomicBool`, such as
    /// a signal handler registration.
    #[must_use]
    pub fn flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.0)
    }
}

/// Environment variables that ordinary tools need to work at all: where
/// programs are, whose files these are, which language and time zone to
/// speak. None of them is a secret, so the engine lets every command it runs
/// inherit them. Anything else has to be allowed by name.
pub const BASE_ENVIRONMENT: [&str; 10] = [
    "PATH", "HOME", "USER", "LOGNAME", "SHELL", "LANG", "LC_ALL", "LC_CTYPE", "TZ", "TMPDIR",
];

/// The environment of the child.
///
/// It always starts empty. A child sees a variable only if it is named
/// here, so credentials in the engine's environment do not leak into agents
/// and gates by default.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Env {
    /// Names of variables to copy from the supervisor's own environment,
    /// when they are set there.
    pub inherit: Vec<OsString>,
    /// Variables to set. These win over inherited ones.
    pub set: Vec<(OsString, OsString)>,
}

/// When to stop a child that does not stop by itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// Longest allowed run time.
    pub timeout: Duration,
    /// Longest allowed silence: time without a byte on stdout or stderr.
    /// `None` disables the idle watch.
    pub idle_timeout: Option<Duration>,
    /// Most bytes the child may write to stdout and stderr together.
    /// `None` disables the limit.
    pub max_output_bytes: Option<u64>,
    /// Time between `SIGTERM` and `SIGKILL`.
    pub term_grace: Duration,
    /// After the child is gone, how long to keep reading its pipes if
    /// something outside the process group still holds them open.
    pub drain_timeout: Duration,
}

/// Where the child's output goes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Capture {
    /// File for stdout. Created or truncated.
    pub stdout: PathBuf,
    /// File for stderr. Created or truncated.
    pub stderr: PathBuf,
    /// Most bytes kept per file. Longer streams keep their head and tail.
    pub max_bytes: u64,
}

/// Most bytes an [`Input`] holds. This much goes into a pipe in one piece on
/// every Linux, however small the pipe was made.
pub const MAX_INPUT_BYTES: usize = 4096;

/// A short text for a child's standard input that is not to be seen
/// anywhere else: not in a file, not in an argument list, not in a log.
/// Printing one with `{:?}` shows its length and nothing more.
#[derive(Clone, PartialEq, Eq)]
pub struct Input(Vec<u8>);

impl Input {
    /// Wraps the text. Its length is checked when a child is started with
    /// it: see [`MAX_INPUT_BYTES`].
    #[must_use]
    pub fn new(bytes: impl Into<Vec<u8>>) -> Self {
        Self(bytes.into())
    }

    /// The length in bytes.
    #[must_use]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Whether there is nothing in it.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl fmt::Debug for Input {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Input(<{} bytes>)", self.0.len())
    }
}

/// What the child reads as its standard input.
///
/// Never a pipe that somebody has to feed while the child runs: a child
/// that does not read its input cannot hold anybody up.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Stdin {
    /// Nothing: the child finds the end of its input at once.
    #[default]
    Empty,
    /// A file.
    File(PathBuf),
    /// A short text that is handed over in memory. It is written into a
    /// pipe in full before the child starts, which is why it has to be
    /// short.
    Text(Input),
}

/// Everything needed to run one child.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Spec {
    /// The program. Looked up in the child's `PATH` if it has no slash.
    pub program: OsString,
    /// Its arguments.
    pub args: Vec<OsString>,
    /// Working directory; `None` keeps the supervisor's.
    pub cwd: Option<PathBuf>,
    /// See [`Stdin`].
    pub stdin: Stdin,
    /// See [`Env`].
    pub env: Env,
    /// See [`Limits`].
    pub limits: Limits,
    /// See [`Capture`].
    pub capture: Capture,
    /// Where a confinement leaves word of its first process. Set by
    /// [`Sandbox::wrap`](crate::Sandbox::wrap), `None` for everybody else.
    ///
    /// The program that sets up a confinement ends as soon as the child
    /// has, and what the child left running is killed a moment later. In
    /// that moment it could still change what the child wrote, under the
    /// eyes of whoever reads it. With this, [`run`] returns only once the
    /// first process is gone, and the kernel lets that one go last.
    pub confinement: Option<PathBuf>,
}

/// Why the child's run ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum End {
    /// It exited by itself.
    Exited {
        /// Its exit code.
        code: i32,
    },
    /// A signal that the supervisor did not send ended it.
    Signaled {
        /// The signal number.
        signal: i32,
    },
    /// It ran longer than [`Limits::timeout`].
    TimedOut,
    /// It was silent for longer than [`Limits::idle_timeout`].
    Stalled,
    /// It wrote more than [`Limits::max_output_bytes`].
    OutputLimit,
    /// The [`Cancel`] flag was set.
    Cancelled,
}

impl End {
    /// True only for a voluntary exit with code 0.
    #[must_use]
    pub const fn success(self) -> bool {
        matches!(self, Self::Exited { code: 0 })
    }

    /// A stable lowercase name: `exited`, `signaled`, `timed_out`,
    /// `stalled`, `output_limit` or `cancelled`.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Exited { .. } => "exited",
            Self::Signaled { .. } => "signaled",
            Self::TimedOut => "timed_out",
            Self::Stalled => "stalled",
            Self::OutputLimit => "output_limit",
            Self::Cancelled => "cancelled",
        }
    }
}

/// The record of one finished run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Outcome {
    /// Why it ended.
    pub end: End,
    /// From spawn until the child was collected.
    pub duration: Duration,
    /// What stdout produced.
    pub stdout: StreamReport,
    /// What stderr produced.
    pub stderr: StreamReport,
    /// True when `SIGTERM` was not enough and `SIGKILL` had to follow.
    pub needed_kill: bool,
    /// True when a member of the process group was still running after the
    /// group had been sent `SIGKILL` and given time to go. This should not
    /// happen; it means a process is stuck in the kernel.
    pub leftover: bool,
}

/// The supervisor could not do its job.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// A capture file could not be created.
    #[error("cannot create the capture file {}: {source}", path.display())]
    Capture {
        /// The file.
        path: PathBuf,
        /// Why.
        #[source]
        source: io::Error,
    },
    /// The file for the child's standard input could not be opened.
    #[error("cannot open {} as standard input: {source}", path.display())]
    Stdin {
        /// The file.
        path: PathBuf,
        /// Why.
        #[source]
        source: io::Error,
    },
    /// The text for the child's standard input is longer than
    /// [`MAX_INPUT_BYTES`].
    #[error(
        "the text for standard input has {len} bytes, and at most {MAX_INPUT_BYTES} can be \
         handed over"
    )]
    InputTooLong {
        /// Its length in bytes.
        len: usize,
    },
    /// The pipe for the child's standard input could not be made or filled.
    #[error("cannot prepare a pipe for standard input: {0}")]
    InputPipe(#[source] io::Error),
    /// The program could not be started.
    #[error("cannot start {program:?}: {source}")]
    Spawn {
        /// The program as given.
        program: OsString,
        /// Why.
        #[source]
        source: io::Error,
    },
    /// A supervisor thread could not be started. The child was killed.
    #[error("cannot start a supervisor thread: {0}")]
    Thread(#[source] io::Error),
    /// The child survived `SIGKILL`. It is still there.
    #[error("process {pid} did not die after SIGKILL; it is stuck in the kernel")]
    Unkillable {
        /// The child's process id.
        pid: i32,
    },
    /// Collecting the child failed.
    #[error("cannot collect the child process: {0}")]
    Wait(#[source] io::Error),
}

enum Message {
    /// A reader took this many bytes off a pipe.
    Output(u64),
    /// A reader is done.
    Closed,
    /// The child has exited and is waiting to be collected.
    Exited,
}

/// Runs `spec` until the child has ended and its process group is empty.
///
/// The child is started as the leader of a new process group with an empty
/// environment (plus what [`Env`] names) and the standard input that
/// [`Stdin`] describes, by default an empty one. While it
/// runs, four things are watched at once: the wall clock, the time since its
/// last output, the amount of output, and `cancel`. When one of them trips,
/// the whole group gets `SIGTERM`, and `SIGKILL` after
/// [`Limits::term_grace`].
///
/// However the child ends, every process still in its group is killed before
/// this returns, so a child cannot leave helpers behind by exiting early.
/// A process that moved itself to another session (`setsid`) is out of
/// reach; containing those takes a cgroup, which is the sandbox's job.
///
/// This call blocks. Run it on its own thread to supervise several children.
///
/// # Errors
///
/// See [`Error`]. Unless the error is [`Error::Unkillable`], no child is
/// left running.
pub fn run(spec: &Spec, cancel: &Cancel) -> Result<Outcome, Error> {
    let capture_error = |path: &PathBuf| {
        let path = path.clone();
        move |source| Error::Capture { path, source }
    };
    let stdout_sink = CaptureWriter::create(&spec.capture.stdout, spec.capture.max_bytes)
        .map_err(capture_error(&spec.capture.stdout))?;
    let stderr_sink = CaptureWriter::create(&spec.capture.stderr, spec.capture.max_bytes)
        .map_err(capture_error(&spec.capture.stderr))?;

    let stdin = match &spec.stdin {
        Stdin::Empty => Stdio::null(),
        Stdin::File(path) => Stdio::from(File::open(path).map_err(|source| Error::Stdin {
            path: path.clone(),
            source,
        })?),
        Stdin::Text(input) => {
            if input.len() > MAX_INPUT_BYTES {
                return Err(Error::InputTooLong { len: input.len() });
            }
            // The pipe is empty and takes this much without anybody
            // reading, so the write cannot block. The writing end is closed
            // before the child exists: the child sees the text and then the
            // end of its input.
            let (reader, mut writer) = io::pipe().map_err(Error::InputPipe)?;
            writer.write_all(&input.0).map_err(Error::InputPipe)?;
            drop(writer);
            Stdio::from(reader)
        }
    };

    let mut command = Command::new(&spec.program);
    command
        .args(&spec.args)
        .stdin(stdin)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env_clear()
        // A group of its own, so that one signal reaches the child and
        // everything it starts.
        .process_group(0);
    for name in &spec.env.inherit {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    for (name, value) in &spec.env.set {
        command.env(name, value);
    }
    if let Some(cwd) = &spec.cwd {
        command.current_dir(cwd);
    }

    if let Some(word) = &spec.confinement {
        // Word of an earlier run is not to be taken for this one's.
        let _ = std::fs::remove_file(word);
    }

    let started = Instant::now();
    let mut child = start(&mut command).map_err(|source| Error::Spawn {
        program: spec.program.clone(),
        source,
    })?;
    let pid = Pid::from_child(&child);

    let (sender, receiver) = mpsc::channel();
    let stop = Arc::new(AtomicBool::new(false));
    let threads = match start_threads(&mut child, pid, stdout_sink, stderr_sink, &sender, &stop) {
        Ok(threads) => threads,
        Err(error) => {
            // Without its watchers the child cannot be supervised.
            let _ = signal_group(pid, Signal::KILL);
            let _ = child.wait();
            stop.store(true, Ordering::SeqCst);
            return Err(Error::Thread(error));
        }
    };
    drop(sender);

    let watch = watch(pid, &spec.limits, cancel, started, &receiver);
    let Watch::Exited {
        trigger,
        needed_kill,
    } = watch
    else {
        // The waiter thread stays blocked for as long as the child exists;
        // the readers can at least be released.
        stop.store(true, Ordering::SeqCst);
        return Err(Error::Unkillable {
            pid: pid.as_raw_pid(),
        });
    };

    // The child has exited but is not collected yet, so its process id, which
    // is also the group id, cannot have been given to anyone else. This is
    // the moment to clear out whatever is left of the group.
    let _ = signal_group(pid, Signal::KILL);
    let status = child.wait().map_err(Error::Wait)?;
    let duration = started.elapsed();

    let settle_until = Instant::now() + SETTLE;
    let mut leftover = false;
    while group_has_live_members(pid) {
        if Instant::now() >= settle_until {
            leftover = true;
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }

    if let Some(word) = &spec.confinement {
        let first = std::fs::read(word)
            .ok()
            .and_then(|said| first_process(&said));
        let _ = std::fs::remove_file(word);
        // Without a first process the confinement was never set up, and
        // nothing ran in it.
        if let Some(pid) = first {
            let until = Instant::now() + UNKILLABLE_AFTER;
            while is_running(pid) {
                if Instant::now() >= until {
                    stop.store(true, Ordering::SeqCst);
                    return Err(Error::Unkillable { pid });
                }
                thread::sleep(Duration::from_millis(1));
            }
        }
    }

    // With the group gone the pipes close by themselves, unless a process
    // that escaped the group still holds them. Do not wait for that one.
    let drain_until = Instant::now() + spec.limits.drain_timeout;
    let mut open = 2_u8;
    while open > 0 {
        let remaining = drain_until.saturating_duration_since(Instant::now());
        match receiver.recv_timeout(remaining) {
            Ok(Message::Closed) => open -= 1,
            Ok(_) => {}
            Err(_) => break,
        }
    }
    stop.store(true, Ordering::SeqCst);
    let stdout = join_reader(threads.stdout, &spec.capture.stdout);
    let stderr = join_reader(threads.stderr, &spec.capture.stderr);
    let _ = threads.waiter.join();

    let end = match trigger {
        Some(trigger) => trigger,
        None => match (status.code(), status.signal()) {
            (Some(code), _) => End::Exited { code },
            (None, Some(signal)) => End::Signaled { signal },
            // Not reachable on Unix: a collected child has one or the other.
            (None, None) => End::Exited { code: -1 },
        },
    };
    Ok(Outcome {
        end,
        duration,
        stdout,
        stderr,
        needed_kill,
        leftover,
    })
}

/// The process id in what bubblewrap says with `--info-fd`: a JSON object
/// with a number named `child-pid`.
fn first_process(said: &[u8]) -> Option<i32> {
    let said = std::str::from_utf8(said).ok()?;
    let (_, after) = said.split_once("\"child-pid\"")?;
    let number = after.trim_start().strip_prefix(':')?.trim_start();
    let end = number
        .find(|character: char| !character.is_ascii_digit())
        .unwrap_or(number.len());
    number[..end].parse().ok().filter(|pid| *pid > 1)
}

struct Threads {
    stdout: JoinHandle<StreamReport>,
    stderr: JoinHandle<StreamReport>,
    waiter: JoinHandle<()>,
}

/// Starts the child, waiting a little for a program that is being written.
///
/// The kernel starts no file that is open for writing anywhere. That passes
/// by itself: an update of the program is finished, or, where this process
/// wrote the file, a child another thread was just starting lets go of the
/// copy of the descriptor it was born with. Nothing ran yet, so trying
/// again repeats nothing.
fn start(command: &mut Command) -> io::Result<Child> {
    let until = Instant::now() + BUSY_FOR;
    loop {
        match command.spawn() {
            Err(error)
                if error.kind() == io::ErrorKind::ExecutableFileBusy && Instant::now() < until =>
            {
                thread::sleep(Duration::from_millis(10));
            }
            started => return started,
        }
    }
}

fn start_threads(
    child: &mut Child,
    pid: Pid,
    stdout_sink: CaptureWriter,
    stderr_sink: CaptureWriter,
    sender: &Sender<Message>,
    stop: &Arc<AtomicBool>,
) -> io::Result<Threads> {
    let missing = || io::Error::other("the child has no pipe");
    let stdout_pipe = child.stdout.take().ok_or_else(missing)?;
    let stderr_pipe = child.stderr.take().ok_or_else(missing)?;

    let spawn_reader = |name: &str, pipe, sink| {
        let (sender, stop) = (sender.clone(), Arc::clone(stop));
        thread::Builder::new()
            .name(format!("treadmill-proc-{name}"))
            .spawn(move || pump(pipe, sink, &sender, &stop))
    };
    let stdout = spawn_reader("stdout", Pipe::Out(stdout_pipe), stdout_sink)?;
    let stderr = spawn_reader("stderr", Pipe::Err(stderr_pipe), stderr_sink)?;

    let exit_sender = sender.clone();
    let waiter = thread::Builder::new()
        .name("treadmill-proc-wait".to_owned())
        .spawn(move || {
            // Wait for the exit without collecting the child: collecting it
            // would free its process id for reuse. On any error other than
            // an interruption the child is not ours to wait for any more,
            // which also means it is gone.
            let options = WaitIdOptions::EXITED | WaitIdOptions::NOWAIT;
            while matches!(waitid(WaitId::Pid(pid), options), Err(Errno::INTR)) {}
            let _ = exit_sender.send(Message::Exited);
        })?;

    Ok(Threads {
        stdout,
        stderr,
        waiter,
    })
}

fn join_reader(handle: JoinHandle<StreamReport>, path: &std::path::Path) -> StreamReport {
    handle.join().unwrap_or_else(|_| StreamReport {
        path: path.to_owned(),
        bytes: 0,
        truncated: false,
        closed: false,
        error: Some("the reader thread panicked".to_owned()),
    })
}

enum Pipe {
    Out(std::process::ChildStdout),
    Err(std::process::ChildStderr),
}

impl Pipe {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Out(pipe) => pipe.read(buffer),
            Self::Err(pipe) => pipe.read(buffer),
        }
    }

    fn readable(&self, timeout: Duration) -> Result<bool, Errno> {
        let timeout = Timespec {
            tv_sec: 0,
            tv_nsec: i64::from(timeout.subsec_nanos()),
        };
        let mut fds = [match self {
            Self::Out(pipe) => PollFd::from_borrowed_fd(pipe.as_fd(), PollFlags::IN),
            Self::Err(pipe) => PollFd::from_borrowed_fd(pipe.as_fd(), PollFlags::IN),
        }];
        poll(&mut fds, Some(&timeout)).map(|ready| ready > 0)
    }
}

/// Copies one pipe into its capture file until the pipe ends or `stop` is
/// set.
fn pump(
    mut pipe: Pipe,
    mut sink: CaptureWriter,
    sender: &Sender<Message>,
    stop: &AtomicBool,
) -> StreamReport {
    let mut buffer = vec![0_u8; 64 * 1024];
    let mut closed = false;
    while !stop.load(Ordering::SeqCst) {
        // Poll first so that a pipe held open by an escaped process cannot
        // block this thread forever.
        match pipe.readable(TICK) {
            Ok(true) => {}
            Ok(false) | Err(Errno::INTR) => continue,
            Err(_) => break,
        }
        match pipe.read(&mut buffer) {
            Ok(0) => {
                closed = true;
                break;
            }
            Ok(count) => {
                sink.write(&buffer[..count]);
                let _ = sender.send(Message::Output(count as u64));
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
    let report = sink.finish(closed);
    let _ = sender.send(Message::Closed);
    report
}

enum Watch {
    /// The child exited. `trigger` says which limit made the supervisor end
    /// it, if one did.
    Exited {
        trigger: Option<End>,
        needed_kill: bool,
    },
    /// The child is still there long after `SIGKILL`.
    Unkillable,
}

/// Watches the limits until the child has exited.
fn watch(
    pid: Pid,
    limits: &Limits,
    cancel: &Cancel,
    started: Instant,
    receiver: &Receiver<Message>,
) -> Watch {
    let deadline = started.checked_add(limits.timeout);
    let mut last_output = started;
    let mut output_bytes = 0_u64;
    let mut trigger: Option<End> = None;
    let mut term_sent: Option<Instant> = None;
    let mut kill_sent: Option<Instant> = None;

    loop {
        let now = Instant::now();
        let mut next_check = now + TICK;

        if trigger.is_none() {
            let idle_deadline = limits
                .idle_timeout
                .and_then(|idle| last_output.checked_add(idle));
            trigger = if cancel.is_cancelled() {
                Some(End::Cancelled)
            } else if deadline.is_some_and(|deadline| now >= deadline) {
                Some(End::TimedOut)
            } else if limits
                .max_output_bytes
                .is_some_and(|max| output_bytes > max)
            {
                Some(End::OutputLimit)
            } else if idle_deadline.is_some_and(|deadline| now >= deadline) {
                Some(End::Stalled)
            } else {
                None
            };
            if trigger.is_some() {
                let _ = signal_group(pid, Signal::TERM);
                term_sent = Some(now);
            } else {
                for upcoming in [deadline, idle_deadline].into_iter().flatten() {
                    next_check = next_check.min(upcoming);
                }
            }
        }
        match (term_sent, kill_sent) {
            (Some(sent), None) => {
                let kill_at = sent + limits.term_grace;
                if now >= kill_at {
                    let _ = signal_group(pid, Signal::KILL);
                    kill_sent = Some(now);
                } else {
                    next_check = next_check.min(kill_at);
                }
            }
            (_, Some(sent)) if now >= sent + UNKILLABLE_AFTER => return Watch::Unkillable,
            _ => {}
        }

        match receiver.recv_timeout(next_check.saturating_duration_since(now)) {
            Ok(Message::Output(count)) => {
                last_output = Instant::now();
                output_bytes = output_bytes.saturating_add(count);
            }
            Ok(Message::Closed) | Err(RecvTimeoutError::Timeout) => {}
            // The waiter is the last sender to go, and it says so first.
            Ok(Message::Exited) | Err(RecvTimeoutError::Disconnected) => {
                return Watch::Exited {
                    trigger,
                    needed_kill: kill_sent.is_some(),
                };
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::first_process;

    #[test]
    fn the_first_process_is_read_from_what_bubblewrap_says() {
        for (said, pid) in [
            ("{\n    \"child-pid\": 4711\n}\n", Some(4711)),
            (
                "{\n    \"child-pid\": 4711,\n    \"net-namespace\": 4026531840\n}\n",
                Some(4711),
            ),
            // It ended before it had said anything, or in the middle.
            ("", None),
            ("{\n    \"child-p", None),
            ("{\n    \"child-pid\":", None),
            ("{ \"child-pid\": -1 }", None),
            ("{ \"child-pid\": 1 }", None),
            ("{ \"child-pid\": 99999999999 }", None),
        ] {
            assert_eq!(first_process(said.as_bytes()), pid, "{said}");
        }
    }
}
