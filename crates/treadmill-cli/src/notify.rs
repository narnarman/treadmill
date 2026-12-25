//! Telling the service manager how the engine is: systemd's notify
//! protocol.
//!
//! The protocol is a datagram of `NAME=value` lines, sent to the socket
//! named by `NOTIFY_SOCKET`. A name that begins with `@` is in Linux's
//! abstract namespace, and one that begins with `/` is a path. When the
//! variable is not set there is nobody to tell, and every call here does
//! nothing: the same binary runs under systemd and from a terminal.

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::net::{SocketAddr, UnixDatagram};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

/// The variable that names the socket.
pub(crate) const NOTIFY_SOCKET: &str = "NOTIFY_SOCKET";

/// Where the service manager listens, if it does.
#[derive(Clone, Debug)]
pub(crate) struct Notifier {
    to: Option<Arc<(UnixDatagram, SocketAddr)>>,
}

fn address(name: &OsStr) -> Option<SocketAddr> {
    let bytes = name.as_bytes();
    match bytes.first() {
        Some(b'/') => SocketAddr::from_pathname(name).ok(),
        #[cfg(target_os = "linux")]
        Some(b'@') => {
            use std::os::linux::net::SocketAddrExt as _;
            SocketAddr::from_abstract_name(&bytes[1..]).ok()
        }
        _ => None,
    }
}

impl Notifier {
    /// The one that tells nobody.
    #[cfg(test)]
    pub(crate) fn silent() -> Self {
        Self { to: None }
    }

    /// The socket `name` names. A name that cannot be used is the same as
    /// none: not being able to report is no reason not to work.
    pub(crate) fn to(name: Option<&OsStr>) -> Self {
        let to = name.and_then(address).and_then(|address| {
            let socket = UnixDatagram::unbound().ok()?;
            // A listener that does not read must not hold the engine up:
            // a message that cannot be queued is dropped.
            socket.set_nonblocking(true).ok()?;
            Some(Arc::new((socket, address)))
        });
        Self { to }
    }

    /// Whether anybody listens.
    pub(crate) fn listens(&self) -> bool {
        self.to.is_some()
    }

    /// Sends `NAME=value` lines. A failure is not reported: there is
    /// nobody to report it to.
    pub(crate) fn tell(&self, lines: &str) {
        if let Some(to) = &self.to {
            let _ = to.0.send_to_addr(lines.as_bytes(), &to.1);
        }
    }

    /// Says what the engine is doing, in one line a person reads in
    /// `systemctl status`.
    pub(crate) fn status(&self, text: &str) {
        // The protocol is made of lines.
        let line: String = text
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect();
        self.tell(&format!("STATUS={line}"));
    }
}

/// How often the service manager wants to hear that the engine is well:
/// `WATCHDOG_USEC`, when it is set and meant for this process
/// (`WATCHDOG_PID`).
pub(crate) fn watchdog_interval(
    usec: Option<&OsStr>,
    pid: Option<&OsStr>,
    own_pid: u32,
) -> Option<Duration> {
    if let Some(pid) = pid
        && pid.to_str()?.parse::<u32>().ok()? != own_pid
    {
        return None;
    }
    let usec = usec?.to_str()?.parse::<u64>().ok()?;
    (usec > 0).then(|| Duration::from_micros(usec))
}

/// When the engine last did something, for the thread that tells the
/// service manager that it is well.
#[derive(Clone, Debug)]
pub(crate) struct Activity {
    since: Instant,
    last_ms: Arc<AtomicU64>,
}

impl Activity {
    pub(crate) fn new() -> Self {
        Self {
            since: Instant::now(),
            last_ms: Arc::new(AtomicU64::new(0)),
        }
    }

