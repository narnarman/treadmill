//! The GitHub forge against a stand-in for GitHub.
//!
//! [`Hub`] answers the requests the forge makes the way GitHub's REST
//! interface answers them: the same addresses, the same status codes, the
//! same field names. The shapes of the answers that only read were copied
//! from a real repository; the answers to requests that change something
//! follow GitHub's documentation. What the stand-in cannot show is whether
//! GitHub itself still behaves that way, which is what a run against a real
//! repository is for.

#![allow(clippy::unwrap_used, reason = "test code")]

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use serde_json::{Value, json};
use treadmill_forge::http::{Method, Request, Response, Secret, Transport};
use treadmill_forge::{
    ChangeId, ChangeSpec, ChangeState, CheckState, ControlPlace, ControlSignals, Forge, ForgeError,
    GithubForge, GithubOptions, HOLD_LABEL, MergeRequest, MergeResult, NEEDS_HUMAN_LABEL, Oid,
    STOP_LABEL,
};

const API: &str = "https://api.github.test";
const REPO: &str = "https://api.github.test/repos/acme/widgets";

/// A token made at run time, so that nothing in this file has the shape of
/// a credential.
fn token() -> String {
    ["stand", "in", "token", "0123456789"].join("-")
}

fn sha(number: u64) -> String {
    format!("{number:040x}")
}

fn oid(number: u64) -> Oid {
    sha(number).parse().unwrap()
}

#[derive(Clone)]
struct Pull {
    number: u64,
    open: bool,
    merged: bool,
    draft: bool,
    title: String,
    body: String,
    head: String,
    head_sha: String,
    head_repo: String,
    base: String,
    labels: Vec<String>,
    merge_sha: Option<String>,
}

impl Pull {
    fn json(&self) -> Value {
        json!({
            "number": self.number,
            "node_id": format!("PR_node_{}", self.number),
            "state": if self.open { "open" } else { "closed" },
            "draft": self.draft,
            "merged": self.merged,
            "merged_at": if self.merged { json!("2026-12-11T00:00:00Z") } else { Value::Null },
            // Before a merge GitHub keeps a test merge here, which is not
            // on the base branch.
            "merge_commit_sha": self.merge_sha.clone().unwrap_or_else(|| sha(0xdead)),
            "html_url": format!("https://github.test/acme/widgets/pull/{}", self.number),
            "title": self.title,
            "body": self.body,
            "head": {"ref": self.head, "sha": self.head_sha, "repo": {"full_name": self.head_repo}},
            "base": {"ref": self.base, "sha": sha(1), "repo": {"full_name": "acme/widgets"}},
            "labels": self.labels.iter().map(|name| json!({"name": name})).collect::<Vec<_>>(),
        })
    }
}

struct Comment {
    id: u64,
    body: String,
    ours: bool,
}

/// An issue that is not a pull request.
#[derive(Clone, Default)]
struct Issue {
    closed: bool,
    labels: Vec<String>,
    /// The labels come as plain names, as old answers had them.
    plain_labels: bool,
}

/// The number of the issue the campaigns of these tests are steered from.
const CONTROL: u64 = 100;

fn label_json(name: &str) -> Value {
    json!({
        "id": 208_045_946,
        "node_id": "MDU6TGFiZWwyMDgwNDU5NDY=",
        "url": format!("{REPO}/labels/{name}"),
        "name": name,
        "description": "",
        "color": "ededed",
        "default": false,
    })
}

#[derive(Default)]
struct State {
    branches: BTreeMap<String, String>,
    pulls: Vec<Pull>,
    comments: BTreeMap<u64, Vec<Comment>>,
    next_comment: u64,
    issues: BTreeMap<u64, Issue>,
    /// The labels the repository has, as they were first spelled.
    labels: Vec<String>,
    /// A label the repository does not have cannot be put on anything.
    /// GitHub's documentation does not say which way it is.
    unknown_labels_refused: bool,
    /// The token may not make labels.
    labels_forbidden: bool,
    check_runs: Vec<(String, &'static str, Option<&'static str>)>,
    statuses: Vec<(String, &'static str)>,
    /// Commits of the base branch that the head lacks.
    behind_by: u64,
    drafts_unsupported: bool,
    /// What the next merge is refused with.
    merge_refusal: Option<(u16, &'static str)>,
    /// Done to the state just before a merge request is answered.
    before_merge: Option<fn(&mut State)>,
    /// Answers given once, in place of the real one, to the next request
    /// whose method and address begin like this. An address is whole or
    /// what follows the repository.
    once: VecDeque<(Method, String, Response)>,
    log: Vec<(Method, String, Option<Value>)>,
}

impl State {
    fn pull(&mut self, number: u64) -> Option<&mut Pull> {
        self.pulls.iter_mut().find(|pull| pull.number == number)
    }

    /// The labels of issue `number`, which may be a pull request.
    fn labels_of(&mut self, number: u64) -> Option<&mut Vec<String>> {
        if self.issues.contains_key(&number) {
            return self.issues.get_mut(&number).map(|issue| &mut issue.labels);
        }
        self.pull(number).map(|pull| &mut pull.labels)
    }

    fn has_label(&self, name: &str) -> bool {
        self.labels
            .iter()
            .any(|label| label.eq_ignore_ascii_case(name))
    }
}

#[derive(Clone, Default)]
struct Hub(Arc<Mutex<State>>);

fn answer(status: u16, body: &Value) -> Response {
    Response {
        status,
        headers: vec![("content-type".to_owned(), "application/json".to_owned())],
        body: body.to_string().into_bytes(),
    }
}

fn message(status: u16, text: &str) -> Response {
    answer(status, &json!({"message": text}))
}

fn validation(detail: &Value) -> Response {
    answer(
        422,
        &json!({"message": "Validation Failed", "errors": [detail]}),
    )
}

fn decoded(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] == b'%' && at + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[at + 1..at + 3]).unwrap();
            out.push(u8::from_str_radix(hex, 16).unwrap());
            at += 3;
        } else {
            out.push(bytes[at]);
            at += 1;
        }
    }
    String::from_utf8(out).unwrap()
}

fn query(url: &str) -> BTreeMap<String, String> {
    url.split_once('?')
        .map(|(_, query)| query)
        .unwrap_or("")
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .map(|(key, value)| (key.to_owned(), decoded(value)))
        .collect()
}

fn page<T>(items: &[T], url: &str) -> (usize, usize) {
    let query = query(url);
    let per_page: usize = query["per_page"].parse().unwrap();
    let page: usize = query.get("page").map_or(1, |page| page.parse().unwrap());
    let start = ((page - 1) * per_page).min(items.len());
    (start, (start + per_page).min(items.len()))
}

impl Hub {
    fn state(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap()
    }

    /// A repository with a base branch and one branch with work on it.
    fn with_work() -> Self {
        let hub = Self::default();
        {
            let mut state = hub.state();
            state.branches.insert("main".to_owned(), sha(1));
            state
                .branches
                .insert("treadmill/i000001".to_owned(), sha(2));
        }
        hub
    }

    fn forge(&self) -> GithubForge {
        let options = GithubOptions {
            api_url: API.to_owned(),
            ..GithubOptions::new("acme", "widgets", Secret::new(token()))
        };
        GithubForge::new(options, Box::new(self.clone())).unwrap()
    }

    /// A forge for a campaign that is steered from issue [`CONTROL`].
    fn steered(&self) -> GithubForge {
        let options = GithubOptions {
            api_url: API.to_owned(),
            control_issue: Some(CONTROL),
            ..GithubOptions::new("acme", "widgets", Secret::new(token()))
        };
        GithubForge::new(options, Box::new(self.clone())).unwrap()
    }

    /// A repository with work in it and the issue [`CONTROL`].
    fn with_control_issue() -> Self {
        let hub = Self::with_work();
        hub.state().issues.insert(CONTROL, Issue::default());
        hub
    }

