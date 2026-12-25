//! A network that reaches only the hosts on a list.
//!
//! A confined child with no network of its own can still be let through to
//! a few hosts: the package registry a build needs, the service an agent
//! program calls. Three parts do that, none of which the child can change.
//!
//! - [`Proxy`] runs outside the confinement, where the network is. It
//!   listens on a Unix socket and connects only to hosts an [`Allowlist`]
//!   names, for `CONNECT` requests and for plain HTTP requests in the form
//!   a client sends to a proxy.
//! - The socket is shown to the child at [`SOCKET_INSIDE`], and nothing
//!   else of the network is.
//! - [`inside`] runs in the confinement around the child. Programs speak to
//!   a proxy over TCP, so it listens on the loopback interface, which is
//!   the confinement's own, and passes every connection to the socket.
//!
//! [`outside`] and [`inside`] are what a program does when it is started
//! as the helper that a confinement names; see
//! [`Network::Allow`](crate::Network::Allow).
//!
//! What the list does not do: a program that does not use the proxy named
//! in its environment has no network at all, and what is sent to an
//! allowed host is not looked at. The names are resolved outside, by the
//! machine's resolver; an allowed name leads wherever that resolver says.

use std::ffi::OsString;
use std::fmt;
use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream, ToSocketAddrs};
use std::os::unix::fs::DirBuilderExt as _;
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::ExitStatusExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// Where a confined child finds the socket of its proxy.
pub const SOCKET_INSIDE: &str = "/run/treadmill-net/proxy.sock";

/// The port on the confinement's own loopback interface that leads to the
/// proxy. The interface is the child's alone, so the number is free.
pub const PORT_INSIDE: u16 = 3128;

/// Stands in the arguments of the confinement where the path of the
/// proxy's socket belongs. [`outside`] knows that path only once it has
/// made the socket.
pub const SOCKET_PLACEHOLDER: &str = "@treadmill-net-socket@";

/// The ports a rule without a port allows: HTTPS and HTTP.
const DEFAULT_PORTS: [u16; 2] = [443, 80];

/// Most bytes of a request before its empty line.
const MOST_HEAD: usize = 16 * 1024;
/// How long a client may take to send the head of its request.
const HEAD_TIMEOUT: Duration = Duration::from_secs(30);
/// How long connecting to one address of an allowed host may take.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// How long a client that was answered is waited for to close its side.
const LINGER: Duration = Duration::from_secs(5);
/// How often a listener looks whether it was told to stop.
const POLL: Duration = Duration::from_millis(20);

/// One host that may be reached.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rule {
    /// The name, in lower case, without the `*.` of a wildcard.
    host: String,
    /// Whether every name below `host` is meant, and not `host` itself.
    below: bool,
    /// The one port, or the default ones.
    port: Option<u16>,
}

impl Rule {
    /// Reads `name`, `name:port`, `*.name` or `*.name:port`. An address
    /// can stand for the name; one of the sixth version in brackets.
    ///
    /// # Errors
    ///
    /// Returns what is wrong with the text.
    pub fn parse(text: &str) -> Result<Self, String> {
        let (host, port) = split_port(text)
            .ok_or_else(|| format!("{text:?} is not a host: the port is not a number from 1"))?;
        let host = host.to_ascii_lowercase();
        let (host, below) = match host.strip_prefix("*.") {
            Some(rest) => (rest.to_owned(), true),
            None => (host, false),
        };
        let host = host.trim_matches(['[', ']']).to_owned();
        let plain = !host.is_empty()
            && !host.starts_with(['.', '-'])
            && !host.ends_with(['.', '-'])
            && !host.contains("..")
            && host
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':'));
        if !plain {
            return Err(format!(
                "{text:?} is not a host: write a name such as \"crates.io\", every name below \
                 one as \"*.crates.io\", and a port after a colon"
            ));
        }
        Ok(Self { host, below, port })
    }

    fn allows(&self, host: &str, port: u16) -> bool {
        let port_fits = match self.port {
            Some(only) => only == port,
            None => DEFAULT_PORTS.contains(&port),
        };
        let host_fits = if self.below {
            host.strip_suffix(self.host.as_str())
                .is_some_and(|front| front.len() > 1 && front.ends_with('.'))
        } else {
            host == self.host
        };
        port_fits && host_fits
    }
}

impl fmt::Display for Rule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.below {
            f.write_str("*.")?;
        }
        if self.host.contains(':') {
            write!(f, "[{}]", self.host)?;
        } else {
            f.write_str(&self.host)?;
        }
        match self.port {
            Some(port) => write!(f, ":{port}"),
            None => Ok(()),
        }
    }
}

