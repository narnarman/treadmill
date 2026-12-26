//! Requests to the web interface of a forge.
//!
//! A forge that is a service is asked over HTTPS. [`Transport`] is the
//! one operation that takes: send a request, get the answer. The forge
//! implementations are written against it, which is what lets their tests
//! put recorded answers in the place of the network.
//!
//! [`CurlTransport`] is the implementation that reaches the network. It runs
//! the system's `curl` as a supervised child process, the way this engine
//! runs `git`:
//!
//! * TLS, the certificate store, proxies and the system's cryptographic
//!   policy are what the machine's administrator set up, and are kept up to
//!   date with the system and not with this program.
//! * A request that hangs is ended by the same supervisor that ends a
//!   hanging test suite, and a request in flight is ended at once when the
//!   engine is asked to stop.
//!
//! # Where the credential goes
//!
//! The request, with its `Authorization` header, reaches `curl` through its
//! standard input (`--config -`) from memory. It is never part of the
//! argument list, which every user of the machine can read, and never
//! written to a file. `curl` is started with `-q`, so that no `.curlrc`
//! gets a say in where a request with a credential goes, and it follows no
//! redirect.

use std::ffi::OsString;
use std::fmt::{self, Write as _};
use std::fs::{self, File};
use std::io::{Read as _, Write as _};
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use treadmill_proc::{Cancel, Capture, End, Env, Input, Limits, MAX_INPUT_BYTES, Spec, Stdin};

use crate::ForgeError;

/// A text that is not to be shown: a token. Printing one with `{:?}` shows
/// that it is there and nothing more.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    /// Wraps the text.
    #[must_use]
    pub fn new(text: impl Into<String>) -> Self {
        Self(text.into())
    }

    /// The text itself. Whoever calls this answers for where it goes.
    #[must_use]
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(<hidden>)")
    }
}

/// What a request asks the server to do.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Method {
    /// Read.
    Get,
    /// Create.
    Post,
    /// Change part of.
    Patch,
    /// Put in place.
    Put,
    /// Remove.
    Delete,
}

impl Method {
    /// The word on the wire.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::Post => "POST",
            Self::Patch => "PATCH",
            Self::Put => "PUT",
            Self::Delete => "DELETE",
        }
    }
}

/// One request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Request {
    /// What to do.
    pub method: Method,
    /// The whole address, `https://…`.
    pub url: String,
    /// Header lines as name and value, without the credential.
    pub headers: Vec<(String, String)>,
    /// The value of the `Authorization` header, when the request carries a
    /// credential.
    pub authorization: Option<Secret>,
    /// What is sent along.
    pub body: Option<Vec<u8>>,
}

/// The answer to a request. Any status is an answer: whether `404` is a
/// failure is for the caller to say.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Response {
    /// The status code.
    pub status: u16,
    /// The header lines, names in lower case.
    pub headers: Vec<(String, String)>,
    /// The content.
    pub body: Vec<u8>,
}

impl Response {
    /// The value of a header. `name` is given in lower case.
    #[must_use]
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(header, _)| header == name)
            .map(|(_, value)| value.as_str())
    }
}

/// Sends requests.
pub trait Transport: Send + Sync {
    /// Sends one request and waits for the answer.
    ///
    /// # Errors
    ///
    /// Returns [`ForgeError::Unreachable`] when no answer came,
    /// [`ForgeError::Interrupted`] when the engine was asked to stop
    /// meanwhile, and [`ForgeError::InvalidRequest`] for a request that
    /// cannot be sent as it is.
    fn send(&self, request: &Request) -> Result<Response, ForgeError>;
}

/// How [`CurlTransport`] runs `curl`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CurlOptions {
    /// The program. Looked up in `PATH` when it has no slash.
    pub program: OsString,
    /// A directory for the files of requests in flight. Created when
    /// missing, readable by its owner only.
    pub scratch: PathBuf,
    /// Variables of the engine's environment that `curl` gets to see, on
    /// top of `PATH` and `HOME`. The default names where the proxy and the
    /// certificate store are.
    pub env_allow: Vec<String>,
    /// Longest time to get a connection.
    pub connect_timeout: Duration,
    /// Longest time for a whole request.
    pub timeout: Duration,
    /// Largest answer that is accepted, in bytes.
    pub max_response_bytes: u64,
    /// Longest time without a byte from the server before the request is
    /// given up. `None` leaves only `timeout`. For answers that arrive as a
    /// stream over minutes.
    pub stall: Option<Duration>,
    /// Whether plain `http` is accepted for a server on another machine.
    /// A forge never is asked that way; a model server on one's own network
    /// can be.
    pub plain_http: bool,
}