    fn now_ms(&self) -> u64 {
        u64::try_from(self.since.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    /// Something was done now.
    pub(crate) fn mark(&self) {
        self.last_ms.store(self.now_ms(), Ordering::Relaxed);
    }

    /// There is nothing more to be done, and that is no reason to worry.
    pub(crate) fn over(&self) {
        self.last_ms.store(u64::MAX, Ordering::Relaxed);
    }

    /// How long ago something was last done.
    pub(crate) fn quiet_for(&self) -> Duration {
        Duration::from_millis(
            self.now_ms()
                .saturating_sub(self.last_ms.load(Ordering::Relaxed)),
        )
    }
}

/// The thread that sends `WATCHDOG=1`, twice in every interval the service
/// manager set.
///
/// With a `stall` limit it stops sending once nothing was done for that
/// long, in any one of the campaigns it is told about. The service manager then does what it was told to do with a
/// service that is not well: it ends this process and everything it
/// started, and starts it again. Without a limit the message says only that
/// the process is alive.
#[derive(Debug)]
pub(crate) struct Pinger {
    stop: Option<mpsc::Sender<()>>,
    thread: Option<thread::JoinHandle<()>>,
}

impl Pinger {
    pub(crate) fn start(
        notifier: Notifier,
        every: Duration,
        activities: Vec<Activity>,
        stall: Option<Duration>,
    ) -> Self {
        let (stop, stopped) = mpsc::channel::<()>();
        let thread = thread::spawn(move || {
            loop {
                let well = |limit| {
                    activities
                        .iter()
                        .all(|activity| activity.quiet_for() <= limit)
                };
                if stall.is_none_or(well) {
                    notifier.tell("WATCHDOG=1");
                }
                match stopped.recv_timeout(every / 2) {
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => return,
                }
            }
        });
        Self {
            stop: Some(stop),
            thread: Some(thread),
        }
    }
}

impl Drop for Pinger {
    fn drop(&mut self) {
        drop(self.stop.take());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn heard(socket: &UnixDatagram) -> Option<String> {
        let mut buffer = [0_u8; 512];
        socket
            .set_read_timeout(Some(Duration::from_millis(300)))
            .unwrap();
        let length = socket.recv(&mut buffer).ok()?;
        Some(String::from_utf8_lossy(&buffer[..length]).into_owned())
    }

    #[test]
    fn messages_reach_a_socket_named_by_a_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notify");
        let listener = UnixDatagram::bind(&path).unwrap();
        let notifier = Notifier::to(Some(path.as_os_str()));
        assert!(notifier.listens());
        notifier.tell("READY=1");
        assert_eq!(heard(&listener).as_deref(), Some("READY=1"));
        // A status is one line whatever it is made from.
        notifier.status("waiting\nfor a person");
        assert_eq!(
            heard(&listener).as_deref(),
            Some("STATUS=waiting for a person")
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn messages_reach_a_socket_in_the_abstract_namespace() {
        use std::os::linux::net::SocketAddrExt as _;
        let name = format!("treadmill-test-{}", std::process::id());
        let listener =
            UnixDatagram::bind_addr(&SocketAddr::from_abstract_name(name.as_bytes()).unwrap())
                .unwrap();
        let notifier = Notifier::to(Some(OsStr::new(&format!("@{name}"))));
        notifier.tell("STOPPING=1");
        assert_eq!(heard(&listener).as_deref(), Some("STOPPING=1"));
    }

    #[test]
    fn a_listener_that_does_not_read_does_not_hold_the_engine_up() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notify");
        let _listener = UnixDatagram::bind(&path).unwrap();
        let notifier = Notifier::to(Some(path.as_os_str()));
        // Far more than a socket queues. This returns.
        for _ in 0..5_000 {
            notifier.tell("WATCHDOG=1");
        }
    }

    #[test]
    fn with_nobody_to_tell_nothing_happens() {
        for name in [None, Some(OsStr::new("")), Some(OsStr::new("relative"))] {
            let notifier = Notifier::to(name);
            assert!(!notifier.listens());
            notifier.tell("READY=1");
        }
        // A socket that is gone is not an error either.
        let notifier = Notifier::to(Some(OsStr::new("/nonexistent/notify")));
        notifier.tell("READY=1");
        Notifier::silent().status("x");
    }

    #[test]
    fn the_watchdog_interval_is_taken_only_when_it_is_meant_for_this_process() {
        let os = OsStr::new;
        assert_eq!(
            watchdog_interval(Some(os("120000000")), None, 7),
            Some(Duration::from_secs(120))
        );
        assert_eq!(
            watchdog_interval(Some(os("120000000")), Some(os("7")), 7),
            Some(Duration::from_secs(120))
        );
        assert_eq!(
            watchdog_interval(Some(os("120000000")), Some(os("8")), 7),
            None
        );
        assert_eq!(watchdog_interval(None, None, 7), None);
        assert_eq!(watchdog_interval(Some(os("0")), None, 7), None);
        assert_eq!(watchdog_interval(Some(os("soon")), None, 7), None);
    }

    /// Reads what is there. Who keeps on talking is not listened to forever.
    fn drain(socket: &UnixDatagram) {
        for _ in 0..50 {
            if heard(socket).is_none() {
                return;
            }
        }
    }

    #[test]
    fn the_pinger_goes_quiet_when_nothing_was_done_for_too_long() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notify");
        let listener = UnixDatagram::bind(&path).unwrap();
        let notifier = Notifier::to(Some(path.as_os_str()));
        let activity = Activity::new();
        activity.mark();
        {
            let _pinger = Pinger::start(
                notifier.clone(),
                Duration::from_millis(40),
                vec![activity.clone()],
                Some(Duration::from_millis(150)),
            );
            assert_eq!(heard(&listener).as_deref(), Some("WATCHDOG=1"));
            // Nothing is done any more. After the limit there is silence.
            thread::sleep(Duration::from_millis(250));
            drain(&listener);
            assert_eq!(heard(&listener), None);
            // Something is done again, and so it is said again.
            activity.mark();
            assert_eq!(heard(&listener).as_deref(), Some("WATCHDOG=1"));
        }
        // Of several campaigns every one has to be well, or at its end.
        {
            let (busy, other) = (Activity::new(), Activity::new());
            busy.over();
            other.mark();
            let _pinger = Pinger::start(
                notifier.clone(),
                Duration::from_millis(40),
                vec![busy, other.clone()],
                Some(Duration::from_millis(150)),
            );
            thread::sleep(Duration::from_millis(250));
            drain(&listener);
            assert_eq!(heard(&listener), None);
            other.over();
            assert_eq!(heard(&listener).as_deref(), Some("WATCHDOG=1"));
        }
        // Without a limit it says so whatever is done.
        drain(&listener);
        let idle = Activity::new();
        let _pinger = Pinger::start(notifier, Duration::from_millis(40), vec![idle], None);
        thread::sleep(Duration::from_millis(100));
        assert_eq!(heard(&listener).as_deref(), Some("WATCHDOG=1"));
    }
}