    /// A person puts a label on issue `number`, as the web interface does:
    /// a label the repository lacks is made on the way.
    fn person_labels(&self, number: u64, name: &str) {
        let mut state = self.state();
        if !state.has_label(name) {
            state.labels.push(name.to_owned());
        }
        state.labels_of(number).unwrap().push(name.to_owned());
    }

    fn person_unlabels(&self, number: u64, name: &str) {
        self.state()
            .labels_of(number)
            .unwrap()
            .retain(|label| !label.eq_ignore_ascii_case(name));
    }

    /// The comments on issue `number`.
    fn comments(&self, number: u64) -> Vec<String> {
        self.state()
            .comments
            .get(&number)
            .map(|comments| {
                comments
                    .iter()
                    .map(|comment| comment.body.clone())
                    .collect()
            })
            .unwrap_or_default()
    }

    fn once(&self, method: Method, start: &str, response: Response) {
        self.state()
            .once
            .push_back((method, start.to_owned(), response));
    }

    /// The requests so far that are not plain reads.
    fn writes(&self) -> Vec<(Method, String)> {
        self.state()
            .log
            .iter()
            .filter(|(method, ..)| *method != Method::Get)
            .map(|(method, url, _)| (*method, url.replace(REPO, "")))
            .collect()
    }

    fn requests(&self) -> usize {
        self.state().log.len()
    }

    fn body_of_last(&self, method: Method) -> Value {
        self.state()
            .log
            .iter()
            .rev()
            .find(|(logged, ..)| *logged == method)
            .and_then(|(_, _, body)| body.clone())
            .unwrap()
    }

    fn route(state: &mut State, method: Method, url: &str, body: Option<&Value>) -> Response {
        if url == format!("{API}/graphql") {
            let body = body.unwrap();
            let node = body["variables"]["id"].as_str().unwrap();
            let number: u64 = node.strip_prefix("PR_node_").unwrap().parse().unwrap();
            let query = body["query"].as_str().unwrap();
            let Some(pull) = state.pull(number) else {
                return answer(
                    200,
                    &json!({"errors": [{"message": "Could not resolve to a node"}]}),
                );
            };
            pull.draft = if query.contains("markPullRequestReadyForReview") {
                false
            } else if query.contains("convertPullRequestToDraft") {
                true
            } else {
                return answer(200, &json!({"errors": [{"message": "unknown mutation"}]}));
            };
            return answer(200, &json!({"data": {}}));
        }

        let path = url.strip_prefix(REPO).unwrap();
        let path = path.split('?').next().unwrap();
        let parts: Vec<&str> = path.split('/').filter(|part| !part.is_empty()).collect();
        match (method, parts.as_slice()) {
            (Method::Get, []) => answer(
                200,
                &json!({
                    "full_name": "acme/widgets",
                    "archived": false,
                    "allow_squash_merge": true,
                    "permissions": {"admin": false, "push": true, "pull": true},
                }),
            ),
            (Method::Get, ["pulls"]) => {
                let query = query(url);
                let head = query["head"].strip_prefix("acme:").unwrap().to_owned();
                let mut found: Vec<&Pull> = state
                    .pulls
                    .iter()
                    .filter(|pull| pull.head == head)
                    .filter(|pull| query["state"] == "all" || pull.open)
                    .collect();
                found.sort_by_key(|pull| std::cmp::Reverse(pull.number));
                answer(200, &found.iter().map(|pull| pull.json()).collect())
            }
            (Method::Post, ["pulls"]) => {
                let body = body.unwrap();
                let text = |field: &str| body[field].as_str().unwrap().to_owned();
                let (head, base) = (text("head"), text("base"));
                let draft = body["draft"].as_bool().unwrap();
                for (field, branch) in [("head", &head), ("base", &base)] {
                    if !state.branches.contains_key(branch) {
                        return validation(
                            &json!({"resource": "PullRequest", "field": field, "code": "invalid"}),
                        );
                    }
                }
                if state
                    .pulls
                    .iter()
                    .any(|pull| pull.open && pull.head == head)
                {
                    return validation(&json!({
                        "resource": "PullRequest",
                        "code": "custom",
                        "message": format!("A pull request already exists for acme:{head}."),
                    }));
                }
                if state.branches[&head] == state.branches[&base] {
                    return validation(&json!({
                        "resource": "PullRequest",
                        "code": "custom",
                        "message": format!("No commits between {base} and {head}"),
                    }));
                }
                if draft && state.drafts_unsupported {
                    return validation(&json!({
                        "resource": "PullRequest",
                        "code": "custom",
                        "message": "Draft pull requests are not supported in this repository.",
                    }));
                }
                let pull = Pull {
                    number: state.pulls.len() as u64 + 1,
                    open: true,
                    merged: false,
                    draft,
                    title: text("title"),
                    body: text("body"),
                    head_sha: state.branches[&head].clone(),
                    head_repo: "acme/widgets".to_owned(),
                    head,
                    base,
                    labels: Vec::new(),
                    merge_sha: None,
                };
                let json = pull.json();
                state.pulls.push(pull);
                answer(201, &json)
            }
            (Method::Get, ["pulls", number]) => match state.pull(number.parse().unwrap()) {
                Some(pull) => answer(200, &pull.json()),
                None => message(404, "Not Found"),
            },
            (Method::Patch, ["pulls", number]) => match state.pull(number.parse().unwrap()) {
                Some(pull) => {
                    if body.unwrap()["state"] == "closed" {
                        pull.open = false;
                    }
                    answer(200, &pull.json())
                }
                None => message(404, "Not Found"),
            },
            (Method::Put, ["pulls", number, "merge"]) => {
                if let Some(before) = state.before_merge.take() {
                    before(state);
                }
                if let Some((status, text)) = state.merge_refusal.take() {
                    return message(status, text);
                }
                let body = body.unwrap();
                let Some(pull) = state.pull(number.parse().unwrap()) else {
                    return message(404, "Not Found");
                };
                if !pull.open {
                    return message(405, "Pull Request is not mergeable");
                }
                if body["sha"] != pull.head_sha.as_str() {
                    return message(
                        409,
                        "Head branch was modified. Review and try the merge again.",
                    );
                }
                assert_eq!(body["merge_method"], "squash");
                pull.open = false;
                pull.merged = true;
                pull.merge_sha = Some(sha(0x99));
                let base = pull.base.clone();
                state.branches.insert(base, sha(0x99));
                answer(
                    200,
                    &json!({"sha": sha(0x99), "merged": true, "message": "Pull Request successfully merged"}),
                )
            }
            (Method::Get, ["compare", rest @ ..]) => {
                let basehead = rest.join("/");
                let (base, head) = basehead.split_once("...").unwrap();
                let base = &state.branches[&decoded(base)];
                answer(
                    200,
                    &json!({
                        "status": if state.behind_by > 0 { "diverged" } else { "ahead" },
                        "ahead_by": u64::from(base != head),
                        "behind_by": state.behind_by,
                        "base_commit": {"sha": base},
                        "merge_base_commit": {"sha": sha(1)},
                    }),
                )
            }
            (Method::Get, ["commits", _, "check-runs"]) => {
                let (start, end) = page(&state.check_runs, url);
                let runs: Vec<Value> = state.check_runs[start..end]
                    .iter()
                    .map(|(name, status, conclusion)| {
                        json!({"name": name, "status": status, "conclusion": conclusion, "app": {"slug": "github-actions"}})
                    })
                    .collect();
                answer(
                    200,
                    &json!({"total_count": state.check_runs.len(), "check_runs": runs}),
                )
            }
            (Method::Get, ["commits", _, "status"]) => {
                let (start, end) = page(&state.statuses, url);
                let statuses: Vec<Value> = state.statuses[start..end]
                    .iter()
                    .map(|(context, status)| json!({"context": context, "state": status}))
                    .collect();
                answer(
                    200,
                    &json!({"state": "pending", "statuses": statuses, "total_count": state.statuses.len()}),
                )
            }
            (Method::Get, ["issues", number]) => {
                let number: u64 = number.parse().unwrap();
                let address = format!("https://github.test/acme/widgets/issues/{number}");
                if let Some(issue) = state.issues.get(&number) {
                    let labels: Vec<Value> = issue
                        .labels
                        .iter()
                        .map(|name| {
                            if issue.plain_labels {
                                json!(name)
                            } else {
                                label_json(name)
                            }
                        })
                        .collect();
                    return answer(
                        200,
                        &json!({
                            "number": number,
                            "state": if issue.closed { "closed" } else { "open" },
                            "title": "Treadmill control",
                            "html_url": address,
                            "labels": labels,
                            "locked": false,
                        }),
                    );
                }
                // "GitHub's REST API considers every pull request an issue."
                match state.pull(number) {
                    Some(pull) => answer(
                        200,
                        &json!({
                            "number": number,
                            "state": if pull.open { "open" } else { "closed" },
                            "title": pull.title,
                            "html_url": address,
                            "labels": pull.labels.iter().map(|name| label_json(name)).collect::<Vec<_>>(),
                            "pull_request": {"url": format!("{REPO}/pulls/{number}")},
                        }),
                    ),
                    None => message(404, "Not Found"),
                }
            }
            (Method::Post, ["issues", number, "labels"]) => {
                let number: u64 = number.parse().unwrap();
                let names: Vec<String> = body.unwrap()["labels"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|name| name.as_str().unwrap().to_owned())
                    .collect();
                if state.labels_of(number).is_none() {
                    return message(404, "Not Found");
                }
                for name in &names {
                    if !state.has_label(name) {
                        if state.unknown_labels_refused {
                            return validation(
                                &json!({"resource": "Label", "field": "name", "code": "invalid"}),
                            );
                        }
                        state.labels.push(name.clone());
                    }
                }
                let labels = state.labels_of(number).unwrap();
                for name in names {
                    if !labels.iter().any(|label| label.eq_ignore_ascii_case(&name)) {
                        labels.push(name);
                    }
                }
                answer(200, &labels.iter().map(|name| label_json(name)).collect())
            }
            (Method::Post, ["labels"]) => {
                let body = body.unwrap();
                let name = body["name"].as_str().unwrap();
                // "The name and color parameters are required", the colour
                // "without the leading #", the description "100 characters
                // or fewer".
                let color = body["color"].as_str().unwrap();
                assert!(color.len() == 6 && color.bytes().all(|byte| byte.is_ascii_hexdigit()));
                assert!(body["description"].as_str().unwrap().chars().count() <= 100);
                if state.labels_forbidden {
                    return message(403, "Resource not accessible by personal access token");
                }
                if state.has_label(name) {
                    return validation(
                        &json!({"resource": "Label", "code": "already_exists", "field": "name"}),
                    );
                }
                state.labels.push(name.to_owned());
                answer(201, &label_json(name))
            }
            (Method::Get, ["issues", number, "comments"]) => {
                let number: u64 = number.parse().unwrap();
                if state.labels_of(number).is_none() {
                    return message(404, "Not Found");
                }
                let comments = state.comments.entry(number).or_default();
                let (start, end) = page(comments, url);
                answer(
                    200,
                    &comments[start..end]
                        .iter()
                        .map(|comment| json!({"id": comment.id, "body": comment.body}))
                        .collect(),
                )
            }
            (Method::Post, ["issues", number, "comments"]) => {
                let number: u64 = number.parse().unwrap();
                if state.labels_of(number).is_none() {
                    return message(404, "Not Found");
                }
                state.next_comment += 1;
                let comment = Comment {
                    id: state.next_comment,
                    body: body.unwrap()["body"].as_str().unwrap().to_owned(),
                    ours: true,
                };
                let json = json!({"id": comment.id, "body": comment.body});
                state.comments.entry(number).or_default().push(comment);
                answer(201, &json)
            }
            (Method::Patch, ["issues", "comments", id]) => {
                let id: u64 = id.parse().unwrap();
                let comment = state
                    .comments
                    .values_mut()
                    .flatten()
                    .find(|comment| comment.id == id);
                match comment {
                    None => message(404, "Not Found"),
                    Some(comment) if !comment.ours => {
                        message(403, "Resource not accessible by personal access token")
                    }
                    Some(comment) => {
                        comment.body = body.unwrap()["body"].as_str().unwrap().to_owned();
                        answer(200, &json!({"id": comment.id, "body": comment.body}))
                    }
                }
            }
            other => panic!("the stand-in does not know {other:?}"),
        }
    }
}

