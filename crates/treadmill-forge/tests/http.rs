//! The transport that runs `curl`, against a server on this machine.
//!
//! The server speaks just enough HTTP to take one request per connection
//! and give back what the test prepared. What it shows is that a request
//! reaches the wire as it was made, that an answer comes back as it was
//! given, and that every way a request can go wrong ends, and ends with an
//! error that says what happened.

#![allow(clippy::unwrap_used, reason = "test code")]

use std::fs;
use std::io::{Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::process::Command;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use treadmill_forge::ForgeError;
use treadmill_forge::http::{CurlOptions, CurlTransport, Method, Request, Secret, Transport};
use treadmill_proc::Cancel;

/// A token made at run time, so that nothing in this file has the shape of
/// a credential.
fn token() -> String {
    ["Bearer", "stand-in", "0123456789"].join(" ")
}

/// Reads one request: the head, and as much content as it announces.
fn read_request(stream: &mut TcpStream) -> String {
    let mut bytes = Vec::new();
    let mut buffer = [0_u8; 4096];
    let head_end = loop {
        if let Some(at) = bytes.windows(4).position(|window| window == b"\r\n\r\n") {
            break at + 4;
        }
        let count = stream.read(&mut buffer).unwrap();
        if count == 0 {
            return String::from_utf8_lossy(&bytes).into_owned();
        }
        bytes.extend_from_slice(&buffer[..count]);
    };
    let head = String::from_utf8_lossy(&bytes[..head_end]).to_ascii_lowercase();
    let length: usize = head
        .lines()
        .find_map(|line| line.strip_prefix("content-length:"))
        .map_or(0, |value| value.trim().parse().unwrap());
    while bytes.len() < head_end + length {
        let count = stream.read(&mut buffer).unwrap();
        if count == 0 {
            break;
        }
        bytes.extend_from_slice(&buffer[..count]);
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

/// A server that answers one connection with each of `answers`, in order,
/// waiting `delay` before it does. Joining it gives the requests it got.
fn serve(answers: Vec<String>, delay: Duration) -> (String, JoinHandle<Vec<String>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    let handle = thread::spawn(move || {
        let mut requests = Vec::new();
        for answer in answers {
            let (mut stream, _) = listener.accept().unwrap();
            requests.push(read_request(&mut stream));
            thread::sleep(delay);
            // The other side may be gone by now, which is the point of
            // some tests.
            let _ = stream.write_all(answer.as_bytes());
        }
        requests
    });
    (address, handle)
}

fn answer(status: &str, headers: &[&str], body: &str) -> String {
    let mut text = format!("HTTP/1.1 {status}\r\nConnection: close\r\n");
    for header in headers {
        text.push_str(header);
        text.push_str("\r\n");
    }
    text.push_str(&format!("Content-Length: {}\r\n\r\n{body}", body.len()));
    text
}

fn transport(scratch: &Path) -> CurlTransport {
    CurlTransport::new(CurlOptions::new(scratch), Cancel::new())
}

fn get(url: String) -> Request {
    Request {
        method: Method::Get,
        url,
        headers: vec![("Accept".to_owned(), "application/json".to_owned())],
        authorization: Some(Secret::new(token())),
        body: None,
    }
}

fn leftovers(scratch: &Path) -> Vec<String> {
    fs::read_dir(scratch)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect()
}

#[test]
fn a_request_arrives_as_it_was_made_and_the_answer_comes_back() {
    let dir = tempfile::tempdir().unwrap();
    let body = r#"{"title":"say \"hi\" \\ 안녕","draft":true}"#;
    let (address, server) = serve(
        vec![answer(
            "201 Created",
            &[
                "Content-Type: application/json",
                "X-RateLimit-Remaining: 59",
            ],
            r#"{"number":7}"#,
        )],
        Duration::ZERO,
    );
    let request = Request {
        method: Method::Post,
        url: format!("{address}/repos/acme/widgets/pulls?per_page=1&head=acme%3Atopic"),
        headers: vec![
            (
                "Accept".to_owned(),
                "application/vnd.github+json".to_owned(),
            ),
            ("X-Note".to_owned(), r#"say "hi" \ bye"#.to_owned()),
            ("Content-Type".to_owned(), "application/json".to_owned()),
        ],
        authorization: Some(Secret::new(token())),
        body: Some(body.as_bytes().to_vec()),
    };
    let response = transport(dir.path()).send(&request).unwrap();
    assert_eq!(response.status, 201);
    assert_eq!(response.header("content-type"), Some("application/json"));
    assert_eq!(response.header("x-ratelimit-remaining"), Some("59"));
    assert_eq!(response.header("x-missing"), None);
    assert_eq!(response.body, br#"{"number":7}"#);

    let requests = server.join().unwrap();
    let got = &requests[0];
    assert!(
        got.starts_with("POST /repos/acme/widgets/pulls?per_page=1&head=acme%3Atopic HTTP/1.1\r\n"),
        "{got}"
    );
    assert!(
        got.contains("\r\nAccept: application/vnd.github+json\r\n"),
        "{got}"
    );
    assert!(got.contains("\r\nX-Note: say \"hi\" \\ bye\r\n"), "{got}");
    assert!(
        got.contains(&format!("\r\nAuthorization: {}\r\n", token())),
        "{got}"
    );
    assert!(got.ends_with(&format!("\r\n\r\n{body}")), "{got}");

    // Nothing of the request stays behind.
    assert_eq!(leftovers(dir.path()), Vec::<String>::new());
}

#[test]
fn every_method_reaches_the_wire() {
    let dir = tempfile::tempdir().unwrap();
    let methods = [
        (Method::Get, "GET"),
        (Method::Post, "POST"),
        (Method::Patch, "PATCH"),
        (Method::Put, "PUT"),
        (Method::Delete, "DELETE"),
    ];
    let (address, server) = serve(
        methods
            .iter()
            .map(|_| answer("200 OK", &[], "{}"))
            .collect(),
        Duration::ZERO,
    );
    let transport = transport(dir.path());
    for (method, _) in methods {
        let mut request = get(format!("{address}/x"));
        request.method = method;
        if !matches!(method, Method::Get | Method::Delete) {
            request.body = Some(b"{}".to_vec());
        }
        assert_eq!(transport.send(&request).unwrap().status, 200);
    }
    let requests = server.join().unwrap();
    for ((_, word), got) in methods.iter().zip(&requests) {
        assert!(got.starts_with(&format!("{word} /x HTTP/1.1\r\n")), "{got}");
    }
}

#[test]
fn a_refusal_is_an_answer_and_an_empty_answer_is_one_too() {
    let dir = tempfile::tempdir().unwrap();
    let (address, server) = serve(
        vec![
            answer("404 Not Found", &[], r#"{"message":"Not Found"}"#),
            "HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n".to_owned(),
            answer("500 Internal Server Error", &[], "oops"),
        ],
        Duration::ZERO,
    );
    let transport = transport(dir.path());
    let not_found = transport.send(&get(format!("{address}/a"))).unwrap();
    assert_eq!(not_found.status, 404);
    assert_eq!(not_found.body, br#"{"message":"Not Found"}"#);
    let empty = transport.send(&get(format!("{address}/b"))).unwrap();
    assert_eq!(empty.status, 204);
    assert!(empty.body.is_empty());
    assert_eq!(
        transport.send(&get(format!("{address}/c"))).unwrap().status,
        500
    );
    server.join().unwrap();
}

#[test]
fn a_redirect_is_not_followed() {
    let dir = tempfile::tempdir().unwrap();
    let (elsewhere, other) = serve(Vec::new(), Duration::ZERO);
    let (address, server) = serve(
        vec![answer(
            "302 Found",
            &[&format!("Location: {elsewhere}/taken")],
            "",
        )],
        Duration::ZERO,
    );
    let response = transport(dir.path())
        .send(&get(format!("{address}/moved")))
        .unwrap();
    assert_eq!(response.status, 302);
    assert_eq!(
        response.header("location"),
        Some(format!("{elsewhere}/taken").as_str())
    );
    assert_eq!(server.join().unwrap().len(), 1);
    // The credential did not travel on.
    assert!(other.join().unwrap().is_empty());
}

#[test]
fn nobody_listening_is_an_error_that_says_so() {
    let dir = tempfile::tempdir().unwrap();
    let address = {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        format!("http://{}", listener.local_addr().unwrap())
    };
    let error = transport(dir.path())
        .send(&get(format!("{address}/x")))
        .unwrap_err();
    assert!(
        matches!(&error, ForgeError::Unreachable { reason } if reason.contains("curl ended with code 7")),
        "{error}"
    );
    assert!(!error.is_interruption());
    assert!(!error.to_string().contains(&token()));
    assert_eq!(leftovers(dir.path()), Vec::<String>::new());
}

#[test]
fn a_server_that_does_not_answer_is_given_up_on() {
    let dir = tempfile::tempdir().unwrap();
    let (address, server) = serve(vec![answer("200 OK", &[], "late")], Duration::from_secs(4));
    let mut options = CurlOptions::new(dir.path());
    options.timeout = Duration::from_secs(1);
    let started = Instant::now();
    let error = CurlTransport::new(options, Cancel::new())
        .send(&get(format!("{address}/slow")))
        .unwrap_err();
    assert!(
        matches!(&error, ForgeError::Unreachable { reason } if reason.contains("curl ended with code 28")),
        "{error}"
    );
    assert!(started.elapsed() < Duration::from_secs(4));
    server.join().unwrap();
}

#[test]
fn a_request_in_flight_ends_when_the_engine_is_asked_to_stop() {
    let dir = tempfile::tempdir().unwrap();
    let (address, server) = serve(vec![answer("200 OK", &[], "late")], Duration::from_secs(3));
    let cancel = Cancel::new();
    let stopper = {
        let cancel = cancel.clone();
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(400));
            cancel.cancel();
        })
    };
    let started = Instant::now();
    let error = CurlTransport::new(CurlOptions::new(dir.path()), cancel)
        .send(&get(format!("{address}/slow")))
        .unwrap_err();
    assert!(matches!(error, ForgeError::Interrupted), "{error}");
    assert!(error.is_interruption());
    assert!(started.elapsed() < Duration::from_secs(3));
    stopper.join().unwrap();
    server.join().unwrap();
    assert_eq!(leftovers(dir.path()), Vec::<String>::new());
}

#[test]
fn an_answer_that_is_too_long_is_not_taken() {
    let dir = tempfile::tempdir().unwrap();
    let (address, server) = serve(
        vec![answer("200 OK", &[], &"x".repeat(5000))],
        Duration::ZERO,
    );
    let mut options = CurlOptions::new(dir.path());
    options.max_response_bytes = 1000;
    let error = CurlTransport::new(options, Cancel::new())
        .send(&get(format!("{address}/big")))
        .unwrap_err();
    assert!(matches!(error, ForgeError::Unreachable { .. }), "{error}");
    server.join().unwrap();
}

#[test]
fn a_program_that_is_not_there_is_an_error_that_names_it() {
    let dir = tempfile::tempdir().unwrap();
    let mut options = CurlOptions::new(dir.path().join("scratch"));
    options.program = dir.path().join("no-such-curl").into();
    let error = CurlTransport::new(options, Cancel::new())
        .send(&get("https://forge.example/x".to_owned()))
        .unwrap_err();
    assert!(
        matches!(&error, ForgeError::Unreachable { reason } if reason.contains("no-such-curl")),
        "{error}"
    );
}

fn script(path: &Path, text: &str) {
    fs::write(path, text).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn the_credential_is_handed_over_out_of_sight() {
    let dir = tempfile::tempdir().unwrap();
    let record = dir.path().join("record");
    fs::create_dir(&record).unwrap();
    // A stand-in for curl that writes down how it was called.
    let program = dir.path().join("curl");
    script(
        &program,
        &format!(
            "#!/bin/sh\nrecord={record}\nprintf '%s\\n' \"$@\" > \"$record/args\"\nenv > \
             \"$record/env\"\ncat > \"$record/config\"\nwhile [ $# -gt 0 ]; do\n  case \"$1\" in\n    --output) out=$2; \
             shift ;;\n    --dump-header) headers=$2; shift ;;\n  esac\n  shift\ndone\nstat -c %a \
             \"${{out%.answer}}.body\" > \"$record/mode\"\ncat \"${{out%.answer}}.body\" > \
             \"$record/body\"\nprintf 'HTTP/1.1 200 OK\\r\\nContent-Type: text/plain\\r\\n\\r\\n' \
             > \"$headers\"\nprintf hello > \"$out\"\nprintf 200\n",
            record = record.display()
        ),
    );
    let scratch = dir.path().join("scratch");
    let mut options = CurlOptions::new(&scratch);
    options.program = program.into();
    let mut request = get("https://forge.example/repos/acme/widgets".to_owned());
    request.method = Method::Patch;
    request.body = Some(b"{\"state\":\"closed\"}".to_vec());
    let response = CurlTransport::new(options, Cancel::new())
        .send(&request)
        .unwrap();
    assert_eq!(response.status, 200);
    assert_eq!(response.body, b"hello");
    assert_eq!(response.header("content-type"), Some("text/plain"));

    let read = |name: &str| fs::read_to_string(record.join(name)).unwrap();
    let args = read("args");
    // Not in the argument list, which anybody on the machine can read.
    assert!(!args.contains("stand-in"), "{args}");
    assert!(!args.contains("forge.example"), "{args}");
    // Not in the environment either, which every process of the same user
    // can read.
    let environment = read("env");
    assert!(!environment.contains("stand-in"), "{environment}");
    assert!(!environment.contains("forge.example"), "{environment}");
    let args: Vec<&str> = args.lines().collect();
    assert_eq!(
        &args[..3],
        ["-q", "--config", "-"],
        "no .curlrc, and the request from stdin"
    );
    assert!(args.contains(&"--globoff"));
    assert!(args.windows(2).any(|pair| pair == ["--proto", "=https"]));
    assert!(!args.contains(&"--location") && !args.contains(&"-L"));
    assert!(
        !args.contains(&"--noproxy"),
        "only a server on this machine skips the proxy"
    );

    let config = read("config");
    assert_eq!(
        config,
        format!(
            "url = \"https://forge.example/repos/acme/widgets\"\nrequest = \"PATCH\"\nheader = \
             \"Accept: application/json\"\nheader = \"Authorization: {}\"\ndata-binary = \
             \"@{}\"\n",
            token(),
            scratch
                .join(format!("http-{}-0.body", std::process::id()))
                .display()
        )
    );
    assert_eq!(read("body"), "{\"state\":\"closed\"}");
    assert_eq!(read("mode").trim(), "600");
    assert_eq!(leftovers(&scratch), Vec::<String>::new());
}

#[test]
fn an_answer_on_its_way_is_for_its_owner_only() {
    let dir = tempfile::tempdir().unwrap();
    let scratch = dir.path().join("scratch");
    let seen = dir.path().join("seen");
    // The real curl, and then a look at what it wrote before it is read.
    let program = dir.path().join("curl");
    script(
        &program,
        &format!(
            "#!/bin/sh\ncurl \"$@\"\ncode=$?\nstat -c %a . ./http-*.* >'{}'\nexit $code\n",
            seen.display()
        ),
    );
    let (address, server) = serve(vec![answer("200 OK", &[], "{}")], Duration::ZERO);
    let mut options = CurlOptions::new(&scratch);
    options.program = program.into();
    let response = CurlTransport::new(options, Cancel::new())
        .send(&get(format!("{address}/x")))
        .unwrap();
    assert_eq!(response.body, b"{}");
    server.join().unwrap();
    let seen = fs::read_to_string(seen).unwrap();
    // The directory, the answer, the headers, and curl's own output.
    assert_eq!(
        seen.lines().collect::<Vec<_>>(),
        ["700", "600", "600", "600", "600"]
    );
}

#[test]
fn a_curlrc_has_no_say() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    fs::create_dir(&home).unwrap();
    fs::write(home.join(".curlrc"), "header = \"X-Injected: yes\"\n").unwrap();
    // curl looks for its configuration below CURL_HOME first.
    let program = dir.path().join("curl");
    script(
        &program,
        &format!("#!/bin/sh\nCURL_HOME={} exec curl \"$@\"\n", home.display()),
    );
    let (address, server) = serve(
        vec![answer("200 OK", &[], "{}"), answer("200 OK", &[], "{}")],
        Duration::ZERO,
    );

    // Run plainly, the file is read: the test would notice if it were not.
    let plain = Command::new(&program)
        .args(["--silent", "--noproxy", "*", &format!("{address}/plain")])
        .output()
        .unwrap();
    assert!(plain.status.success());

    let mut options = CurlOptions::new(dir.path().join("scratch"));
    options.program = program.into();
    let response = CurlTransport::new(options, Cancel::new())
        .send(&get(format!("{address}/engine")))
        .unwrap();
    assert_eq!(response.status, 200);

    let requests = server.join().unwrap();
    assert!(requests[0].contains("X-Injected: yes"), "{}", requests[0]);
    assert!(!requests[1].contains("X-Injected"), "{}", requests[1]);
}

#[test]
fn a_request_that_cannot_be_sent_starts_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let scratch = dir.path().join("scratch");
    let transport = transport(&scratch);
    for url in [
        "http://forge.example/x",
        "file:///etc/passwd",
        "https://forge.example/a b",
    ] {
        let error = transport.send(&get(url.to_owned())).unwrap_err();
        assert!(
            matches!(error, ForgeError::InvalidRequest(_)),
            "{url}: {error}"
        );
    }
    assert_eq!(leftovers(&scratch), Vec::<String>::new());
}