/// `host` and the port after its last colon, when there is one. An address
/// of the sixth version has colons of its own and takes brackets to carry
/// a port. `None` when what follows the colon is not a port.
fn split_port(text: &str) -> Option<(&str, Option<u16>)> {
    let (host, port) = match text.strip_prefix('[') {
        Some(rest) => {
            let (address, after) = rest.split_once(']')?;
            match after.strip_prefix(':') {
                Some(port) => (address, Some(port)),
                None if after.is_empty() => (address, None),
                None => return None,
            }
        }
        None => match text.rsplit_once(':') {
            Some((host, port)) if !host.contains(':') => (host, Some(port)),
            _ => (text, None),
        },
    };
    match port {
        None => Some((host, None)),
        Some(port) => match port.parse::<u16>() {
            Ok(port) if port > 0 => Some((host, Some(port))),
            _ => None,
        },
    }
}

/// The hosts a confined child may reach.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Allowlist(Vec<Rule>);

impl Allowlist {
    /// Reads one rule from each text; see [`Rule::parse`].
    ///
    /// # Errors
    ///
    /// Returns what is wrong with the first text that is not a rule.
    pub fn parse<S: AsRef<str>>(texts: &[S]) -> Result<Self, String> {
        texts
            .iter()
            .map(|text| Rule::parse(text.as_ref()))
            .collect::<Result<_, _>>()
            .map(Self)
    }

    /// Whether `host`, as a client named it, may be reached at `port`.
    #[must_use]
    pub fn allows(&self, host: &str, port: u16) -> bool {
        let host = host.trim_matches(['[', ']']).to_ascii_lowercase();
        let host = host.strip_suffix('.').unwrap_or(&host);
        self.0.iter().any(|rule| rule.allows(host, port))
    }
}

/// A stream with two directions that can be held by two threads.
trait Duplex: Read + Write + Send + Sized + 'static {
    fn second(&self) -> io::Result<Self>;
    fn end_writing(&self);
}

impl Duplex for TcpStream {
    fn second(&self) -> io::Result<Self> {
        self.try_clone()
    }
    fn end_writing(&self) {
        let _ = self.shutdown(Shutdown::Write);
    }
}

impl Duplex for UnixStream {
    fn second(&self) -> io::Result<Self> {
        self.try_clone()
    }
    fn end_writing(&self) {
        let _ = self.shutdown(Shutdown::Write);
    }
}

/// Passes bytes both ways until both sides have said all they had.
fn splice<A: Duplex, B: Duplex>(near: A, far: B) {
    let (Ok(mut near_in), Ok(mut far_out)) = (near.second(), far.second()) else {
        return;
    };
    let forth = thread::spawn(move || {
        let _ = io::copy(&mut near_in, &mut far_out);
        far_out.end_writing();
    });
    let (mut far, mut near) = (far, near);
    let _ = io::copy(&mut far, &mut near);
    near.end_writing();
    let _ = forth.join();
}

/// A proxy that connects only to allowed hosts, listening on a Unix
/// socket. It stops, and its socket is removed, when this is dropped;
/// connections it has passed on by then go on until they end.
#[derive(Debug)]
pub struct Proxy {
    socket: PathBuf,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Proxy {
    /// Makes the socket at `socket` and serves it on a thread.
    ///
    /// # Errors
    ///
    /// Returns the error of making the socket.
    pub fn start(socket: &Path, allow: Allowlist) -> io::Result<Self> {
        let listener = UnixListener::bind(socket)?;
        listener.set_nonblocking(true)?;
        let stop = Arc::new(AtomicBool::new(false));
        let allow = Arc::new(allow);
        let thread = thread::Builder::new().name("net-proxy".to_owned()).spawn({
            let stop = Arc::clone(&stop);
            move || {
                while !stop.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((client, _)) => {
                            let allow = Arc::clone(&allow);
                            let _ = thread::Builder::new()
                                .name("net-proxy-client".to_owned())
                                .spawn(move || serve(client, &allow));
                        }
                        Err(_) => thread::sleep(POLL),
                    }
                }
            }
        })?;
        Ok(Self {
            socket: socket.to_owned(),
            stop,
            thread: Some(thread),
        })
    }
}

impl Drop for Proxy {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        let _ = std::fs::remove_file(&self.socket);
    }
}

/// What a client asked the proxy for.
#[derive(Debug, PartialEq, Eq)]
enum Asked {
    /// A tunnel: `CONNECT host:port`.
    Tunnel { host: String, port: u16 },
    /// One plain HTTP request for `http://host[:port]/…`.
    Plain { host: String, port: u16 },
}

/// Reads the first line of a request. `None` when it is neither form.
fn asked(head: &str) -> Option<Asked> {
    let mut words = head.lines().next()?.split(' ');
    let (method, target, version) = (words.next()?, words.next()?, words.next()?);
    if words.next().is_some() || !version.starts_with("HTTP/1.") {
        return None;
    }
    if method.eq_ignore_ascii_case("CONNECT") {
        let (host, port) = split_port(target)?;
        return Some(Asked::Tunnel {
            host: host.to_owned(),
            port: port?,
        });
    }
    let scheme = target.get(..7)?;
    if !scheme.eq_ignore_ascii_case("http://") {
        return None;
    }
    let authority = target[7..].split(['/', '?', '#']).next()?;
    // Whatever stands before an `@` is not the host.
    let authority = authority.rsplit('@').next()?;
    let (host, port) = split_port(authority)?;
    (!host.is_empty()).then(|| Asked::Plain {
        host: host.to_owned(),
        port: port.unwrap_or(80),
    })
}