/// Variables that say how this machine reaches the network.
pub const NETWORK_ENVIRONMENT: &[&str] = &[
    "HTTPS_PROXY",
    "https_proxy",
    "ALL_PROXY",
    "all_proxy",
    "NO_PROXY",
    "no_proxy",
    "CURL_CA_BUNDLE",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
];

impl CurlOptions {
    /// The defaults, with the files of requests in flight below `scratch`.
    #[must_use]
    pub fn new(scratch: impl Into<PathBuf>) -> Self {
        Self {
            program: "curl".into(),
            scratch: scratch.into(),
            env_allow: NETWORK_ENVIRONMENT
                .iter()
                .map(|name| (*name).to_owned())
                .collect(),
            connect_timeout: Duration::from_secs(20),
            timeout: Duration::from_secs(60),
            max_response_bytes: 8 * 1024 * 1024,
            stall: None,
            plain_http: false,
        }
    }
}

/// Sends requests by running `curl`. See the module documentation.
#[derive(Debug)]
pub struct CurlTransport {
    options: CurlOptions,
    cancel: Cancel,
    serial: AtomicU64,
}

/// Whether `url` is plain HTTP to this machine itself, which is allowed
/// for a stand-in server in a test and for nothing else.
///
/// The part before the path has to be one of three hosts and, at most, a
/// port in digits. Anything else there is refused and not interpreted: an
/// address with a user in it can name one host to the eye and another to
/// the program that connects.
fn is_loopback_http(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("http://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let (known, port) = if let Some(bracketed) = authority.strip_prefix('[') {
        let Some((host, port)) = bracketed.split_once(']') else {
            return false;
        };
        (host == "::1", port)
    } else {
        let (host, port) = match authority.find(':') {
            Some(at) => authority.split_at(at),
            None => (authority, ""),
        };
        (matches!(host, "127.0.0.1" | "localhost"), port)
    };
    let port_is_plain = port.is_empty()
        || port.strip_prefix(':').is_some_and(|digits| {
            !digits.is_empty() && digits.bytes().all(|digit| digit.is_ascii_digit())
        });
    known && port_is_plain
}

/// Whether `name` can be the name of a header.
fn is_header_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

/// A parameter in `curl`'s configuration syntax: in double quotes, with the
/// two characters that mean something inside them escaped.
fn quoted(out: &mut String, key: &str, value: &str) {
    out.push_str(key);
    out.push_str(" = \"");
    for character in value.chars() {
        if matches!(character, '\\' | '"') {
            out.push('\\');
        }
        out.push(character);
    }
    out.push_str("\"\n");
}

fn invalid(what: impl Into<String>) -> ForgeError {
    ForgeError::InvalidRequest(what.into())
}

/// The text `curl` reads as its configuration for one request.
///
/// Everything in it comes from a value: nothing here can add an option of
/// its own, because a value with a control character is refused and the two
/// characters that end or bend a quoted parameter are escaped.
fn configuration(
    request: &Request,
    body_file: Option<&Path>,
    plain_http: bool,
) -> Result<String, ForgeError> {
    let plain = |text: &str| !text.chars().any(char::is_control);
    let url = &request.url;
    let allowed = url.starts_with("https://")
        || is_loopback_http(url)
        || (plain_http && url.starts_with("http://") && !url.contains('@'));
    if !allowed {
        return Err(invalid(
            "a request goes over https; plain http is accepted for this machine itself, and \
             for another one only where the configuration allows it",
        ));
    }
    if !plain(url) || url.chars().any(char::is_whitespace) {
        return Err(invalid(
            "the address of a request has a space or a control character in it",
        ));
    }

    let mut text = String::new();
    quoted(&mut text, "url", url);
    quoted(&mut text, "request", request.method.as_str());
    for (name, value) in &request.headers {
        if !is_header_name(name) || !plain(value) {
            return Err(invalid(format!(
                "the header {name:?} cannot be sent as it is"
            )));
        }
        quoted(&mut text, "header", &format!("{name}: {value}"));
    }
    if let Some(secret) = &request.authorization {
        if !plain(secret.expose()) || secret.expose().is_empty() {
            return Err(invalid(
                "the credential is empty or has a control character in it",
            ));
        }
        quoted(
            &mut text,
            "header",
            &format!("Authorization: {}", secret.expose()),
        );
    }
    if let Some(path) = body_file {
        let Some(path) = path.to_str().filter(|path| plain(path)) else {
            return Err(invalid(
                "the directory for requests in flight has a name that cannot be written down",
            ));
        };
        quoted(&mut text, "data-binary", &format!("@{path}"));
    }
    if text.len() > MAX_INPUT_BYTES {
        return Err(invalid(format!(
            "the request has {} bytes of address and headers, and {MAX_INPUT_BYTES} is the most \
             that can be handed to curl",
            text.len()
        )));
    }
    Ok(text)
}