impl Transport for Hub {
    fn send(&self, request: &Request) -> Result<Response, ForgeError> {
        let mut state = self.state();
        let body: Option<Value> = request
            .body
            .as_ref()
            .map(|body| serde_json::from_slice(body).unwrap());
        state
            .log
            .push((request.method, request.url.clone(), body.clone()));

        // What GitHub asks of every request.
        let header = |name: &str| {
            request
                .headers
                .iter()
                .find(|(header, _)| header == name)
                .map(|(_, value)| value.as_str())
        };
        assert_eq!(header("Accept"), Some("application/vnd.github+json"));
        assert_eq!(header("X-GitHub-Api-Version"), Some("2022-11-28"));
        assert!(header("User-Agent").is_some_and(|agent| agent.starts_with("treadmill/")));
        assert_eq!(
            header("Content-Type"),
            body.as_ref().map(|_| "application/json")
        );
        // The token is in one place and nowhere else.
        let token = token();
        assert!(!request.url.contains(&token));
        assert!(
            !request
                .headers
                .iter()
                .any(|(_, value)| value.contains(&token))
        );
        assert!(
            !body
                .as_ref()
                .is_some_and(|body| body.to_string().contains(&token))
        );
        let authorized = request
            .authorization
            .as_ref()
            .is_some_and(|secret| secret.expose() == format!("Bearer {token}"));
        if !authorized {
            return Ok(message(401, "Bad credentials"));
        }

        let scripted = state
            .once
            .iter()
            .position(|(method, start, _)| {
                let start = if start.starts_with("https://") {
                    start.clone()
                } else {
                    format!("{REPO}{start}")
                };
                *method == request.method && request.url.starts_with(&start)
            })
            .and_then(|index| state.once.remove(index));
        if let Some((_, _, response)) = scripted {
            return Ok(response);
        }
        Ok(Self::route(
            &mut state,
            request.method,
            &request.url,
            body.as_ref(),
        ))
    }
}

fn spec() -> ChangeSpec {
    ChangeSpec {
        head: "treadmill/i000001".to_owned(),
        base: "main".to_owned(),
        title: "Add the dice roller".to_owned(),
        body: "What this change is.".to_owned(),
        draft: true,
    }
}

fn merge_request(head: u64) -> MergeRequest {
    MergeRequest {
        expected_head: oid(head),
        message: "Add the dice roller (iteration 1)\n\nWhy.\n\nItem: T-1\n".to_owned(),
    }
}

/// A hub with one open change that is ready to be merged, and its id.
fn ready() -> (Hub, GithubForge, ChangeId) {
    let hub = Hub::with_work();
    let forge = hub.forge();
    let change = forge.open_change(&spec()).unwrap();
    forge.set_draft(&change.id, false).unwrap();
    (hub, forge, change.id)
}

#[test]
fn a_change_is_opened_once_and_found_again() {
    let hub = Hub::with_work();
    let forge = hub.forge();
    assert_eq!(forge.kind(), "github");
    assert_eq!(forge.repository(), "acme/widgets");
    assert_eq!(forge.find_change("treadmill/i000001").unwrap(), None);

    let change = forge.open_change(&spec()).unwrap();
    assert_eq!(change.id.as_str(), "1");
    assert_eq!(change.head, "treadmill/i000001");
    assert_eq!(change.base, "main");
    assert_eq!(change.title, "Add the dice roller");
    assert!(change.draft);
    assert_eq!(change.state, ChangeState::Open);
    assert_eq!(change.head_commit, Some(oid(2)));
    assert!(!change.held);
    assert_eq!(
        change.url.as_deref(),
        Some("https://github.test/acme/widgets/pull/1")
    );
    assert_eq!(
        hub.body_of_last(Method::Post),
        json!({
            "title": "Add the dice roller",
            "head": "treadmill/i000001",
            "base": "main",
            "body": "What this change is.",
            "draft": true,
        })
    );

    // Asking again opens nothing.
    assert_eq!(forge.open_change(&spec()).unwrap(), change);
    assert_eq!(hub.writes(), [(Method::Post, "/pulls".to_owned())]);
    assert_eq!(
        forge.find_change("treadmill/i000001").unwrap(),
        Some(change)
    );
    assert_eq!(forge.find_change("treadmill/i000002").unwrap(), None);
}