/// The first line of a plain request as its server expects it: with the
/// path alone where a proxy is given the whole address. `line` is one
/// that [`asked`] took for a plain request, without its end.
fn to_the_server(line: &str) -> String {
    let mut words = line.splitn(3, ' ');
    let (method, target, rest) = (
        words.next().unwrap_or_default(),
        words.next().unwrap_or_default(),
        words.next().unwrap_or_default(),
    );
    let after_scheme = target.get(7..).unwrap_or_default();
    let path = after_scheme
        .find(['/', '?', '#'])
        .map_or("", |at| &after_scheme[at..]);
    let slash = if path.starts_with('/') { "" } else { "/" };
    format!("{method} {slash}{path} {rest}")
}

fn refuse(client: &mut UnixStream, status: &str, why: &str) {
    let body = format!("treadmill: {why}\n");
    let _ = write!(
        client,
        "HTTP/1.1 {status}\r\nContent-Type: text/plain\r\nConnection: close\r\n\
         Content-Length: {}\r\n\r\n{body}",
        body.len()
    );
    let _ = client.shutdown(Shutdown::Both);
}

fn connect(host: &str, port: u16) -> io::Result<TcpStream> {
    let mut last = io::Error::new(io::ErrorKind::NotFound, "the name has no address");
    for address in (host, port).to_socket_addrs()? {
        match TcpStream::connect_timeout(&address, CONNECT_TIMEOUT) {
            Ok(stream) => return Ok(stream),
            Err(error) => last = error,
        }
    }
    Err(last)
}

/// One client of the proxy, from its request to the end of the connection.
fn serve(mut client: UnixStream, allow: &Allowlist) {
    let _ = client.set_nonblocking(false);
    let _ = client.set_read_timeout(Some(HEAD_TIMEOUT));
    let mut seen = Vec::new();
    let mut chunk = [0_u8; 4096];
    let head_end = loop {
        if let Some(at) = seen.windows(4).position(|window| window == b"\r\n\r\n") {
            break at + 4;
        }
        if seen.len() > MOST_HEAD {
            return refuse(
                &mut client,
                "431 Request Header Fields Too Large",
                "the head of the request is too long",
            );
        }
        match client.read(&mut chunk) {
            Ok(0) | Err(_) => return,
            Ok(count) => seen.extend_from_slice(&chunk[..count]),
        }
    };
    let head = String::from_utf8_lossy(&seen[..head_end]).into_owned();
    let Some(asked) = asked(&head) else {
        return refuse(
            &mut client,
            "400 Bad Request",
            "this proxy takes CONNECT and plain http requests",
        );
    };
    let (host, port, tunnel) = match &asked {
        Asked::Tunnel { host, port } => (host.as_str(), *port, true),
        Asked::Plain { host, port } => (host.as_str(), *port, false),
    };
    if !allow.allows(host, port) {
        return refuse(
            &mut client,
            "403 Forbidden",
            &format!("{host}:{port} is not on the allowlist of this confinement"),
        );
    }
    let plain = if tunnel {
        None
    } else {
        let Some(request) = one_request(&head) else {
            return refuse(
                &mut client,
                "400 Bad Request",
                "the length of the request cannot be told",
            );
        };
        Some(request)
    };
    let mut server = match connect(host, port) {
        Ok(server) => server,
        Err(error) => {
            return refuse(
                &mut client,
                "502 Bad Gateway",
                &format!("{host}:{port} cannot be reached: {error}"),
            );
        }
    };
    let Some((head, body)) = plain else {
        // A tunnel carries what follows the head, both ways, to its end.
        let passed_on = client
            .write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
            .and_then(|()| server.write_all(&seen[head_end..]));
        if passed_on.is_err() {
            return;
        }
        let _ = client.set_read_timeout(None);
        return splice(client, server);
    };
    if server.write_all(head.as_bytes()).is_err() {
        return;
    }
    let _ = client.set_read_timeout(None);
    one_exchange(client, server, &seen[head_end..], body);
}

/// How much follows the head of a plain request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Body {
    /// So many bytes.
    Length(u64),
    /// Pieces that say their own lengths. The proxy does not read them:
    /// what the client sends goes to the server as long as the server
    /// listens.
    Pieces,
}

/// Fields of a request that are about the connection to the proxy and not
/// for the server.
const TO_THE_PROXY: [&str; 4] = [
    "connection",
    "proxy-connection",
    "keep-alive",
    "proxy-authorization",
];