/// The status line and headers of the last answer in what `curl` wrote
/// with `--dump-header`. A proxy's answer to `CONNECT` comes before it.
fn last_header_block(dump: &str) -> Vec<(String, String)> {
    let mut headers = Vec::new();
    for line in dump.lines() {
        if line.starts_with("HTTP/") {
            headers.clear();
        } else if let Some((name, value)) = line.split_once(':') {
            headers.push((name.trim().to_ascii_lowercase(), value.trim().to_owned()));
        }
    }
    headers
}

/// The first line of what a program said on its standard error, shortened.
fn first_line(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let line = text.lines().find(|line| !line.trim().is_empty());
    let mut line = line.unwrap_or("it gave no reason").trim().to_owned();
    if line.len() > 300 {
        let mut end = 300;
        while !line.is_char_boundary(end) {
            end -= 1;
        }
        line.truncate(end);
    }
    line
}

impl CurlTransport {
    /// A transport that ends a request in flight when `cancel` is set.
    #[must_use]
    pub const fn new(options: CurlOptions, cancel: Cancel) -> Self {
        Self {
            options,
            cancel,
            serial: AtomicU64::new(0),
        }
    }

    fn unreachable(reason: impl Into<String>) -> ForgeError {
        ForgeError::Unreachable {
            reason: reason.into(),
        }
    }

    fn io(what: &'static str, path: &Path) -> impl FnOnce(std::io::Error) -> ForgeError {
        let path = path.to_owned();
        move |source| ForgeError::Io { what, path, source }
    }

    /// Reads at most `max + 1` bytes of a file, so that a file that is too
    /// long can be told from one that is not.
    fn read_capped(path: &Path, max: u64) -> Result<Vec<u8>, ForgeError> {
        let mut bytes = Vec::new();
        File::open(path)
            .and_then(|file| file.take(max.saturating_add(1)).read_to_end(&mut bytes))
            .map_err(Self::io("cannot read", path))?;
        Ok(bytes)
    }