#[test]
fn names_that_cannot_be_branches_are_not_sent() {
    let hub = Hub::with_work();
    let forge = hub.forge();
    for name in ["", "a b", "-x", "a..b", "HEAD"] {
        assert!(matches!(
            forge.find_change(name),
            Err(ForgeError::InvalidName(_))
        ));
        let error = forge
            .open_change(&ChangeSpec {
                head: name.to_owned(),
                ..spec()
            })
            .unwrap_err();
        assert!(matches!(error, ForgeError::InvalidName(_)), "{name}");
    }
    let same = ChangeSpec {
        head: "main".to_owned(),
        ..spec()
    };
    assert!(matches!(
        forge.open_change(&same),
        Err(ForgeError::InvalidRequest(_))
    ));
    assert_eq!(hub.requests(), 0);
}

#[test]
fn opening_says_what_is_missing() {
    let hub = Hub::with_work();
    let forge = hub.forge();

    let no_head = ChangeSpec {
        head: "treadmill/i000009".to_owned(),
        ..spec()
    };
    assert!(matches!(
        forge.open_change(&no_head),
        Err(ForgeError::NoSuchBranch { branch }) if branch == "treadmill/i000009"
    ));
    let no_base = ChangeSpec {
        base: "release".to_owned(),
        ..spec()
    };
    assert!(matches!(
        forge.open_change(&no_base),
        Err(ForgeError::NoSuchBranch { branch }) if branch == "release"
    ));

    hub.state()
        .branches
        .insert("treadmill/i000001".to_owned(), sha(1));
    assert!(matches!(
        forge.open_change(&spec()),
        Err(ForgeError::NothingToMerge { head, base })
            if head == "treadmill/i000001" && base == "main"
    ));
}

#[test]
fn a_change_somebody_opened_in_between_is_taken() {
    let hub = Hub::with_work();
    let forge = hub.forge();
    let first = forge.open_change(&spec()).unwrap();
    // The look says "none", as it would have a moment before the other
    // engine opened its change.
    hub.once(Method::Get, "/pulls?state=open", answer(200, &json!([])));
    assert_eq!(forge.open_change(&spec()).unwrap(), first);
    assert_eq!(hub.state().pulls.len(), 1);
}

#[test]
fn a_repository_without_drafts_gets_an_ordinary_change() {
    let hub = Hub::with_work();
    hub.state().drafts_unsupported = true;
    let forge = hub.forge();
    let change = forge.open_change(&spec()).unwrap();
    assert!(!change.draft);
    assert_eq!(change.state, ChangeState::Open);
    // Making it ready is then nothing to do.
    let before = hub.writes().len();
    forge.set_draft(&change.id, false).unwrap();
    assert_eq!(hub.writes().len(), before);
}

#[test]
fn the_open_change_of_a_branch_is_found_before_older_ones() {
    let (hub, forge, first) = ready();
    forge.close(&first, "superseded").unwrap();
    assert_eq!(
        forge
            .find_change("treadmill/i000001")
            .unwrap()
            .unwrap()
            .state,
        ChangeState::Closed { reason: None }
    );

    let second = forge.open_change(&spec()).unwrap();
    assert_eq!(second.id.as_str(), "2");
    // A third that is closed and newer does not hide the open one.
    {
        let mut state = hub.state();
        let mut third = state.pulls[1].clone();
        third.number = 3;
        third.open = false;
        state.pulls.push(third);
    }
    let found = forge.find_change("treadmill/i000001").unwrap().unwrap();
    assert_eq!(found.id.as_str(), "2");

    // With none open, the newest is the answer.
    forge.close(&second.id, "").unwrap();
    let found = forge.find_change("treadmill/i000001").unwrap().unwrap();
    assert_eq!(found.id.as_str(), "3");
}

#[test]
fn a_pull_request_from_another_repository_is_not_the_engines() {
    let (hub, forge, _) = ready();
    hub.state().pulls[0].head_repo = "acme/widgets-fork".to_owned();
    assert_eq!(forge.find_change("treadmill/i000001").unwrap(), None);
}

#[test]
fn a_label_holds_a_change() {
    let (hub, forge, _) = ready();
    hub.state().pulls[0].labels = vec!["bug".to_owned()];
    assert!(
        !forge
            .find_change("treadmill/i000001")
            .unwrap()
            .unwrap()
            .held
    );
    hub.state().pulls[0].labels = vec!["bug".to_owned(), HOLD_LABEL.to_uppercase()];
    assert!(
        forge
            .find_change("treadmill/i000001")
            .unwrap()
            .unwrap()
            .held
    );
}

#[test]
fn a_draft_is_made_ready_once() {
    let hub = Hub::with_work();
    let forge = hub.forge();
    let id = forge.open_change(&spec()).unwrap().id;

    forge.set_draft(&id, false).unwrap();
    assert!(!hub.state().pulls[0].draft);
    let sent = hub.body_of_last(Method::Post);
    assert!(
        sent["query"]
            .as_str()
            .unwrap()
            .contains("markPullRequestReadyForReview")
    );
    assert_eq!(sent["variables"], json!({"id": "PR_node_1"}));
    let writes = hub.writes().len();
    forge.set_draft(&id, false).unwrap();
    assert_eq!(hub.writes().len(), writes, "nothing to do the second time");

    forge.set_draft(&id, true).unwrap();
    assert!(hub.state().pulls[0].draft);

    forge.close(&id, "").unwrap();
    assert!(matches!(
        forge.set_draft(&id, false),
        Err(ForgeError::NotOpen {
            state: "closed",
            ..
        })
    ));
    assert!(matches!(
        forge.set_draft(&ChangeId::new("7"), false),
        Err(ForgeError::NoSuchChange(_))
    ));
}

#[test]
fn a_refusal_inside_a_graphql_answer_is_a_refusal() {
    let hub = Hub::with_work();
    let forge = hub.forge();
    let id = forge.open_change(&spec()).unwrap().id;
    // GraphQL answers 200 also when it did not do what was asked.
    hub.once(
        Method::Post,
        "https://api.github.test/graphql",
        answer(
            200,
            &json!({"data": null, "errors": [{"message": "Resource not accessible by integration"}]}),
        ),
    );
    let error = forge.set_draft(&id, false).unwrap_err();
    assert!(
        matches!(&error, ForgeError::Refused { status: 200, reason } if reason.contains("not accessible")),
        "{error}"
    );
    assert!(hub.state().pulls[0].draft);
}

#[test]
fn checks_are_sorted_into_passed_failed_and_pending() {
    let (hub, forge, id) = ready();
    assert_eq!(forge.checks(&id).unwrap().state(), CheckState::None);

    hub.state().check_runs = vec![
        ("build".to_owned(), "completed", Some("success")),
        ("docs".to_owned(), "completed", Some("skipped")),
        ("lint".to_owned(), "completed", Some("neutral")),
    ];
    let summary = forge.checks(&id).unwrap();
    assert_eq!(summary.passed, ["build", "docs", "lint"]);
    assert_eq!(summary.state(), CheckState::Passed);

    hub.state()
        .check_runs
        .push(("test".to_owned(), "in_progress", None));
    hub.state()
        .check_runs
        .push(("deploy".to_owned(), "queued", None));
    let summary = forge.checks(&id).unwrap();
    assert_eq!(summary.pending, ["deploy", "test"]);
    assert_eq!(summary.state(), CheckState::Pending);

    for conclusion in [
        "failure",
        "cancelled",
        "timed_out",
        "action_required",
        "stale",
        "startup_failure",
        "something_new",
    ] {
        hub.state().check_runs = vec![
            ("build".to_owned(), "completed", Some("success")),
            ("test".to_owned(), "completed", Some(conclusion)),
        ];
        let summary = forge.checks(&id).unwrap();
        assert_eq!(summary.failed, ["test"], "{conclusion}");
        assert_eq!(summary.state(), CheckState::Failed);
    }
    // Completed without a conclusion is not a success either.
    hub.state().check_runs = vec![("test".to_owned(), "completed", None)];
    assert_eq!(forge.checks(&id).unwrap().state(), CheckState::Failed);
}