/// The head of a plain request as its server gets it, and how much follows
/// it: the first line with the path alone, and the server told that this
/// request is the only one of its connection.
///
/// One connection to the proxy carries one plain request. The host was
/// checked for that one, and the connection goes to that host; a second
/// request on it could name any other. A client that is told the
/// connection closes opens a new one, and is checked again.
///
/// `None` when the head says its length in two ways that differ, or in a
/// way that is no number.
fn one_request(head: &str) -> Option<(String, Body)> {
    let mut lines = head.trim_end_matches("\r\n").split("\r\n");
    let mut out = to_the_server(lines.next()?);
    out.push_str("\r\n");
    let mut length: Option<u64> = None;
    let mut pieces = false;
    for line in lines {
        let name = line.split(':').next().unwrap_or_default().trim();
        if TO_THE_PROXY
            .iter()
            .any(|field| name.eq_ignore_ascii_case(field))
        {
            continue;
        }
        if name.eq_ignore_ascii_case("transfer-encoding") {
            pieces = true;
        }
        if name.eq_ignore_ascii_case("content-length") {
            let said = line.split_once(':')?.1.trim();
            if said.is_empty() || !said.bytes().all(|byte| byte.is_ascii_digit()) {
                return None;
            }
            let said: u64 = said.parse().ok()?;
            if length.is_some_and(|before| before != said) {
                return None;
            }
            length = Some(said);
        }
        out.push_str(line);
        out.push_str("\r\n");
    }
    // A server that is told both goes by the pieces, and one that is told
    // both by two parties in turn can be told two different things.
    if pieces && length.is_some() {
        return None;
    }
    out.push_str("Connection: close\r\n\r\n");
    let body = if pieces {
        Body::Pieces
    } else {
        Body::Length(length.unwrap_or(0))
    };
    Some((out, body))
}

/// Passes the body of one request to the server and the server's answer to
/// the client, and ends both connections when the server has said all it
/// had. `already` is what the client sent after the head so far.
fn one_exchange(client: UnixStream, mut server: TcpStream, already: &[u8], body: Body) {
    let first = match body {
        Body::Length(length) => {
            let most = usize::try_from(length).unwrap_or(usize::MAX);
            &already[..already.len().min(most)]
        }
        Body::Pieces => already,
    };
    if server.write_all(first).is_err() {
        return;
    }
    let left = match body {
        Body::Length(length) => length.saturating_sub(first.len() as u64),
        Body::Pieces => u64::MAX,
    };
    let (Ok(client_in), Ok(mut server_out)) = (client.try_clone(), server.try_clone()) else {
        return;
    };
    // The end of the client's sending is not passed on: there are servers
    // that take it for the client giving up.
    let answered = Arc::new(AtomicBool::new(false));
    let forth = thread::spawn({
        let answered = Arc::clone(&answered);
        move || {
            let mut client_in = client_in;
            let _ = io::copy(&mut (&mut client_in).take(left), &mut server_out);
            // Whatever else the client sends is read and dropped: a
            // connection that is closed with something unread in it is
            // reset, and the client can lose the end of the answer with
            // it. A client that was answered gets a while to close.
            let _ = client_in.set_read_timeout(Some(POLL));
            let mut dropped = [0_u8; 4096];
            let mut since: Option<Instant> = None;
            loop {
                match client_in.read(&mut dropped) {
                    Ok(0) => break,
                    Ok(_) => {}
                    Err(error)
                        if matches!(
                            error.kind(),
                            io::ErrorKind::WouldBlock
                                | io::ErrorKind::TimedOut
                                | io::ErrorKind::Interrupted
                        ) => {}
                    Err(_) => break,
                }
                if answered.load(Ordering::Relaxed)
                    && since.get_or_insert_with(Instant::now).elapsed() > LINGER
                {
                    break;
                }
            }
        }
    });
    let mut client = client;
    let _ = io::copy(&mut server, &mut client);
    let _ = server.shutdown(Shutdown::Both);
    let _ = client.shutdown(Shutdown::Write);
    answered.store(true, Ordering::Relaxed);
    let _ = forth.join();
}

/// Listens on the loopback interface at `port` and passes every connection
/// to the Unix socket at `socket`, on threads that live as long as the
/// process.
///
/// # Errors
///
/// Returns the error of listening.
pub fn bridge(socket: &Path, port: u16) -> io::Result<()> {
    let listener = TcpListener::bind(("127.0.0.1", port))?;
    let socket = socket.to_owned();
    thread::Builder::new()
        .name("net-bridge".to_owned())
        .spawn(move || {
            for client in listener.incoming().flatten() {
                let Ok(proxy) = UnixStream::connect(&socket) else {
                    continue;
                };
                let _ = thread::Builder::new()
                    .name("net-bridge-client".to_owned())
                    .spawn(move || splice(client, proxy));
            }
        })?;
    Ok(())
}

/// The variables that tell a program where its proxy is, with the address
/// of the one at [`PORT_INSIDE`].
#[must_use]
pub fn proxy_environment() -> Vec<(OsString, OsString)> {
    let address = format!("http://127.0.0.1:{PORT_INSIDE}");
    let mut set: Vec<(OsString, OsString)> = [
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "http_proxy",
        "https_proxy",
        "all_proxy",
    ]
    .into_iter()
    .map(|name| (name.into(), address.clone().into()))
    .collect();
    // Nothing is to go around the proxy: there is no way around.
    set.push(("NO_PROXY".into(), OsString::new()));
    set.push(("no_proxy".into(), OsString::new()));
    set
}