    fn run(&self, request: &Request, files: &Files) -> Result<Response, ForgeError> {
        let options = &self.options;
        let body_file = match &request.body {
            None => None,
            Some(body) => {
                // Not secret, and still nobody else's business.
                fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(&files.body)
                    .and_then(|mut file| file.write_all(body))
                    .map_err(Self::io("cannot write", &files.body))?;
                Some(files.body.as_path())
            }
        };
        // curl writes into files that are there already with the
        // permissions they have; it would make its own for all to read.
        for path in [&files.answer, &files.headers] {
            fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(path)
                .map_err(Self::io("cannot write", path))?;
        }
        let input = Input::new(configuration(request, body_file, options.plain_http)?);

        let scheme = if request.url.starts_with("https://") {
            "=https"
        } else {
            "=http"
        };
        let seconds = |duration: Duration| duration.as_secs().max(1).to_string();
        let mut args: Vec<OsString> = vec![
            // First, or curl reads a .curlrc before it gets here.
            "-q".into(),
            "--config".into(),
            "-".into(),
            "--silent".into(),
            "--show-error".into(),
            // Brackets and braces in an address are characters, not patterns.
            "--globoff".into(),
            "--proto".into(),
            scheme.into(),
            "--connect-timeout".into(),
            seconds(options.connect_timeout).into(),
            "--max-time".into(),
            seconds(options.timeout).into(),
            "--max-filesize".into(),
            options.max_response_bytes.to_string().into(),
            "--output".into(),
            files.answer.clone().into(),
            "--dump-header".into(),
            files.headers.clone().into(),
            "--write-out".into(),
            "%{http_code}".into(),
        ];
        if is_loopback_http(&request.url) {
            // A server on this machine is not behind the proxy.
            args.extend(["--noproxy".into(), "*".into()]);
        }
        if let Some(stall) = options.stall {
            // Fewer than one byte a second for this long ends the request.
            args.extend([
                "--speed-limit".into(),
                "1".into(),
                "--speed-time".into(),
                seconds(stall).into(),
            ]);
        }

        let mut inherit: Vec<OsString> = vec!["PATH".into(), "HOME".into()];
        inherit.extend(options.env_allow.iter().map(OsString::from));
        let spec = Spec {
            program: options.program.clone(),
            args,
            cwd: Some(options.scratch.clone()),
            stdin: Stdin::Text(input),
            env: Env {
                inherit,
                set: vec![("LC_ALL".into(), "C".into())],
            },
            limits: Limits {
                // curl ends itself at its own limit; this one is for a curl
                // that does not.
                timeout: options.timeout + Duration::from_secs(15),
                idle_timeout: None,
                max_output_bytes: Some(1024 * 1024),
                term_grace: Duration::from_secs(2),
                drain_timeout: Duration::from_secs(2),
            },
            capture: Capture {
                stdout: files.stdout.clone(),
                stderr: files.stderr.clone(),
                max_bytes: 64 * 1024,
            },
            confinement: None,
        };

        let outcome = treadmill_proc::run(&spec, &self.cancel).map_err(|error| {
            Self::unreachable(format!(
                "{} could not be run: {error}",
                options.program.to_string_lossy()
            ))
        })?;
        let said = || first_line(&fs::read(&files.stderr).unwrap_or_default());
        match outcome.end {
            End::Exited { code: 0 } => {}
            End::Cancelled => return Err(ForgeError::Interrupted),
            End::Exited { code } => {
                return Err(Self::unreachable(format!(
                    "curl ended with code {code}: {}",
                    said()
                )));
            }
            End::TimedOut | End::Stalled => {
                return Err(Self::unreachable("the request took too long"));
            }
            End::Signaled { signal } => {
                return Err(Self::unreachable(format!(
                    "curl was ended by signal {signal}"
                )));
            }
            End::OutputLimit => {
                return Err(Self::unreachable("curl would not stop writing"));
            }
        }

        let code = fs::read(&files.stdout).map_err(Self::io("cannot read", &files.stdout))?;
        let status = std::str::from_utf8(&code)
            .ok()
            .and_then(|text| text.trim().parse::<u16>().ok())
            .filter(|status| (100..600).contains(status))
            .ok_or_else(|| Self::unreachable("curl reported no status for the answer"))?;
        let dump = Self::read_capped(&files.headers, 1024 * 1024)?;
        let headers = last_header_block(&String::from_utf8_lossy(&dump));
        let body = Self::read_capped(&files.answer, options.max_response_bytes)?;
        if body.len() as u64 > options.max_response_bytes {
            return Err(Self::unreachable(format!(
                "the answer is longer than the {} bytes that are accepted",
                options.max_response_bytes
            )));
        }
        Ok(Response {
            status,
            headers,
            body,
        })
    }
}

/// The files of one request.
struct Files {
    body: PathBuf,
    answer: PathBuf,
    headers: PathBuf,
    stdout: PathBuf,
    stderr: PathBuf,
}

impl Files {
    fn all(&self) -> [&Path; 5] {
        [
            &self.body,
            &self.answer,
            &self.headers,
            &self.stdout,
            &self.stderr,
        ]
    }
}