#[test]
fn commit_statuses_count_as_checks_too() {
    let (hub, forge, id) = ready();
    hub.state().statuses = vec![
        ("ci/external".to_owned(), "success"),
        ("ci/slow".to_owned(), "pending"),
    ];
    let summary = forge.checks(&id).unwrap();
    assert_eq!(summary.passed, ["ci/external"]);
    assert_eq!(summary.pending, ["ci/slow"]);

    hub.state().statuses = vec![
        ("ci/external".to_owned(), "failure"),
        ("ci/other".to_owned(), "error"),
    ];
    hub.state().check_runs = vec![("build".to_owned(), "completed", Some("success"))];
    let summary = forge.checks(&id).unwrap();
    assert_eq!(summary.passed, ["build"]);
    assert_eq!(summary.failed, ["ci/external", "ci/other"]);
    assert_eq!(summary.state(), CheckState::Failed);
}

#[test]
fn more_checks_than_one_page_holds_are_all_read() {
    let (hub, forge, id) = ready();
    hub.state().check_runs = (0..250)
        .map(|index| (format!("job-{index:03}"), "completed", Some("success")))
        .collect();
    hub.state()
        .check_runs
        .push(("last".to_owned(), "completed", Some("failure")));
    let summary = forge.checks(&id).unwrap();
    assert_eq!(summary.passed.len(), 250);
    assert_eq!(summary.failed, ["last"]);
}

#[test]
fn a_merge_is_a_squash_of_the_judged_commit() {
    let (hub, forge, id) = ready();
    let result = forge.merge(&id, &merge_request(2)).unwrap();
    assert_eq!(
        result,
        MergeResult::Merged {
            commit: Some(oid(0x99))
        }
    );
    assert_eq!(
        hub.body_of_last(Method::Put),
        json!({
            "sha": sha(2),
            "merge_method": "squash",
            "commit_title": "Add the dice roller (iteration 1)",
            "commit_message": "Why.\n\nItem: T-1",
        })
    );
    let found = forge.find_change("treadmill/i000001").unwrap().unwrap();
    assert_eq!(
        found.state,
        ChangeState::Merged {
            commit: Some(oid(0x99))
        }
    );

    // An engine that died after the merge asks again and merges nothing.
    let writes = hub.writes().len();
    assert_eq!(forge.merge(&id, &merge_request(2)).unwrap(), result);
    assert_eq!(hub.writes().len(), writes);
    assert!(matches!(
        forge.close(&id, "too late"),
        Err(ForgeError::NotOpen {
            state: "merged",
            ..
        })
    ));
}

#[test]
fn a_branch_that_moved_is_not_merged() {
    let (hub, forge, id) = ready();
    hub.state().pulls[0].head_sha = sha(3);
    assert_eq!(
        forge.merge(&id, &merge_request(2)).unwrap(),
        MergeResult::HeadMoved {
            actual: Some(oid(3))
        }
    );
    assert!(
        hub.writes()
            .iter()
            .all(|(method, _)| *method != Method::Put)
    );
}

#[test]
fn a_branch_that_lacks_commits_of_the_base_is_not_merged() {
    let (hub, forge, id) = ready();
    hub.state().behind_by = 2;
    hub.state().branches.insert("main".to_owned(), sha(5));
    assert_eq!(
        forge.merge(&id, &merge_request(2)).unwrap(),
        MergeResult::Behind { base: oid(5) }
    );
    assert!(
        hub.writes()
            .iter()
            .all(|(method, _)| *method != Method::Put)
    );
    assert!(hub.state().pulls[0].open);
}

#[test]
fn a_draft_and_a_closed_change_are_not_merged() {
    let hub = Hub::with_work();
    let forge = hub.forge();
    let id = forge.open_change(&spec()).unwrap().id;
    assert!(matches!(
        forge.merge(&id, &merge_request(2)).unwrap(),
        MergeResult::NotMergeable { reason } if reason.contains("draft")
    ));
    forge.close(&id, "").unwrap();
    assert!(matches!(
        forge.merge(&id, &merge_request(2)).unwrap(),
        MergeResult::NotMergeable { reason } if reason.contains("closed")
    ));
    assert!(
        hub.writes()
            .iter()
            .all(|(method, _)| *method != Method::Put)
    );
    assert!(matches!(
        forge.merge(&ChangeId::new("12"), &merge_request(2)),
        Err(ForgeError::NoSuchChange(_))
    ));
    assert!(matches!(
        forge.merge(&ChangeId::new("treadmill/i000001"), &merge_request(2)),
        Err(ForgeError::NoSuchChange(_))
    ));
}

#[test]
fn a_rule_of_the_repository_that_forbids_the_merge_is_reported() {
    let (hub, forge, id) = ready();
    hub.state().merge_refusal = Some((405, "At least 1 approving review is required."));
    assert_eq!(
        forge.merge(&id, &merge_request(2)).unwrap(),
        MergeResult::NotMergeable {
            reason: "At least 1 approving review is required.".to_owned()
        }
    );
    assert!(hub.state().pulls[0].open);
}

#[test]
fn a_base_that_moved_under_the_merge_is_tried_again_later() {
    let (hub, forge, id) = ready();
    hub.state().merge_refusal = Some((
        405,
        "Base branch was modified. Review and try the merge again.",
    ));
    assert!(matches!(
        forge.merge(&id, &merge_request(2)),
        Err(ForgeError::Refused { status: 405, .. })
    ));
    // The next try sees the base as it is then.
    hub.state().behind_by = 1;
    assert!(matches!(
        forge.merge(&id, &merge_request(2)).unwrap(),
        MergeResult::Behind { .. }
    ));
}

#[test]
fn what_happened_between_the_look_and_the_merge_is_found_out() {
    // Somebody pushed.
    let (hub, forge, id) = ready();
    hub.state().before_merge = Some(|state| state.pulls[0].head_sha = sha(7));
    assert_eq!(
        forge.merge(&id, &merge_request(2)).unwrap(),
        MergeResult::HeadMoved {
            actual: Some(oid(7))
        }
    );

    // Somebody merged.
    let (hub, forge, id) = ready();
    hub.state().before_merge = Some(|state| {
        state.pulls[0].open = false;
        state.pulls[0].merged = true;
        state.pulls[0].merge_sha = Some(sha(0x55));
    });
    assert_eq!(
        forge.merge(&id, &merge_request(2)).unwrap(),
        MergeResult::Merged {
            commit: Some(oid(0x55))
        }
    );
}

#[test]
fn closing_leaves_the_reason_and_can_be_repeated() {
    let (hub, forge, id) = ready();
    forge
        .close(&id, "the gates did not pass on the final commit")
        .unwrap();
    assert!(!hub.state().pulls[0].open);
    assert_eq!(
        hub.state().comments[&1][0].body,
        "<!-- treadmill:closed -->\nClosed without merging: the gates did not pass on the final \
         commit"
    );
    let writes = hub.writes().len();
    forge.close(&id, "again").unwrap();
    assert_eq!(hub.writes().len(), writes);
    assert!(matches!(
        forge.close(&ChangeId::new("9"), ""),
        Err(ForgeError::NoSuchChange(_))
    ));
}