fn code_of(status: std::process::ExitStatus) -> i32 {
    status
        .code()
        .or_else(|| status.signal().map(|signal| 128 + signal))
        .unwrap_or(1)
}

fn run(command: &[OsString]) -> Result<i32, String> {
    let (program, args) = command
        .split_first()
        .ok_or_else(|| "there is no command to run".to_owned())?;
    Command::new(program)
        .args(args)
        .status()
        .map(code_of)
        .map_err(|error| format!("cannot start {}: {error}", program.to_string_lossy()))
}

/// How the directory of a proxy's socket is named: this, the process id of
/// the helper, a hyphen and a number.
const DIR_PREFIX: &str = "treadmill-net-";

/// Removes from `temp` the directories of helpers that are no more. A
/// helper that was stopped with its command, as at a timeout, had no
/// chance to remove its own.
fn sweep(temp: &Path) {
    let Ok(entries) = std::fs::read_dir(temp) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let owner = name
            .to_str()
            .and_then(|name| name.strip_prefix(DIR_PREFIX))
            .and_then(|rest| rest.split_once('-'))
            .and_then(|(pid, _)| pid.parse::<u32>().ok());
        if let Some(pid) = owner
            && !Path::new("/proc").join(pid.to_string()).exists()
        {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// What the helper does outside the confinement: starts a proxy for
/// `allow`, runs `command` with the path of the proxy's socket in the
/// place of every [`SOCKET_PLACEHOLDER`] among its words, and stops the
/// proxy when the command has ended.
///
/// # Errors
///
/// Returns what kept the command from being run, in words. How the command
/// ended is the number returned.
pub fn outside(allow: &[String], command: &[OsString]) -> Result<i32, String> {
    let allow = Allowlist::parse(allow)?;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.subsec_nanos());
    let temp = std::env::temp_dir();
    sweep(&temp);
    let dir = temp.join(format!("{DIR_PREFIX}{}-{stamp}", std::process::id()));
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&dir)
        .map_err(|error| format!("cannot create {}: {error}", dir.display()))?;
    let socket = dir.join("proxy.sock");
    let ended = Proxy::start(&socket, allow)
        .map_err(|error| format!("cannot listen at {}: {error}", socket.display()))
        .and_then(|proxy| {
            let command: Vec<OsString> = command
                .iter()
                .map(|word| {
                    if word == SOCKET_PLACEHOLDER {
                        socket.clone().into_os_string()
                    } else {
                        word.clone()
                    }
                })
                .collect();
            let ended = run(&command);
            drop(proxy);
            ended
        });
    let _ = std::fs::remove_dir_all(&dir);
    ended
}

