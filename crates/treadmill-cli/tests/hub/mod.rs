//! A stand-in for GitHub: a web server on this machine that answers, for
//! one repository, the requests the engine's GitHub forge makes.
//!
//! The pull requests are in memory. The branches are real: the server looks
//! into the bare repository the campaign pushes to, and a merge is a commit
//! it makes there, as GitHub's squash merge is one on GitHub's copy.

use std::collections::VecDeque;
use std::io::{Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;

use serde_json::{Value, json};

pub(crate) struct Pull {
    pub(crate) number: u64,
    pub(crate) head: String,
    pub(crate) base: String,
    pub(crate) title: String,
    pub(crate) open: bool,
    pub(crate) draft: bool,
    pub(crate) merged: Option<String>,
    /// The names of the labels on it.
    pub(crate) labels: Vec<String>,
}

/// The number of the issue a campaign of these tests is steered from. The
/// pull requests are numbered from one, and never get this far.
pub(crate) const CONTROL_ISSUE: u64 = 100;

#[derive(Default)]
pub(crate) struct State {
    pub(crate) pulls: Vec<Pull>,
    /// Comments as the number of the pull request and the text.
    pub(crate) comments: Vec<(u64, String)>,
    /// What the next looks at the checks find: `none`, `pending`,
    /// `success` or `failure`. The last one stays.
    pub(crate) checks: VecDeque<&'static str>,
    /// Every request, as method and path.
    pub(crate) requests: Vec<String>,
    /// A file somebody pushes to the base branch in the moment before the
    /// next merge, as path and content. GitHub does not turn that merge
    /// down: it joins the change with the base branch it finds.
    pub(crate) race: Option<(String, String)>,
    /// The labels on the issue [`CONTROL_ISSUE`], which is always there.
    pub(crate) issue_labels: Vec<String>,
    /// The labels the repository has, in the order they were made.
    pub(crate) repository_labels: Vec<String>,
}

/// The server. It runs until the test process ends.
pub(crate) struct Hub {
    pub(crate) address: String,
    state: Arc<Mutex<State>>,
}

struct Server {
    remote: PathBuf,
    home: PathBuf,
    token: String,
    state: Arc<Mutex<State>>,
}

fn labels_json(names: &[String]) -> Value {
    names.iter().map(|name| json!({"name": name})).collect()
}

fn respond(stream: &mut TcpStream, status: &str, body: &Value) {
    let body = body.to_string();
    let _ = stream.write_all(
        format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nConnection: close\r\n\
             Content-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .as_bytes(),
    );
}

/// Reads one request: the request line, the head in lower case, the body.
fn read_request(stream: &mut TcpStream) -> Option<(String, String, Vec<u8>)> {
    let mut bytes = Vec::new();
    let mut buffer = [0_u8; 8192];
    let head_end = loop {
        if let Some(at) = bytes.windows(4).position(|window| window == b"\r\n\r\n") {
            break at + 4;
        }
        let count = stream.read(&mut buffer).ok()?;
        if count == 0 {
            return None;
        }
        bytes.extend_from_slice(&buffer[..count]);
    };
    let head = String::from_utf8_lossy(&bytes[..head_end]).into_owned();
    let lower = head.to_ascii_lowercase();
    let length: usize = lower
        .lines()
        .find_map(|line| line.strip_prefix("content-length:"))
        .map_or(0, |value| value.trim().parse().unwrap());
    while bytes.len() < head_end + length {
        let count = stream.read(&mut buffer).ok()?;
        if count == 0 {
            break;
        }
        bytes.extend_from_slice(&buffer[..count]);
    }
    let line = head.lines().next()?.to_owned();
    Some((line, lower, bytes[head_end..].to_vec()))
}

impl Server {
    fn git(&self, args: &[&str]) -> Option<String> {
        let output = Command::new("git")
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", &self.home)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            // The server has no working tree. Where it needs an index, to
            // put a tree together, it uses this file.
            .env("GIT_INDEX_FILE", self.home.join("hub-index"))
            .args([
                "-c",
                "user.name=GitHub",
                "-c",
                "user.email=noreply@example.invalid",
            ])
            .arg("--git-dir")
            .arg(&self.remote)
            .args(args)
            .output()
            .unwrap();
        output
            .status
            .success()
            .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
    }

    /// The tree `tree` with one file more in it.
    fn tree_with(&self, tree: &str, path: &str, content: &str) -> String {
        let file = self.home.join("hub-file");
        std::fs::write(&file, content).unwrap();
        let blob = self
            .git(&["hash-object", "-w", file.to_str().unwrap()])
            .unwrap();
        self.git(&["read-tree", tree]).unwrap();
        self.git(&[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("100644,{blob},{path}"),
        ])
        .unwrap();
        self.git(&["write-tree"]).unwrap()
    }

    fn branch(&self, name: &str) -> Option<String> {
        self.git(&[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("refs/heads/{name}"),
        ])
    }

    fn pull_json(&self, pull: &Pull) -> Value {
        json!({
            "number": pull.number,
            "node_id": format!("PR_{}", pull.number),
            "state": if pull.open { "open" } else { "closed" },
            "draft": pull.draft,
            "merged": pull.merged.is_some(),
            "merged_at": pull.merged.as_ref().map(|_| "2026-12-11T00:00:00Z"),
            "merge_commit_sha": pull.merged,
            "html_url": format!("https://github.test/acme/widgets/pull/{}", pull.number),
            "title": pull.title,
            "head": {
                "ref": pull.head,
                "sha": self.branch(&pull.head).unwrap_or_else(|| "0".repeat(40)),
                "repo": {"full_name": "acme/widgets"},
            },
            "base": {"ref": pull.base, "sha": self.branch(&pull.base), "repo": {"full_name": "acme/widgets"}},
            "labels": labels_json(&pull.labels),
        })
    }

    fn handle(&self, stream: &mut TcpStream) {
        let Some((line, head, body)) = read_request(stream) else {
            return;
        };
        let mut words = line.split(' ');
        let (method, target) = (words.next().unwrap(), words.next().unwrap());
        let path = target.split('?').next().unwrap();
        let query = target.split_once('?').map_or("", |(_, query)| query);
        let mut state = self.state.lock().unwrap();
        state.requests.push(format!("{method} {path}"));
        if !head.contains(&format!(
            "authorization: bearer {}",
            self.token.to_ascii_lowercase()
        )) {
            return respond(
                stream,
                "401 Unauthorized",
                &json!({"message": "Bad credentials"}),
            );
        }
        let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
        let not_found = json!({"message": "Not Found"});

        if path == "/graphql" {
            let number: u64 = body["variables"]["id"]
                .as_str()
                .and_then(|id| id.strip_prefix("PR_"))
                .unwrap()
                .parse()
                .unwrap();
            let ready = body["query"]
                .as_str()
                .unwrap()
                .contains("markPullRequestReadyForReview");
            state.pulls[usize::try_from(number).unwrap() - 1].draft = !ready;
            return respond(stream, "200 OK", &json!({"data": {}}));
        }
        let Some(rest) = path.strip_prefix("/repos/acme/widgets") else {
            return respond(stream, "404 Not Found", &not_found);
        };
        let parts: Vec<&str> = rest.split('/').filter(|part| !part.is_empty()).collect();
        let index = |number: &str| number.parse::<usize>().unwrap() - 1;
        match (method, parts.as_slice()) {
            ("GET", []) => respond(
                stream,
                "200 OK",
                &json!({
                    "full_name": "acme/widgets",
                    "archived": false,
                    "allow_squash_merge": true,
                    "permissions": {"push": true, "pull": true},
                }),
            ),
            ("GET", ["pulls"]) => {
                let head = query
                    .split('&')
                    .find_map(|pair| pair.strip_prefix("head=acme%3A"))
                    .unwrap()
                    .replace("%2F", "/");
                let only_open = query.contains("state=open");
                let found: Vec<Value> = state
                    .pulls
                    .iter()
                    .rev()
                    .filter(|pull| pull.head == head && (pull.open || !only_open))
                    .map(|pull| self.pull_json(pull))
                    .collect();
                respond(stream, "200 OK", &Value::Array(found));
            }
            ("POST", ["pulls"]) => {
                let text = |field: &str| body[field].as_str().unwrap().to_owned();
                let pull = Pull {
                    number: state.pulls.len() as u64 + 1,
                    head: text("head"),
                    base: text("base"),
                    title: text("title"),
                    open: true,
                    draft: body["draft"].as_bool().unwrap(),
                    merged: None,
                    labels: Vec::new(),
                };
                let answer = self.pull_json(&pull);
                state.pulls.push(pull);
                respond(stream, "201 Created", &answer);
            }
            ("GET", ["pulls", number]) => match state.pulls.get(index(number)) {
                Some(pull) => respond(stream, "200 OK", &self.pull_json(pull)),
                None => respond(stream, "404 Not Found", &not_found),
            },
            ("PATCH", ["pulls", number]) => {
                let pull = &mut state.pulls[index(number)];
                if body["state"] == "closed" {
                    pull.open = false;
                }
                respond(stream, "200 OK", &self.pull_json(pull));
            }
            ("GET", ["compare", basehead @ ..]) => {
                let basehead = basehead.join("/");
                let (base, head) = basehead.split_once("...").unwrap();
                let count = |range: String| -> u64 {
                    self.git(&["rev-list", "--count", &range])
                        .unwrap()
                        .parse()
                        .unwrap()
                };
                respond(
                    stream,
                    "200 OK",
                    &json!({
                        "ahead_by": count(format!("{base}..{head}")),
                        "behind_by": count(format!("{head}..{base}")),
                        "base_commit": {"sha": self.branch(base)},
                    }),
                );
            }
            ("GET", ["commits", _, "check-runs"]) => {
                let said = if state.checks.len() > 1 {
                    state.checks.pop_front().unwrap()
                } else {
                    state.checks.front().copied().unwrap_or("success")
                };
                let runs = match said {
                    "none" => json!([]),
                    "pending" => {
                        json!([{"name": "ci", "status": "in_progress", "conclusion": null}])
                    }
                    conclusion => {
                        json!([{"name": "ci", "status": "completed", "conclusion": conclusion}])
                    }
                };
                let total = runs.as_array().unwrap().len();
                respond(
                    stream,
                    "200 OK",
                    &json!({"total_count": total, "check_runs": runs}),
                );
            }
            ("GET", ["commits", _, "status"]) => respond(
                stream,
                "200 OK",
                &json!({"state": "pending", "statuses": [], "total_count": 0}),
            ),
            ("PUT", ["pulls", number, "merge"]) => {
                let at = index(number);
                let (head, base) = (state.pulls[at].head.clone(), state.pulls[at].base.clone());
                let sha = body["sha"].as_str().unwrap();
                if self.branch(&head).as_deref() != Some(sha) {
                    return respond(
                        stream,
                        "409 Conflict",
                        &json!({"message": "Head branch was modified. Review and try the merge again."}),
                    );
                }
                let message = format!(
                    "{}\n\n{}",
                    body["commit_title"].as_str().unwrap(),
                    body["commit_message"].as_str().unwrap()
                );
                let mut tree = format!("{sha}^{{tree}}");
                if let Some((path, content)) = state.race.take() {
                    // Somebody's push arrives first. What is merged is the
                    // change joined with it: here, both the files of the
                    // change and the file that was pushed.
                    let base_ref = format!("refs/heads/{base}");
                    let theirs = self.tree_with(&format!("{base_ref}^{{tree}}"), &path, &content);
                    let pushed = self
                        .git(&[
                            "commit-tree",
                            &theirs,
                            "-p",
                            &base_ref,
                            "-m",
                            "Pushed at the wrong moment",
                        ])
                        .unwrap();
                    self.git(&["update-ref", &base_ref, &pushed]).unwrap();
                    tree = self.tree_with(&tree, &path, &content);
                }
                let commit = self
                    .git(&[
                        "commit-tree",
                        &tree,
                        "-p",
                        &format!("refs/heads/{base}"),
                        "-m",
                        &message,
                    ])
                    .unwrap();
                self.git(&["update-ref", &format!("refs/heads/{base}"), &commit])
                    .unwrap();
                state.pulls[at].open = false;
                state.pulls[at].merged = Some(commit.clone());
                respond(stream, "200 OK", &json!({"sha": commit, "merged": true}));
            }
            // A pull request is an issue as well, and says so.
            ("GET", ["issues", number]) => {
                let number: u64 = number.parse().unwrap();
                if number == CONTROL_ISSUE {
                    return respond(
                        stream,
                        "200 OK",
                        &json!({
                            "number": number,
                            "state": "open",
                            "html_url": format!("https://github.test/acme/widgets/issues/{number}"),
                            "labels": labels_json(&state.issue_labels),
                        }),
                    );
                }
                match state.pulls.iter().find(|pull| pull.number == number) {
                    Some(pull) => respond(
                        stream,
                        "200 OK",
                        &json!({
                            "number": number,
                            "state": if pull.open { "open" } else { "closed" },
                            "html_url": format!("https://github.test/acme/widgets/pull/{number}"),
                            "labels": labels_json(&pull.labels),
                            "pull_request": {},
                        }),
                    ),
                    None => respond(stream, "404 Not Found", &not_found),
                }
            }
            // GitHub makes a label that the repository does not have.
            ("POST", ["issues", number, "labels"]) => {
                let number: u64 = number.parse().unwrap();
                let names: Vec<String> = body["labels"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|name| name.as_str().unwrap().to_owned())
                    .collect();
                for name in &names {
                    if !state.repository_labels.contains(name) {
                        state.repository_labels.push(name.clone());
                    }
                }
                let state = &mut *state;
                let on = if number == CONTROL_ISSUE {
                    Some(&mut state.issue_labels)
                } else {
                    state
                        .pulls
                        .iter_mut()
                        .find(|pull| pull.number == number)
                        .map(|pull| &mut pull.labels)
                };
                match on {
                    Some(on) => {
                        for name in names {
                            if !on.contains(&name) {
                                on.push(name);
                            }
                        }
                        respond(stream, "200 OK", &labels_json(on));
                    }
                    None => respond(stream, "404 Not Found", &not_found),
                }
            }
            ("POST", ["labels"]) => {
                let name = body["name"].as_str().unwrap().to_owned();
                if state.repository_labels.contains(&name) {
                    return respond(
                        stream,
                        "422 Unprocessable Entity",
                        &json!({
                            "message": "Validation Failed",
                            "errors": [{"resource": "Label", "code": "already_exists", "field": "name"}],
                        }),
                    );
                }
                state.repository_labels.push(name.clone());
                respond(stream, "201 Created", &json!({"name": name}));
            }
            ("GET", ["issues", number, "comments"]) => {
                let number: u64 = number.parse().unwrap();
                let found: Vec<Value> = state
                    .comments
                    .iter()
                    .enumerate()
                    .filter(|(_, (pull, _))| *pull == number)
                    .map(|(id, (_, text))| json!({"id": id + 1, "body": text}))
                    .collect();
                respond(stream, "200 OK", &Value::Array(found));
            }
            ("POST", ["issues", number, "comments"]) => {
                let text = body["body"].as_str().unwrap().to_owned();
                state.comments.push((number.parse().unwrap(), text));
                respond(stream, "201 Created", &json!({"id": state.comments.len()}));
            }
            ("PATCH", ["issues", "comments", id]) => {
                state.comments[index(id)].1 = body["body"].as_str().unwrap().to_owned();
                respond(stream, "200 OK", &json!({"id": id}));
            }
            _ => respond(stream, "404 Not Found", &not_found),
        }
    }
}

impl Hub {
    /// Starts the server for the bare repository `remote`. Requests have to
    /// carry `token`.
    pub(crate) fn start(remote: &Path, home: &Path, token: &str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let state = Arc::new(Mutex::new(State::default()));
        let server = Server {
            remote: remote.to_owned(),
            home: home.to_owned(),
            token: token.to_owned(),
            state: Arc::clone(&state),
        };
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                server.handle(&mut stream);
            }
        });
        Self { address, state }
    }

    pub(crate) fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }
}