#[test]
fn a_comment_with_a_marker_is_written_once_and_replaced() {
    let (hub, forge, id) = ready();
    let marker = "treadmill:i000001:review";
    forge.upsert_comment(&id, marker, "first").unwrap();
    forge
        .upsert_comment(&id, "treadmill:i000001:other", "x")
        .unwrap();
    assert_eq!(
        hub.state().comments[&1][0].body,
        "<!-- treadmill:i000001:review -->\nfirst"
    );

    // The same text again writes nothing.
    let writes = hub.writes().len();
    forge.upsert_comment(&id, marker, "first").unwrap();
    assert_eq!(hub.writes().len(), writes);

    forge.upsert_comment(&id, marker, "second").unwrap();
    let state = hub.state();
    assert_eq!(state.comments[&1].len(), 2);
    assert_eq!(
        state.comments[&1][0].body,
        "<!-- treadmill:i000001:review -->\nsecond"
    );
    assert_eq!(
        state.comments[&1][1].body,
        "<!-- treadmill:i000001:other -->\nx"
    );
}

#[test]
fn a_comment_far_down_a_long_conversation_is_still_found() {
    let (hub, forge, id) = ready();
    {
        let mut state = hub.state();
        for index in 0..230 {
            state.next_comment += 1;
            let comment = Comment {
                id: state.next_comment,
                body: format!("a person says {index}"),
                ours: false,
            };
            state.comments.entry(1).or_default().push(comment);
        }
    }
    forge.upsert_comment(&id, "treadmill:m", "one").unwrap();
    forge.upsert_comment(&id, "treadmill:m", "two").unwrap();
    let state = hub.state();
    assert_eq!(state.comments[&1].len(), 231);
    assert_eq!(state.comments[&1][230].body, "<!-- treadmill:m -->\ntwo");
}

#[test]
fn somebody_elses_comment_with_the_marker_is_left_alone() {
    let (hub, forge, id) = ready();
    {
        let mut state = hub.state();
        state.next_comment += 1;
        let comment = Comment {
            id: state.next_comment,
            body: "<!-- treadmill:m -->\nnot the engine's".to_owned(),
            ours: false,
        };
        state.comments.entry(1).or_default().push(comment);
    }
    forge
        .upsert_comment(&id, "treadmill:m", "the engine's")
        .unwrap();
    forge
        .upsert_comment(&id, "treadmill:m", "the engine's, again")
        .unwrap();
    let state = hub.state();
    let bodies: Vec<&str> = state.comments[&1]
        .iter()
        .map(|comment| comment.body.as_str())
        .collect();
    assert_eq!(
        bodies,
        [
            "<!-- treadmill:m -->\nnot the engine's",
            "<!-- treadmill:m -->\nthe engine's, again",
        ]
    );
}

#[test]
fn markers_that_would_break_out_of_their_comment_are_refused() {
    let (hub, forge, id) = ready();
    let requests = hub.requests();
    let long = "m".repeat(201);
    for marker in ["", "a-->b", "a>b", "<a", "a\nb", "a--b", long.as_str()] {
        assert!(
            matches!(
                forge.upsert_comment(&id, marker, "x"),
                Err(ForgeError::InvalidName(_))
            ),
            "{marker:?}"
        );
    }
    assert_eq!(hub.requests(), requests);
    assert!(matches!(
        forge.upsert_comment(&ChangeId::new("5"), "treadmill:m", "x"),
        Err(ForgeError::NoSuchChange(_))
    ));
}

#[test]
fn a_long_text_is_cut_before_it_is_sent() {
    let (hub, forge, id) = ready();
    forge
        .upsert_comment(&id, "treadmill:m", &"가".repeat(30_000))
        .unwrap();
    let sent = hub.state().comments[&1][0].body.len();
    assert!(sent <= 60_000 + 30, "{sent}");
    assert!(sent > 59_000, "{sent}");
}

#[test]
fn a_used_up_limit_is_an_answer_of_its_own() {
    let (hub, forge, id) = ready();
    let mut limited = message(403, "API rate limit exceeded for user ID 1.");
    limited.headers = vec![
        ("x-ratelimit-remaining".to_owned(), "0".to_owned()),
        ("x-ratelimit-reset".to_owned(), "1900000000".to_owned()),
    ];
    hub.once(Method::Get, "/pulls/1", limited);
    assert!(matches!(
        forge.checks(&id),
        Err(ForgeError::RateLimited {
            retry_after: None,
            reset_at: Some(1_900_000_000)
        })
    ));

    let mut slow_down = message(429, "You have exceeded a secondary rate limit.");
    slow_down.headers = vec![("retry-after".to_owned(), "90".to_owned())];
    hub.once(Method::Put, "/pulls/1/merge", slow_down);
    assert!(matches!(
        forge.merge(&id, &merge_request(2)),
        Err(ForgeError::RateLimited { retry_after: Some(wait), reset_at: None })
            if wait == Duration::from_secs(90)
    ));
    // Nothing was merged, and the next try does it.
    assert!(matches!(
        forge.merge(&id, &merge_request(2)).unwrap(),
        MergeResult::Merged { .. }
    ));
}

#[test]
fn refusals_say_what_github_said() {
    let (hub, forge, id) = ready();

    hub.once(
        Method::Get,
        "/pulls?",
        message(403, "Resource not accessible by personal access token"),
    );
    let error = forge.find_change("treadmill/i000001").unwrap_err();
    assert!(
        matches!(&error, ForgeError::Refused { status: 403, reason } if reason.contains("not accessible")),
        "{error}"
    );
    assert!(!error.is_interruption());

    hub.once(Method::Get, "/pulls?", message(404, "Not Found"));
    let error = forge.find_change("treadmill/i000001").unwrap_err();
    assert!(
        error.to_string().contains("may not see the repository"),
        "{error}"
    );

    hub.once(Method::Get, "/pulls/1", message(500, "Server Error"));
    assert!(matches!(
        forge.checks(&id),
        Err(ForgeError::Refused { status: 500, .. })
    ));

    let page = Response {
        status: 200,
        headers: Vec::new(),
        body: b"<html>maintenance</html>".to_vec(),
    };
    hub.once(Method::Get, "/pulls/1", page);
    let error = forge.checks(&id).unwrap_err();
    assert!(matches!(error, ForgeError::Unexpected(_)), "{error}");
    assert!(!error.to_string().contains("maintenance"));
}

#[test]
fn a_token_that_is_not_accepted_is_said_to_be_that() {
    let hub = Hub::with_work();
    let options = GithubOptions {
        api_url: API.to_owned(),
        ..GithubOptions::new("acme", "widgets", Secret::new("another-token"))
    };
    let forge = GithubForge::new(options, Box::new(hub.clone())).unwrap();
    let error = forge.find_change("treadmill/i000001").unwrap_err();
    assert!(
        matches!(&error, ForgeError::Refused { status: 401, reason } if reason.contains("token was not accepted")),
        "{error}"
    );
    assert!(!format!("{error} {error:?} {forge:?}").contains("another-token"));
}

struct Down(ForgeErrorKind);

enum ForgeErrorKind {
    Unreachable,
    Interrupted,
}

impl Transport for Down {
    fn send(&self, _request: &Request) -> Result<Response, ForgeError> {
        Err(match self.0 {
            ForgeErrorKind::Unreachable => ForgeError::Unreachable {
                reason: "curl ended with code 6: Could not resolve host".to_owned(),
            },
            ForgeErrorKind::Interrupted => ForgeError::Interrupted,
        })
    }
}

#[test]
fn trouble_on_the_way_is_passed_on_as_it_is() {
    let options = || GithubOptions::new("acme", "widgets", Secret::new(token()));
    let forge = GithubForge::new(options(), Box::new(Down(ForgeErrorKind::Unreachable))).unwrap();
    let error = forge.find_change("treadmill/i000001").unwrap_err();
    assert!(matches!(error, ForgeError::Unreachable { .. }));
    assert!(!error.is_interruption());

    let forge = GithubForge::new(options(), Box::new(Down(ForgeErrorKind::Interrupted))).unwrap();
    let error = forge.open_change(&spec()).unwrap_err();
    assert!(error.is_interruption());
}