/// What the helper does inside the confinement: starts the [`bridge`] to
/// the socket at [`SOCKET_INSIDE`] and runs `command`.
///
/// # Errors
///
/// Returns what kept the command from being run, in words. How the command
/// ended is the number returned.
pub fn inside(command: &[OsString]) -> Result<i32, String> {
    bridge(Path::new(SOCKET_INSIDE), PORT_INSIDE).map_err(|error| {
        format!("cannot listen on the loopback interface at port {PORT_INSIDE}: {error}")
    })?;
    run(command)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "test code")]

    use std::io::BufReader;

    use super::*;

    fn list(rules: &[&str]) -> Allowlist {
        Allowlist::parse(rules).unwrap()
    }

    #[test]
    fn a_rule_names_a_host_or_every_host_below_one_and_perhaps_a_port() {
        let allow = list(&[
            "crates.io",
            "*.Example.org",
            "registry.test:8443",
            "[::1]:9000",
        ]);
        for (host, port, expected) in [
            ("crates.io", 443, true),
            ("crates.io", 80, true),
            ("CRATES.IO.", 443, true),
            ("crates.io", 8443, false),
            ("static.crates.io", 443, false),
            ("evilcrates.io", 443, false),
            ("crates.io.evil.test", 443, false),
            ("a.example.org", 443, true),
            ("a.b.example.org", 80, true),
            ("example.org", 443, false),
            ("notexample.org", 443, false),
            (".example.org", 443, false),
            ("registry.test", 8443, true),
            ("registry.test", 443, false),
            ("::1", 9000, true),
            ("[::1]", 9000, true),
            ("::1", 443, false),
            ("", 443, false),
        ] {
            assert_eq!(allow.allows(host, port), expected, "{host}:{port}");
        }
        assert!(!Allowlist::default().allows("crates.io", 443));

        for text in [
            "crates.io",
            "*.example.org",
            "registry.test:8443",
            "[::1]:9000",
        ] {
            assert_eq!(Rule::parse(text).unwrap().to_string(), text);
        }
        for text in [
            "",
            "*",
            "*.",
            "a b",
            "http://crates.io",
            "crates.io/path",
            "crates.io:0",
            "crates.io:port",
            "crates.io:99999",
            "*.*.io",
            "a*.io",
            ".io",
            "a..io",
            "-a.io",
            "user@crates.io",
        ] {
            assert!(Rule::parse(text).is_err(), "{text:?} was taken for a host");
        }
    }

    #[test]
    fn a_request_is_a_tunnel_or_a_plain_request_with_the_host_in_its_target() {
        let tunnel = |host: &str, port| {
            Some(Asked::Tunnel {
                host: host.to_owned(),
                port,
            })
        };
        let plain = |host: &str, port| {
            Some(Asked::Plain {
                host: host.to_owned(),
                port,
            })
        };
        for (line, expected) in [
            ("CONNECT crates.io:443 HTTP/1.1", tunnel("crates.io", 443)),
            ("connect [::1]:9000 HTTP/1.0", tunnel("::1", 9000)),
            ("CONNECT crates.io HTTP/1.1", None),
            ("CONNECT crates.io:https HTTP/1.1", None),
            (
                "GET http://example.org/a?b HTTP/1.1",
                plain("example.org", 80),
            ),
            (
                "POST HTTP://example.org:8080 HTTP/1.1",
                plain("example.org", 8080),
            ),
            // The host is what follows the `@`, whatever stands before it.
            (
                "GET http://allowed.test@evil.test/ HTTP/1.1",
                plain("evil.test", 80),
            ),
            (
                "GET http://allowed.test:80@evil.test:81/ HTTP/1.1",
                plain("evil.test", 81),
            ),
            ("GET / HTTP/1.1", None),
            ("GET https://example.org/ HTTP/1.1", None),
            ("GET http:/// HTTP/1.1", None),
            ("GET http://example.org/ HTTP/2", None),
            ("GET http://example.org/ HTTP/1.1 more", None),
            ("", None),
        ] {
            assert_eq!(
                asked(&format!("{line}\r\nHost: other.test\r\n\r\n")),
                expected,
                "{line}"
            );
        }
    }

    /// A server on the loopback interface that answers every connection
    /// with `greeting` and then says back what it is sent.
    fn echo(greeting: &'static str) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                thread::spawn(move || {
                    let _ = stream.write_all(greeting.as_bytes());
                    let mut reader = stream.try_clone().unwrap();
                    let _ = io::copy(&mut reader, &mut stream);
                });
            }
        });
        port
    }

    fn free_port() -> u16 {
        TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
    }

    fn line(reader: &mut impl io::BufRead) -> String {
        let mut text = String::new();
        reader.read_line(&mut text).unwrap();
        text
    }

    #[test]
    fn the_proxy_tunnels_to_an_allowed_host_and_to_no_other() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("proxy.sock");
        let allowed = echo("hello\n");
        let other = echo("never\n");
        let proxy = Proxy::start(&socket, list(&[&format!("127.0.0.1:{allowed}")])).unwrap();

        // An allowed host: the tunnel is the connection.
        let mut client = UnixStream::connect(&socket).unwrap();
        write!(
            client,
            "CONNECT 127.0.0.1:{allowed} HTTP/1.1\r\n\r\nfirst\n"
        )
        .unwrap();
        let mut reader = BufReader::new(client.try_clone().unwrap());
        assert_eq!(line(&mut reader), "HTTP/1.1 200 Connection established\r\n");
        assert_eq!(line(&mut reader), "\r\n");
        assert_eq!(line(&mut reader), "hello\n");
        // What came with the request was passed on, and so is what follows.
        assert_eq!(line(&mut reader), "first\n");
        client.write_all(b"second\n").unwrap();
        assert_eq!(line(&mut reader), "second\n");
        client.shutdown(Shutdown::Write).unwrap();
        assert_eq!(line(&mut reader), "");

        // Any other: refused in words, and never connected to.
        for target in [
            format!("127.0.0.1:{other}"),
            format!("localhost:{allowed}"),
            "crates.io:443".to_owned(),
        ] {
            let mut client = UnixStream::connect(&socket).unwrap();
            write!(
                client,
                "CONNECT {target} HTTP/1.1\r\nHost: 127.0.0.1:{allowed}\r\n\r\n"
            )
            .unwrap();
            let mut answer = String::new();
            client.read_to_string(&mut answer).unwrap();
            assert!(answer.starts_with("HTTP/1.1 403 Forbidden\r\n"), "{answer}");
            assert!(
                answer.ends_with(&format!(
                    "treadmill: {target} is not on the allowlist of this confinement\n"
                )),
                "{answer}"
            );
        }

        // What is no request for a proxy is told so.
        let mut client = UnixStream::connect(&socket).unwrap();
        client.write_all(b"GET / HTTP/1.1\r\n\r\n").unwrap();
        let mut answer = String::new();
        client.read_to_string(&mut answer).unwrap();
        assert!(
            answer.starts_with("HTTP/1.1 400 Bad Request\r\n"),
            "{answer}"
        );

        // An allowed host that is not there.
        drop(proxy);
        assert!(!socket.exists());
        let gone = free_port();
        let _proxy = Proxy::start(&socket, list(&[&format!("127.0.0.1:{gone}")])).unwrap();
        let mut client = UnixStream::connect(&socket).unwrap();
        write!(client, "CONNECT 127.0.0.1:{gone} HTTP/1.1\r\n\r\n").unwrap();
        let mut answer = String::new();
        client.read_to_string(&mut answer).unwrap();
        assert!(
            answer.starts_with("HTTP/1.1 502 Bad Gateway\r\n"),
            "{answer}"
        );
    }

    /// A server on the loopback interface that reads one request, waits a
    /// moment for more, and answers with all it was sent: the request, a
    /// bar, and what came after the request.
    fn answering() -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                thread::spawn(move || {
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut request = String::new();
                    let mut length = 0_usize;
                    loop {
                        let text = line(&mut reader);
                        if let Some(said) = text.strip_prefix("Content-Length: ") {
                            length = said.trim().parse().unwrap();
                        }
                        let last = text == "\r\n" || text.is_empty();
                        request.push_str(&text);
                        if last {
                            break;
                        }
                    }
                    let mut body = vec![0_u8; length];
                    reader.read_exact(&mut body).unwrap();
                    request.push_str(&String::from_utf8_lossy(&body));
                    stream
                        .set_read_timeout(Some(Duration::from_millis(300)))
                        .unwrap();
                    let mut more = Vec::new();
                    let _ = reader.read_to_end(&mut more);
                    let _ = write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{request}|{}",
                        String::from_utf8_lossy(&more)
                    );
                });
            }
        });
        port
    }

    #[test]
    fn a_plain_request_goes_alone_to_an_allowed_host() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("proxy.sock");
        let allowed = answering();
        let _proxy = Proxy::start(&socket, list(&[&format!("127.0.0.1:{allowed}")])).unwrap();
        let answered = "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n";

        // The server is asked for the path, as servers expect, and is told
        // that the connection carries this request alone. What the client
        // said about its connection to the proxy stays with the proxy.
        let request = format!(
            "GET http://127.0.0.1:{allowed}/a HTTP/1.1\r\nHost: 127.0.0.1\r\n\
             Proxy-Connection: keep-alive\r\nconnection: keep-alive\r\n\
             Proxy-Authorization: Basic eA==\r\n\r\n"
        );
        let mut client = UnixStream::connect(&socket).unwrap();
        client.write_all(request.as_bytes()).unwrap();
        let mut answer = String::new();
        client.read_to_string(&mut answer).unwrap();
        assert_eq!(
            answer,
            format!("{answered}GET /a HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n|")
        );

        // A second request on the connection is not passed on, whichever
        // host it names: the first one's host was the one that was
        // checked. The body of the first goes as far as it says it is
        // long, in however many pieces it arrives.
        let mut client = UnixStream::connect(&socket).unwrap();
        write!(
            client,
            "POST http://127.0.0.1:{allowed}/b HTTP/1.1\r\nContent-Length: 5\r\n\r\nab"
        )
        .unwrap();
        client.flush().unwrap();
        thread::sleep(Duration::from_millis(50));
        write!(
            client,
            "cdeGET http://elsewhere.test/second HTTP/1.1\r\nHost: elsewhere.test\r\n\r\n"
        )
        .unwrap();
        let mut answer = String::new();
        client.read_to_string(&mut answer).unwrap();
        assert_eq!(
            answer,
            format!(
                "{answered}POST /b HTTP/1.1\r\nContent-Length: 5\r\nConnection: close\r\n\r\nabcde|"
            )
        );
        let mut client = UnixStream::connect(&socket).unwrap();
        write!(
            client,
            "GET http://127.0.0.1:{allowed}/c HTTP/1.1\r\n\r\nGET http://elsewhere.test/ HTTP/1.1\r\n\r\n"
        )
        .unwrap();
        let mut answer = String::new();
        client.read_to_string(&mut answer).unwrap();
        assert_eq!(
            answer,
            format!("{answered}GET /c HTTP/1.1\r\nConnection: close\r\n\r\n|")
        );

        // A request whose length cannot be told is not passed on at all.
        for lengths in [
            "Content-Length: 1\r\nContent-Length: 2\r\n",
            "Content-Length: 1\r\nTransfer-Encoding: chunked\r\n",
            "Content-Length: +1\r\n",
            "Content-Length: 1\nX: y\r\n",
        ] {
            let mut client = UnixStream::connect(&socket).unwrap();
            write!(
                client,
                "POST http://127.0.0.1:{allowed}/d HTTP/1.1\r\n{lengths}\r\nx"
            )
            .unwrap();
            let mut answer = String::new();
            client.read_to_string(&mut answer).unwrap();
            assert!(
                answer.starts_with("HTTP/1.1 400 Bad Request\r\n"),
                "{lengths:?}: {answer}"
            );
        }
        assert_eq!(
            one_request("PUT http://a.test/e HTTP/1.1\r\ntransfer-encoding: chunked\r\n\r\n"),
            Some((
                "PUT /e HTTP/1.1\r\ntransfer-encoding: chunked\r\nConnection: close\r\n\r\n"
                    .to_owned(),
                Body::Pieces
            ))
        );
        for (line, expected) in [
            ("GET http://a.test HTTP/1.1", "GET / HTTP/1.1"),
            ("GET http://a.test:8080/ HTTP/1.1", "GET / HTTP/1.1"),
            ("GET http://a.test?q=1 HTTP/1.0", "GET /?q=1 HTTP/1.0"),
            (
                "POST HTTP://u@a.test/b/c?d#e HTTP/1.1",
                "POST /b/c?d#e HTTP/1.1",
            ),
        ] {
            assert_eq!(to_the_server(line), expected);
        }

        let mut client = UnixStream::connect(&socket).unwrap();
        write!(
            client,
            "GET http://127.0.0.1:{}/ HTTP/1.1\r\n\r\n",
            free_port()
        )
        .unwrap();
        let mut answer = String::new();
        client.read_to_string(&mut answer).unwrap();
        assert!(answer.starts_with("HTTP/1.1 403 Forbidden\r\n"), "{answer}");

        // A head without an end is cut off.
        let mut client = UnixStream::connect(&socket).unwrap();
        let long = vec![b'a'; MOST_HEAD + 4096];
        let _ = client.write_all(&long);
        let mut answer = String::new();
        let _ = client.read_to_string(&mut answer);
        assert!(answer.starts_with("HTTP/1.1 431 "), "{answer}");
    }

    #[test]
    fn the_bridge_carries_a_connection_on_the_loopback_interface_to_the_socket() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("proxy.sock");
        let allowed = echo("hello\n");
        let _proxy = Proxy::start(&socket, list(&[&format!("127.0.0.1:{allowed}")])).unwrap();
        let port = free_port();
        bridge(&socket, port).unwrap();

        let mut client = TcpStream::connect(("127.0.0.1", port)).unwrap();
        write!(client, "CONNECT 127.0.0.1:{allowed} HTTP/1.1\r\n\r\n").unwrap();
        let mut reader = BufReader::new(client.try_clone().unwrap());
        assert_eq!(line(&mut reader), "HTTP/1.1 200 Connection established\r\n");
        assert_eq!(line(&mut reader), "\r\n");
        assert_eq!(line(&mut reader), "hello\n");
        client.write_all(b"through\n").unwrap();
        assert_eq!(line(&mut reader), "through\n");
        client.shutdown(Shutdown::Write).unwrap();
        assert_eq!(line(&mut reader), "");

        // The port is taken now.
        assert!(bridge(&socket, port).is_err());
    }

    #[test]
    fn the_helper_runs_its_command_with_the_socket_named_and_ends_as_it_ends() {
        let words = |script: &str| -> Vec<OsString> {
            ["/bin/sh", "-c", script, "sh", SOCKET_PLACEHOLDER]
                .into_iter()
                .map(OsString::from)
                .collect()
        };
        // The socket is there while the command runs, and private.
        let dir = tempfile::tempdir().unwrap();
        let noted = dir.path().join("noted");
        let script = format!(
            "test -S \"$1\" && stat -c %a \"$(dirname \"$1\")\" > {0} && echo \"$1\" >> {0}; exit 7",
            noted.display()
        );
        assert_eq!(outside(&["crates.io".to_owned()], &words(&script)), Ok(7));
        let noted = std::fs::read_to_string(&noted).unwrap();
        let (mode, socket) = noted.trim().split_once('\n').unwrap();
        assert_eq!(mode, "700");
        // And gone with its directory afterwards.
        assert!(!Path::new(socket).exists());
        assert!(!Path::new(socket).parent().unwrap().exists());

        assert_eq!(outside(&[], &words("kill -TERM $$")), Ok(128 + 15));

        // What a helper that was stopped left behind goes when the next
        // one starts; what belongs to a process that is there stays.
        let temp = tempfile::tempdir().unwrap();
        let stale = temp.path().join(format!("{DIR_PREFIX}4194999-1"));
        let live = temp
            .path()
            .join(format!("{DIR_PREFIX}{}-1", std::process::id()));
        let unrelated = temp.path().join("treadmill-other-4194999-1");
        for dir in [&stale, &live, &unrelated] {
            std::fs::create_dir(dir).unwrap();
            std::fs::write(dir.join("proxy.sock"), "").unwrap();
        }
        sweep(temp.path());
        assert!(!stale.exists());
        assert!(live.exists());
        assert!(unrelated.exists());
        assert!(outside(&["not a host".to_owned()], &words("exit 0")).is_err());
        assert!(outside(&[], &[]).is_err());
        assert!(
            outside(&[], &["/no/such/program".into()])
                .unwrap_err()
                .contains("cannot start /no/such/program")
        );
        for name in ["HTTPS_PROXY", "http_proxy", "ALL_PROXY"] {
            assert!(
                proxy_environment()
                    .iter()
                    .any(|(known, value)| known == name && value == "http://127.0.0.1:3128")
            );
        }
        assert!(
            proxy_environment()
                .iter()
                .any(|(known, value)| known == "NO_PROXY" && value.is_empty())
        );
    }
}