impl Transport for CurlTransport {
    fn send(&self, request: &Request) -> Result<Response, ForgeError> {
        let scratch = &self.options.scratch;
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(scratch)
            .map_err(Self::io("cannot create", scratch))?;
        let serial = self.serial.fetch_add(1, Ordering::Relaxed);
        let file = |part: &str| {
            let mut name = String::new();
            let _ = write!(name, "http-{}-{serial}.{part}", std::process::id());
            scratch.join(name)
        };
        let files = Files {
            body: file("body"),
            answer: file("answer"),
            headers: file("headers"),
            stdout: file("out"),
            stderr: file("err"),
        };
        // What an engine that was killed left under these names.
        for path in files.all() {
            let _ = fs::remove_file(path);
        }
        let result = self.run(request, &files);
        for path in files.all() {
            let _ = fs::remove_file(path);
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn get(url: &str) -> Request {
        Request {
            method: Method::Get,
            url: url.to_owned(),
            headers: vec![("Accept".to_owned(), "application/json".to_owned())],
            authorization: None,
            body: None,
        }
    }

    #[test]
    fn a_secret_does_not_show_when_it_is_printed() {
        let word = ["kept", "to", "itself"].join("-");
        let secret = Secret::new(word.clone());
        assert_eq!(secret.expose(), word);
        let mut request = get("https://forge.example/x");
        request.authorization = Some(secret);
        let printed = format!("{request:?}");
        assert!(!printed.contains(&word), "{printed}");
        assert!(printed.contains("<hidden>"), "{printed}");
        // The text curl reads has it, in one header line, and what is
        // made of that text for the child does not show it either.
        let text = configuration(&request, None, false).unwrap();
        assert_eq!(
            text,
            format!(
                "url = \"https://forge.example/x\"\nrequest = \"GET\"\nheader = \"Accept: \
                 application/json\"\nheader = \"Authorization: {word}\"\n"
            )
        );
        assert!(!format!("{:?}", Input::new(text)).contains(&word));
    }

    #[test]
    fn only_https_leaves_the_machine() {
        for url in [
            "https://api.forge.example/repos/a/b",
            "http://127.0.0.1:8080/x",
            "http://localhost/x",
            "http://[::1]:9/x",
        ] {
            assert!(configuration(&get(url), None, false).is_ok(), "{url}");
        }
        for url in [
            "http://api.forge.example/x",
            "http://127.0.0.1.forge.example/x",
            "http://localhost@forge.example/x",
            "http://127.0.0.1:80@forge.example/x",
            "http://[::1]@forge.example/x",
            "http://[::1].forge.example/x",
            "http://[::1]:9@forge.example/x",
            "http://user@127.0.0.1/x",
            "http://localhost:80x/x",
            "http://localhost:/x",
            "http://[127.0.0.1]/x",
            "http://[::1/x",
            "http://::1/x",
            "file:///etc/passwd",
            "ftp://forge.example/x",
            "forge.example/x",
            "",
        ] {
            let error = configuration(&get(url), None, false).unwrap_err();
            assert!(matches!(error, ForgeError::InvalidRequest(_)), "{url}");
        }
    }

    #[test]
    fn plain_http_to_another_machine_is_sent_only_where_it_is_allowed() {
        let far = "http://192.168.0.7:11434/v1/chat/completions";
        assert!(configuration(&get(far), None, false).is_err());
        assert!(configuration(&get(far), None, true).is_ok());
        // Allowed or not, an address with a user in it is not read, and
        // nothing but http and https is spoken.
        for url in [
            "http://someone@192.168.0.7/x",
            "file:///etc/passwd",
            "ftp://a.example/x",
        ] {
            assert!(configuration(&get(url), None, true).is_err(), "{url}");
        }
    }

    #[test]
    fn a_value_cannot_add_a_line_of_its_own() {
        let with_break = "https://forge.example/x\nheader = \"X: 1\"";
        assert!(configuration(&get(with_break), None, false).is_err());
        assert!(configuration(&get("https://forge.example/a b"), None, false).is_err());

        let mut request = get("https://forge.example/x");
        request.headers = vec![("X-Note".to_owned(), "line\r\nX-Other: 1".to_owned())];
        assert!(configuration(&request, None, false).is_err());
        request.headers = vec![("X Note".to_owned(), "1".to_owned())];
        assert!(configuration(&request, None, false).is_err());
        request.headers = vec![("X-Note:".to_owned(), "1".to_owned())];
        assert!(configuration(&request, None, false).is_err());

        let mut request = get("https://forge.example/x");
        request.authorization = Some(Secret::new("Bearer a\nurl = \"https://other.example\""));
        assert!(configuration(&request, None, false).is_err());
        request.authorization = Some(Secret::new(""));
        assert!(configuration(&request, None, false).is_err());
    }

    #[test]
    fn quotes_and_backslashes_are_escaped() {
        let mut out = String::new();
        quoted(&mut out, "header", r#"X-Note: say "hi" \ bye"#);
        assert_eq!(out, "header = \"X-Note: say \\\"hi\\\" \\\\ bye\"\n");
    }

    #[test]
    fn a_request_too_long_to_hand_over_is_refused() {
        let mut request = get("https://forge.example/x");
        request.headers = vec![("X-Long".to_owned(), "x".repeat(MAX_INPUT_BYTES))];
        let error = configuration(&request, None, false).unwrap_err();
        assert!(error.to_string().contains("4096"), "{error}");
    }

    #[test]
    fn the_headers_of_the_last_answer_are_the_ones_that_count() {
        let dump = "HTTP/1.1 200 Connection established\r\nVia: proxy\r\n\r\nHTTP/2 404 \r\n\
                    Content-Type: application/json\r\nX-RateLimit-Remaining: 12\r\n\r\n";
        let headers = last_header_block(dump);
        assert_eq!(
            headers,
            [
                ("content-type".to_owned(), "application/json".to_owned()),
                ("x-ratelimit-remaining".to_owned(), "12".to_owned()),
            ]
        );
        assert!(last_header_block("").is_empty());
    }

    #[test]
    fn what_a_program_said_is_cut_to_one_short_line() {
        assert_eq!(
            first_line(b"\n  curl: (7) refused  \nmore"),
            "curl: (7) refused"
        );
        assert_eq!(first_line(b""), "it gave no reason");
        assert_eq!(first_line("가".repeat(200).as_bytes()).len(), 300);
    }
}