#[test]
fn the_view_of_the_repository_says_what_the_token_may_do() {
    let hub = Hub::with_work();
    let view = hub.forge().view().unwrap();
    assert_eq!(view.full_name, "acme/widgets");
    assert!(!view.archived);
    assert_eq!(view.can_push, Some(true));
    assert_eq!(view.squash_allowed, Some(true));

    // A token that may only read is told less.
    hub.once(
        Method::Get,
        "",
        answer(200, &json!({"full_name": "acme/widgets", "archived": true})),
    );
    let view = hub.forge().view().unwrap();
    assert!(view.archived);
    assert_eq!(view.can_push, None);
    assert_eq!(view.squash_allowed, None);
}

#[test]
fn options_that_name_no_repository_are_refused() {
    let make = |api: &str, owner: &str, repo: &str, secret: &str| {
        GithubForge::new(
            GithubOptions {
                api_url: api.to_owned(),
                ..GithubOptions::new(owner, repo, Secret::new(secret))
            },
            Box::new(Hub::default()),
        )
    };
    assert!(make(API, "acme", "widgets", "t").is_ok());
    assert!(make("https://ghe.example/api/v3/", "acme", "wid.gets", "t").is_ok());
    for (api, owner, repo, secret) in [
        (API, "", "widgets", "t"),
        (API, "acme", "", "t"),
        (API, "acme/x", "widgets", "t"),
        (API, "acme", "..", "t"),
        (API, "acme", "wid gets", "t"),
        ("api.github.test", "acme", "widgets", "t"),
        ("ftp://api.github.test", "acme", "widgets", "t"),
        ("https://", "acme", "widgets", "t"),
        ("https://user@api.github.test", "acme", "widgets", "t"),
        ("https://api.github.test?x=1", "acme", "widgets", "t"),
        (API, "acme", "widgets", "  "),
    ] {
        assert!(
            matches!(
                make(api, owner, repo, secret),
                Err(ForgeError::InvalidRequest(_))
            ),
            "{api} {owner}/{repo}"
        );
    }
}

/// Records where requests go.
#[derive(Clone, Default)]
struct Addresses(Arc<Mutex<Vec<String>>>);

impl Transport for Addresses {
    fn send(&self, request: &Request) -> Result<Response, ForgeError> {
        self.0.lock().unwrap().push(request.url.clone());
        Ok(message(404, "Not Found"))
    }
}

#[test]
fn an_enterprise_server_is_asked_at_its_own_addresses() {
    let addresses = Addresses::default();
    let forge = GithubForge::new(
        GithubOptions {
            api_url: "https://ghe.example/api/v3/".to_owned(),
            ..GithubOptions::new("acme", "widgets", Secret::new(token()))
        },
        Box::new(addresses.clone()),
    )
    .unwrap();
    let _ = forge.find_change("release/1.x");
    assert_eq!(
        addresses.0.lock().unwrap().as_slice(),
        [
            "https://ghe.example/api/v3/repos/acme/widgets/pulls?state=all&head=acme%3Arelease%2F1.x&sort=created&direction=desc&per_page=30"
        ]
    );
}

// ---------------------------------------------------------------------------
// The control issue and the labels
// ---------------------------------------------------------------------------

#[test]
fn a_campaign_without_a_control_issue_is_asked_nothing_and_asks_nothing() {
    let hub = Hub::with_control_issue();
    // The label is there, on an issue this campaign does not listen to.
    hub.person_labels(CONTROL, STOP_LABEL);
    let forge = hub.forge();
    assert_eq!(forge.control_signals().unwrap(), ControlSignals::default());
    assert_eq!(forge.control().unwrap(), None);
    forge
        .note_control("treadmill:control:demo", "resting")
        .unwrap();
    assert_eq!(hub.requests(), 0);
}

#[test]
fn the_stop_label_on_the_control_issue_is_the_request_to_rest() {
    let hub = Hub::with_control_issue();
    let forge = hub.steered();
    let place = Some(ControlPlace {
        name: format!("issue #{CONTROL} of acme/widgets"),
        stop_signal: "the label `treadmill:stop`".to_owned(),
    });
    let asked = |stop: bool| ControlSignals {
        stop,
        place: place.clone(),
    };

    assert_eq!(forge.control_signals().unwrap(), asked(false));
    // One request, and it only reads.
    assert_eq!(hub.requests(), 1);
    assert_eq!(hub.writes(), []);

    // Other labels ask for nothing, a label of a change included.
    hub.person_labels(CONTROL, "question");
    hub.person_labels(CONTROL, HOLD_LABEL);
    hub.person_labels(CONTROL, NEEDS_HUMAN_LABEL);
    assert_eq!(forge.control_signals().unwrap(), asked(false));

    // GitHub keeps the spelling a label was made with and takes names
    // without regard to case.
    hub.person_labels(CONTROL, "Treadmill:STOP");
    assert_eq!(forge.control_signals().unwrap(), asked(true));
    let view = forge.control().unwrap().unwrap();
    assert_eq!(view.number, CONTROL);
    assert!(view.open && view.stop && !view.pull_request);
    assert_eq!(
        view.url.as_deref(),
        Some("https://github.test/acme/widgets/issues/100")
    );

    // It is a state: for as long as the label is there.
    assert_eq!(forge.control_signals().unwrap(), asked(true));
    hub.person_unlabels(CONTROL, STOP_LABEL);
    assert_eq!(forge.control_signals().unwrap(), asked(false));

    // Labels that come as plain names are read as well.
    hub.state().issues.get_mut(&CONTROL).unwrap().plain_labels = true;
    hub.person_labels(CONTROL, STOP_LABEL);
    assert_eq!(forge.control_signals().unwrap(), asked(true));

    // Closing the issue takes nothing back: the label is what is read.
    hub.state().issues.get_mut(&CONTROL).unwrap().closed = true;
    let view = forge.control().unwrap().unwrap();
    assert!(!view.open && view.stop);
    assert_eq!(hub.writes(), []);
}

#[test]
fn a_pull_request_can_be_the_control_issue() {
    let (hub, _, id) = ready();
    let number: u64 = id.as_str().parse().unwrap();
    let options = GithubOptions {
        api_url: API.to_owned(),
        control_issue: Some(number),
        ..GithubOptions::new("acme", "widgets", Secret::new(token()))
    };
    let forge = GithubForge::new(options, Box::new(hub.clone())).unwrap();
    assert!(!forge.control_signals().unwrap().stop);
    hub.person_labels(number, STOP_LABEL);
    assert!(forge.control_signals().unwrap().stop);
    assert!(forge.control().unwrap().unwrap().pull_request);
}

#[test]
fn a_control_issue_that_cannot_be_read_is_an_error_that_names_the_key() {
    // No such issue in the repository.
    let hub = Hub::with_work();
    let forge = hub.steered();
    for (status, text, expected) in [
        (404, "Not Found", "has no issue #100"),
        (410, "This issue was deleted", "was deleted"),
        (301, "Moved Permanently", "was moved out of acme/widgets"),
    ] {
        hub.once(Method::Get, "/issues/100", message(status, text));
        let error = forge.control_signals().unwrap_err();
        let ForgeError::Refused {
            status: got,
            reason,
        } = &error
        else {
            panic!("{error:?}");
        };
        assert_eq!(*got, status);
        assert!(reason.contains(expected), "{reason}");
        assert!(reason.contains("forge.control_issue"), "{reason}");
    }
    // The stand-in itself has no such issue either.
    assert!(matches!(
        forge.control_signals(),
        Err(ForgeError::Refused { status: 404, .. })
    ));

    // A campaign that cannot learn whether it was asked to rest is not
    // told that it was not: every other refusal is an error as well.
    hub.once(
        Method::Get,
        "/issues/100",
        message(403, "Resource not accessible by personal access token"),
    );
    assert!(matches!(
        forge.control_signals(),
        Err(ForgeError::Refused { status: 403, .. })
    ));
    hub.once(Method::Get, "/issues/100", answer(200, &json!([1, 2])));
    assert!(matches!(
        forge.control_signals(),
        Err(ForgeError::Unexpected(_))
    ));
    hub.once(
        Method::Get,
        "/issues/100",
        Response {
            status: 429,
            headers: vec![("retry-after".to_owned(), "30".to_owned())],
            body: Vec::new(),
        },
    );
    assert!(matches!(
        forge.control_signals(),
        Err(ForgeError::RateLimited {
            retry_after: Some(wait),
            ..
        }) if wait == Duration::from_secs(30)
    ));
    assert_eq!(hub.writes(), []);

    // A forge is not made for issue number nought.
    let options = GithubOptions {
        control_issue: Some(0),
        ..GithubOptions::new("acme", "widgets", Secret::new(token()))
    };
    assert!(matches!(
        GithubForge::new(options, Box::new(hub.clone())),
        Err(ForgeError::InvalidRequest(_))
    ));
}

#[test]
fn the_note_on_the_control_issue_is_written_once_and_replaced_when_it_changes() {
    let hub = Hub::with_control_issue();
    let forge = hub.steered();
    let marker = "treadmill:control:demo";

    forge
        .note_control(marker, "The engine is at work.")
        .unwrap();
    assert_eq!(
        hub.comments(CONTROL),
        ["<!-- treadmill:control:demo -->\nThe engine is at work."]
    );
    // With the first note the repository gets the label, so that a person
    // picks it and does not type it.
    assert_eq!(
        hub.writes(),
        [
            (Method::Post, "/issues/100/comments".to_owned()),
            (Method::Post, "/labels".to_owned()),
        ]
    );
    assert_eq!(hub.state().labels, [STOP_LABEL]);
    assert_eq!(hub.body_of_last(Method::Post)["name"], STOP_LABEL);

    // The same note again: a look, and nothing is written.
    forge
        .note_control(marker, "The engine is at work.")
        .unwrap();
    assert_eq!(hub.writes().len(), 2);

    // Another one replaces it. The label is there already, which is fine.
    forge.note_control(marker, "The engine rests.").unwrap();
    assert_eq!(
        hub.comments(CONTROL),
        ["<!-- treadmill:control:demo -->\nThe engine rests."]
    );
    assert_eq!(
        hub.writes()[2..],
        [
            (Method::Patch, "/issues/comments/1".to_owned()),
            (Method::Post, "/labels".to_owned()),
        ]
    );
    assert_eq!(hub.state().labels, [STOP_LABEL]);

    // Two campaigns steered from one issue keep a note each.
    forge
        .note_control("treadmill:control:other", "Another one.")
        .unwrap();
    assert_eq!(hub.comments(CONTROL).len(), 2);

    // What people wrote there is left alone.
    hub.state().comments.get_mut(&CONTROL).unwrap().insert(
        0,
        Comment {
            id: 77,
            body: "Why does it rest?".to_owned(),
            ours: false,
        },
    );
    forge
        .note_control(marker, "The engine is at work.")
        .unwrap();
    let comments = hub.comments(CONTROL);
    assert_eq!(comments.len(), 3);
    assert_eq!(comments[0], "Why does it rest?");
    assert_eq!(
        comments[1],
        "<!-- treadmill:control:demo -->\nThe engine is at work."
    );
}

#[test]
fn a_note_is_written_where_the_label_cannot_be_made_and_not_where_there_is_no_issue() {
    let hub = Hub::with_control_issue();
    hub.state().labels_forbidden = true;
    let forge = hub.steered();
    forge
        .note_control("treadmill:control:demo", "The engine rests.")
        .unwrap();
    assert_eq!(hub.comments(CONTROL).len(), 1);
    assert_eq!(hub.state().labels, Vec::<String>::new());

    // A marker that would end the HTML comment it is kept in.
    for marker in ["", "a--b", "a>b", "a\nb"] {
        assert!(matches!(
            forge.note_control(marker, "x"),
            Err(ForgeError::InvalidName(_))
        ));
    }

    let hub = Hub::with_work();
    let error = hub
        .steered()
        .note_control("treadmill:control:demo", "The engine rests.")
        .unwrap_err();
    let ForgeError::Refused {
        status: 404,
        reason,
    } = &error
    else {
        panic!("{error:?}");
    };
    assert!(reason.contains("forge.control_issue"), "{reason}");
    assert_eq!(hub.writes(), []);

    // Whatever else the request for the label comes to, the note stands.
    let hub = Hub::with_control_issue();
    let forge = hub.steered();
    hub.once(Method::Post, "/labels", message(500, "Server Error"));
    forge
        .note_control("treadmill:control:demo", "The engine rests.")
        .unwrap();
    assert_eq!(hub.comments(CONTROL).len(), 1);
}

#[test]
fn a_change_left_to_a_person_gets_the_label_for_that() {
    let (hub, forge, id) = ready();
    assert!(
        !forge
            .find_change("treadmill/i000001")
            .unwrap()
            .unwrap()
            .flagged
    );
    let writes = hub.writes().len();

    forge.flag(&id).unwrap();
    assert_eq!(
        hub.writes()[writes..],
        [(Method::Post, "/issues/1/labels".to_owned())]
    );
    assert_eq!(
        hub.body_of_last(Method::Post),
        json!({"labels": [NEEDS_HUMAN_LABEL]})
    );
    let change = forge.find_change("treadmill/i000001").unwrap().unwrap();
    assert!(change.flagged && !change.held);

    // Again: the change has the label once.
    forge.flag(&id).unwrap();
    assert_eq!(hub.state().pull(1).unwrap().labels, [NEEDS_HUMAN_LABEL]);

    // The label a person put on in another spelling counts.
    let (hub, forge, _) = ready();
    hub.person_labels(1, "Treadmill:Needs-Human");
    assert!(
        forge
            .find_change("treadmill/i000001")
            .unwrap()
            .unwrap()
            .flagged
    );

    // A change that does not exist.
    assert!(matches!(
        forge.flag(&ChangeId::new("7")),
        Err(ForgeError::NoSuchChange(_))
    ));
    assert!(matches!(
        forge.flag(&ChangeId::new("seven")),
        Err(ForgeError::NoSuchChange(_))
    ));
}

#[test]
fn a_label_the_repository_lacks_is_made_when_github_does_not_take_it_unknown() {
    let (hub, forge, id) = ready();
    hub.state().unknown_labels_refused = true;
    let writes = hub.writes().len();
    forge.flag(&id).unwrap();
    assert_eq!(
        hub.writes()[writes..],
        [
            (Method::Post, "/issues/1/labels".to_owned()),
            (Method::Post, "/labels".to_owned()),
            (Method::Post, "/issues/1/labels".to_owned()),
        ]
    );
    assert_eq!(hub.state().labels, [NEEDS_HUMAN_LABEL]);
    assert!(
        forge
            .find_change("treadmill/i000001")
            .unwrap()
            .unwrap()
            .flagged
    );

    // With the label in the repository it is one request again.
    let writes = hub.writes().len();
    forge.flag(&id).unwrap();
    assert_eq!(hub.writes().len(), writes + 1);

    // A token that may neither use an unknown label nor make one: the
    // refusal is passed on, for the engine to note and go on without.
    let (hub, forge, id) = ready();
    {
        let mut state = hub.state();
        state.unknown_labels_refused = true;
        state.labels_forbidden = true;
    }
    assert!(matches!(
        forge.flag(&id),
        Err(ForgeError::Refused { status: 422, .. })
    ));
    assert!(
        !forge
            .find_change("treadmill/i000001")
            .unwrap()
            .unwrap()
            .flagged
    );

    // The way to the forge failing is not a refusal.
    hub.once(
        Method::Post,
        "/issues/1/labels",
        Response {
            status: 403,
            headers: vec![("x-ratelimit-remaining".to_owned(), "0".to_owned())],
            body: Vec::new(),
        },
    );
    assert!(matches!(
        forge.flag(&id),
        Err(ForgeError::RateLimited { .. })
    ));
}
