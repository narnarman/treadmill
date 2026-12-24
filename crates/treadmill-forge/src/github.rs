//! GitHub as a forge: a change is a pull request.
//!
//! Everything goes through GitHub's REST interface, apart from one thing it
//! does not offer there: making a draft ready, which is a GraphQL mutation.
//!
//! | The engine asks | GitHub is asked |
//! |---|---|
//! | [`find_change`](Forge::find_change) | `GET pulls?head=<owner>:<branch>&state=all` |
//! | [`open_change`](Forge::open_change) | the same with `state=open`, then `POST pulls` |
//! | [`set_draft`](Forge::set_draft) | `GET pulls/<n>`, then `markPullRequestReadyForReview` or `convertPullRequestToDraft` |
//! | [`checks`](Forge::checks) | `GET commits/<sha>/check-runs` and `GET commits/<sha>/status` |
//! | [`merge`](Forge::merge) | `GET pulls/<n>`, `GET compare/<base>...<sha>`, `PUT pulls/<n>/merge` |
//! | [`close`](Forge::close) | a comment with the reason, then `PATCH pulls/<n>` |
//! | [`upsert_comment`](Forge::upsert_comment) | `GET issues/<n>/comments`, then `PATCH` or `POST` |
//! | [`flag`](Forge::flag) | `POST issues/<n>/labels`; when that is refused, `POST labels` and once more |
//! | [`control_signals`](Forge::control_signals) | `GET issues/<control issue>` |
//! | [`note_control`](Forge::note_control) | as `upsert_comment`, on the control issue; `POST labels` when the note changed |
//!
//! # What a merge is here
//!
//! A squash merge of exactly the commit the engine judged
//! (`sha` in the request; GitHub refuses when the branch points elsewhere).
//! Before it asks, the forge compares the head with the base branch as it
//! is now: a head that lacks commits of the base is answered with
//! [`MergeResult::Behind`] and not merged, because what GitHub would then
//! put on the base branch is a tree that no gate has seen.
//!
//! Between that comparison and the merge the base branch can still move.
//! The window is as short as two requests, and GitHub's own setting
//! "require branches to be up to date" closes it for good.
//!
//! # A person and the engine
//!
//! A pull request with the label [`HOLD_LABEL`] is held. One that a person
//! merged or closed is found merged or closed. A comment the engine keeps
//! up to date begins with an HTML comment that carries its marker, which
//! GitHub does not show.
//!
//! A change the engine leaves to a person gets the label
//! [`NEEDS_HUMAN_LABEL`]. The engine puts it on and never takes it off: a
//! change that carries it was handed over at some point, and what became
//! of it shows in its state.
//!
//! # The control issue
//!
//! A campaign can name one issue of the repository as the place it is
//! steered from ([`GithubOptions::control_issue`]). While that issue
//! carries the label [`STOP_LABEL`], the campaign rests. Who may put a
//! label on an issue is for GitHub to say (people who may triage the
//! repository), which is what makes a label a signal and a comment not:
//! anybody may comment. The engine answers with one comment on that issue
//! that it keeps up to date, and it makes sure the repository has the
//! label, so that nobody has to type its name to use it.

use std::time::Duration;

use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use treadmill_git::{Oid, is_valid_branch_name};

use crate::http::{Method, Request, Response, Secret, Transport};
use crate::{
    Change, ChangeId, ChangeSpec, ChangeState, CheckSummary, ControlPlace, ControlSignals, Forge,
    ForgeError, MAX_SUBJECT_BYTES, MergeRequest, MergeResult,
};

/// The label a person puts on a pull request to keep the engine from
/// merging it.
pub const HOLD_LABEL: &str = "treadmill:hold";

/// The label a person puts on the control issue to make the campaign rest.
/// It rests for as long as the label is there.
pub const STOP_LABEL: &str = "treadmill:stop";

/// The label the engine puts on a pull request it leaves to a person.
pub const NEEDS_HUMAN_LABEL: &str = "treadmill:needs-human";

/// The colour and the description the engine gives a label it has to make.
/// A description may have a hundred characters at GitHub.
const STOP_LABEL_LOOKS: (&str, &str) = (
    "b60205",
    "Treadmill: the engine starts nothing while this is on the campaign's control issue",
);
const NEEDS_HUMAN_LABEL_LOOKS: (&str, &str) = (
    "fbca04",
    "Treadmill: the engine left this change for a person to decide",
);

/// The version of the REST interface that is asked for. It is the one every
/// GitHub in use understands, GitHub Enterprise Server included.
const API_VERSION: &str = "2022-11-28";

/// Entries asked for per page, the most GitHub gives.
const PER_PAGE: usize = 100;

/// Pages read of one list before the rest is left unread.
const MAX_PAGES: usize = 10;

/// Longest description or comment that is sent, in bytes. GitHub takes
/// 65536 characters.
const MAX_BODY_BYTES: usize = 60_000;

/// Longest comment marker, in bytes.
const MAX_MARKER_LEN: usize = 200;

/// Longest text of the forge that goes into an error, in bytes.
const MAX_REASON_BYTES: usize = 300;

/// The marker of the comment that says why the engine closed a change.
const CLOSED_MARKER: &str = "treadmill:closed";

/// Which repository at which GitHub, and as whom.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GithubOptions {
    /// The root of the REST interface, without a slash at the end:
    /// `https://api.github.com`, or `https://<host>/api/v3` for GitHub
    /// Enterprise Server.
    pub api_url: String,
    /// The account or organization that owns the repository.
    pub owner: String,
    /// The name of the repository.
    pub repo: String,
    /// The token requests are made with.
    pub token: Secret,
    /// What the engine calls itself in the `User-Agent` header, which
    /// GitHub requires.
    pub user_agent: String,
    /// The number of the issue the campaign is steered from, when it has
    /// one. See the module documentation.
    pub control_issue: Option<u64>,
}

impl GithubOptions {
    /// The REST interface of github.com.
    pub const DEFAULT_API_URL: &'static str = "https://api.github.com";

    /// A repository at github.com.
    #[must_use]
    pub fn new(owner: impl Into<String>, repo: impl Into<String>, token: Secret) -> Self {
        Self {
            api_url: Self::DEFAULT_API_URL.to_owned(),
            owner: owner.into(),
            repo: repo.into(),
            token,
            user_agent: format!("treadmill/{}", env!("CARGO_PKG_VERSION")),
            control_issue: None,
        }
    }

    /// The owner and the name of the repository a git remote points at,
    /// when the address has the shape GitHub's addresses have:
    /// `https://github.com/owner/name.git`, `git@github.com:owner/name.git`,
    /// `ssh://git@github.com/owner/name`.
    #[must_use]
    pub fn repository_of_remote(remote: &str) -> Option<(String, String)> {
        let remote = remote.trim().trim_end_matches('/');
        let path = match remote.split_once("://") {
            Some((_, rest)) => rest.split_once('/')?.1,
            // The short form `user@host:path`.
            None => {
                let (host, path) = remote.split_once(':')?;
                if host.contains('/') {
                    return None;
                }
                path
            }
        };
        let path = path.strip_suffix(".git").unwrap_or(path);
        let mut parts = path.split('/').filter(|part| !part.is_empty());
        let (owner, repo) = (parts.next()?, parts.next()?);
        if parts.next().is_some() || !is_account_name(owner) || !is_repository_name(repo) {
            return None;
        }
        Some((owner.to_owned(), repo.to_owned()))
    }
}

/// Whether `name` can be an account at GitHub: letters, digits and hyphens.
fn is_account_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 100
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

/// Whether `name` can be a repository at GitHub.
fn is_repository_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 100
        && name != "."
        && name != ".."
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

/// `text` as one part of an address: everything but letters, digits and
/// `-._~` is written as `%XX`.
fn encoded(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// A branch name inside the path of an address: the slashes stay, as
/// GitHub expects them.
fn encoded_ref(name: &str) -> String {
    name.split('/').map(encoded).collect::<Vec<_>>().join("/")
}

/// Cuts `text` to at most `max` bytes at a character boundary.
fn clip(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

#[derive(Deserialize)]
struct Pull {
    number: u64,
    state: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    merged: Option<bool>,
    #[serde(default)]
    merged_at: Option<String>,
    #[serde(default)]
    merge_commit_sha: Option<String>,
    #[serde(default)]
    node_id: String,
    #[serde(default)]
    html_url: Option<String>,
    #[serde(default)]
    title: String,
    head: PullRef,
    base: PullRef,
    #[serde(default)]
    labels: Vec<Label>,
}

#[derive(Deserialize)]
struct PullRef {
    #[serde(rename = "ref")]
    name: String,
    sha: String,
    #[serde(default)]
    repo: Option<RepoName>,
}

#[derive(Deserialize)]
struct RepoName {
    full_name: String,
}

#[derive(Deserialize)]
struct Label {
    name: String,
}

/// An issue as far as the engine reads one. A label of an issue comes as an
/// object with a name or, in old answers, as the name alone.
#[derive(Deserialize)]
struct Issue {
    #[serde(default)]
    state: String,
    #[serde(default)]
    html_url: Option<String>,
    #[serde(default)]
    labels: Vec<Value>,
    #[serde(default)]
    pull_request: Option<Value>,
}

impl Issue {
    fn has_label(&self, wanted: &str) -> bool {
        self.labels.iter().any(|label| {
            label
                .as_str()
                .or_else(|| label["name"].as_str())
                .is_some_and(|name| name.eq_ignore_ascii_case(wanted))
        })
    }
}

#[derive(Deserialize)]
struct CheckRuns {
    #[serde(default)]
    total_count: usize,
    #[serde(default)]
    check_runs: Vec<CheckRun>,
}

#[derive(Deserialize)]
struct CheckRun {
    name: String,
    status: String,
    #[serde(default)]
    conclusion: Option<String>,
}

#[derive(Deserialize)]
struct CombinedStatus {
    #[serde(default)]
    statuses: Vec<CommitStatus>,
}

#[derive(Deserialize)]
struct CommitStatus {
    context: String,
    state: String,
}

#[derive(Deserialize)]
struct Comparison {
    #[serde(default)]
    ahead_by: u64,
    #[serde(default)]
    behind_by: u64,
    base_commit: CommitName,
}

#[derive(Deserialize)]
struct CommitName {
    sha: String,
}

#[derive(Deserialize)]
struct Comment {
    id: u64,
    #[serde(default)]
    body: Option<String>,
}

#[derive(Deserialize)]
struct Repository {
    full_name: String,
    #[serde(default)]
    archived: bool,
    #[serde(default)]
    allow_squash_merge: Option<bool>,
    #[serde(default)]
    permissions: Option<Permissions>,
}

#[derive(Deserialize)]
struct Permissions {
    #[serde(default)]
    push: bool,
}

/// What the token sees of the repository. `treadmill doctor` shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RepositoryView {
    /// `owner/name` as GitHub spells it.
    pub full_name: String,
    /// True when the repository is archived and takes no changes.
    pub archived: bool,
    /// Whether the token may push, when GitHub says.
    pub can_push: Option<bool>,
    /// Whether the repository allows squash merges, when GitHub says. It
    /// says so to those who may push.
    pub squash_allowed: Option<bool>,
}

/// What the token sees of the issue the campaign is steered from.
/// `treadmill doctor` shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ControlView {
    /// The number of the issue.
    pub number: u64,
    /// Whether the issue is open. The engine reads the labels of a closed
    /// issue all the same.
    pub open: bool,
    /// Whether it is a pull request, which GitHub counts among the issues.
    pub pull_request: bool,
    /// Whether it carries [`STOP_LABEL`].
    pub stop: bool,
    /// Where a person can look at it.
    pub url: Option<String>,
}

/// GitHub as a forge. See the module documentation.
pub struct GithubForge {
    options: GithubOptions,
    graphql_url: String,
    transport: Box<dyn Transport>,
}

impl std::fmt::Debug for GithubForge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GithubForge")
            .field("options", &self.options)
            .finish_non_exhaustive()
    }
}

/// What the forge said in an answer that is not a success, in one line.
fn said(response: &Response) -> String {
    let Ok(value) = serde_json::from_slice::<Value>(&response.body) else {
        return "no explanation".to_owned();
    };
    let mut text = value["message"].as_str().unwrap_or("").to_owned();
    for error in value["errors"].as_array().into_iter().flatten() {
        let detail = match error {
            Value::String(detail) => detail.clone(),
            other => match other["message"].as_str() {
                Some(message) => message.to_owned(),
                None => [&other["field"], &other["code"]]
                    .into_iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(" "),
            },
        };
        if !detail.is_empty() {
            if !text.is_empty() {
                text.push_str(": ");
            }
            text.push_str(&detail);
        }
    }
    if text.is_empty() {
        return "no explanation".to_owned();
    }
    let one_line: String = text
        .chars()
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .collect();
    clip(&one_line, MAX_REASON_BYTES).to_owned()
}

/// The answer as a refusal.
fn refused(response: &Response) -> ForgeError {
    let said = said(response);
    let reason = match response.status {
        401 => format!("the token was not accepted ({said})"),
        404 => {
            format!("{said}; GitHub also answers this when the token may not see the repository")
        }
        _ => said,
    };
    ForgeError::Refused {
        status: response.status,
        reason,
    }
}

/// Whether the answer says that GitHub takes no more requests for now, and
/// until when.
///
/// GitHub's rules: with `retry-after`, wait that many seconds; with
/// `x-ratelimit-remaining: 0`, wait until `x-ratelimit-reset`; otherwise
/// wait a minute or more.
fn rate_limited(response: &Response) -> Option<ForgeError> {
    if !matches!(response.status, 403 | 429) {
        return None;
    }
    let number = |name: &str| response.header(name)?.trim().parse::<u64>().ok();
    let retry_after = number("retry-after").map(Duration::from_secs);
    let used_up = number("x-ratelimit-remaining") == Some(0);
    let says_so = said(response).to_ascii_lowercase().contains("rate limit");
    if response.status == 429 || retry_after.is_some() || used_up || says_so {
        Some(ForgeError::RateLimited {
            retry_after,
            reset_at: if used_up {
                number("x-ratelimit-reset")
            } else {
                None
            },
        })
    } else {
        None
    }
}

fn parsed<T: DeserializeOwned>(response: &Response, what: &str) -> Result<T, ForgeError> {
    serde_json::from_slice(&response.body)
        .map_err(|error| ForgeError::Unexpected(format!("{what}: {error}")))
}

/// The first line of a commit message and the rest.
fn split_message(message: &str) -> (&str, &str) {
    let message = message.trim();
    match message.split_once('\n') {
        Some((title, body)) => (title.trim(), body.trim()),
        None => (message, ""),
    }
}

impl GithubForge {
    /// A forge for the repository `options` names, asked through
    /// `transport`.
    ///
    /// # Errors
    ///
    /// Returns [`ForgeError::InvalidRequest`] when the options cannot name
    /// a repository at a GitHub.
    pub fn new(options: GithubOptions, transport: Box<dyn Transport>) -> Result<Self, ForgeError> {
        let invalid = |what: String| Err(ForgeError::InvalidRequest(what));
        if !is_account_name(&options.owner) || !is_repository_name(&options.repo) {
            return invalid(format!(
                "{:?} is not a repository at GitHub; the form is owner/name",
                format!("{}/{}", options.owner, options.repo)
            ));
        }
        let api = options.api_url.trim_end_matches('/').to_owned();
        let well_formed = api
            .strip_prefix("https://")
            .or_else(|| api.strip_prefix("http://"))
            .is_some_and(|rest| {
                !rest.is_empty()
                    && !rest.chars().any(|character| {
                        character.is_control()
                            || character.is_whitespace()
                            || matches!(character, '?' | '#' | '@')
                    })
            });
        if !well_formed {
            return invalid(format!(
                "{:?} is not the address of a GitHub interface; the form is \
                 https://api.github.com or https://<host>/api/v3",
                options.api_url
            ));
        }
        if options.token.expose().trim().is_empty() {
            return invalid("the token for GitHub is empty".to_owned());
        }
        if options.control_issue == Some(0) {
            return invalid("0 is not the number of an issue".to_owned());
        }
        // GitHub Enterprise Server has REST at /api/v3 and GraphQL at
        // /api/graphql.
        let graphql_url = match api.strip_suffix("/v3") {
            Some(root) => format!("{root}/graphql"),
            None => format!("{api}/graphql"),
        };
        Ok(Self {
            options: GithubOptions {
                api_url: api,
                ..options
            },
            graphql_url,
            transport,
        })
    }

    /// `owner/name`.
    #[must_use]
    pub fn repository(&self) -> String {
        format!("{}/{}", self.options.owner, self.options.repo)
    }

    /// What the token sees of the repository. One request; nothing is
    /// changed.
    ///
    /// # Errors
    ///
    /// Returns an error when GitHub cannot be asked or refuses.
    pub fn view(&self) -> Result<RepositoryView, ForgeError> {
        let response = self.send(Method::Get, self.api(""), None)?;
        if response.status != 200 {
            return Err(refused(&response));
        }
        let repository: Repository = parsed(&response, "the repository")?;
        Ok(RepositoryView {
            full_name: repository.full_name,
            archived: repository.archived,
            can_push: repository.permissions.map(|permissions| permissions.push),
            squash_allowed: repository.allow_squash_merge,
        })
    }

    /// What the token sees of the issue the campaign is steered from, or
    /// `None` for a campaign without one. One request; nothing is changed.
    ///
    /// # Errors
    ///
    /// Returns an error when GitHub cannot be asked, and
    /// [`ForgeError::Refused`] with what to do about it when the issue is
    /// not there for this token.
    pub fn control(&self) -> Result<Option<ControlView>, ForgeError> {
        let Some(number) = self.options.control_issue else {
            return Ok(None);
        };
        let response = self.send(Method::Get, self.api(&format!("issues/{number}")), None)?;
        if response.status != 200 {
            return Err(self.no_control_issue(number, &response));
        }
        let issue: Issue = parsed(&response, "the control issue")?;
        Ok(Some(ControlView {
            number,
            open: issue.state != "closed",
            stop: issue.has_label(STOP_LABEL),
            pull_request: issue.pull_request.is_some(),
            url: issue.html_url,
        }))
    }

    /// The answer to a request about the control issue as a refusal that
    /// names the key of the configuration it comes from. A campaign whose
    /// control issue cannot be read does not know whether it was asked to
    /// rest, and whoever reads the error has to know what to repair.
    fn no_control_issue(&self, number: u64, response: &Response) -> ForgeError {
        let repository = self.repository();
        let reason = match response.status {
            301 => format!(
                "issue #{number} was moved out of {repository}; name an issue of this \
                 repository in forge.control_issue"
            ),
            404 => format!(
                "{repository} has no issue #{number} that this token may read \
                 (forge.control_issue); the token needs read access to issues"
            ),
            410 => format!(
                "issue #{number} of {repository} was deleted, or the repository keeps no \
                 issues; name another one in forge.control_issue, or take the key out"
            ),
            _ => return refused(response),
        };
        ForgeError::Refused {
            status: response.status,
            reason,
        }
    }

    /// Makes sure the repository has the label `name`. Returns whether it
    /// has: a repository that does not let this token make labels is not
    /// an error here, because whoever asks has another way to go on.
    fn ensure_label(&self, name: &str, looks: (&str, &str)) -> Result<bool, ForgeError> {
        let (color, description) = looks;
        let response = self.send(
            Method::Post,
            self.api("labels"),
            Some(&json!({"name": name, "color": color, "description": description})),
        )?;
        Ok(match response.status {
            201 => true,
            // There already: by an earlier call, or made by a person.
            422 => said(&response)
                .to_ascii_lowercase()
                .replace('_', " ")
                .contains("already exists"),
            _ => false,
        })
    }

    /// Puts the comment known by `marker` on issue `number`, which may be a
    /// pull request, replacing the earlier one with that marker. Returns
    /// whether anything was written, or `None` when there is no such issue.
    fn upsert(&self, number: u64, marker: &str, body: &str) -> Result<Option<bool>, ForgeError> {
        // The marker goes into an HTML comment, which `--` and `>` end.
        if marker.is_empty()
            || marker.len() > MAX_MARKER_LEN
            || marker.contains("--")
            || marker
                .chars()
                .any(|character| character.is_control() || matches!(character, '<' | '>'))
        {
            return Err(ForgeError::InvalidName(marker.to_owned()));
        }
        let line = format!("<!-- {marker} -->");
        let text = format!("{line}\n{}", clip(body, MAX_BODY_BYTES));

        for page in 1..=MAX_PAGES {
            let url = format!(
                "{}?per_page={PER_PAGE}&page={page}",
                self.api(&format!("issues/{number}/comments"))
            );
            let response = self.send(Method::Get, url, None)?;
            match response.status {
                200 => {}
                404 => return Ok(None),
                _ => return Err(refused(&response)),
            }
            let comments: Vec<Comment> = parsed(&response, "the comments")?;
            let count = comments.len();
            for comment in comments {
                let existing = comment.body.unwrap_or_default();
                if existing.lines().next().map(str::trim) != Some(line.as_str()) {
                    continue;
                }
                if existing.trim_end() == text.trim_end() {
                    return Ok(Some(false));
                }
                let response = self.send(
                    Method::Patch,
                    self.api(&format!("issues/comments/{}", comment.id)),
                    Some(&json!({"body": text})),
                )?;
                match response.status {
                    200 => return Ok(Some(true)),
                    // Somebody else's comment that copies the marker: the
                    // token may not change it, and it is not ours.
                    403 | 404 => {}
                    _ => return Err(refused(&response)),
                }
            }
            if count < PER_PAGE {
                break;
            }
        }

        let response = self.send(
            Method::Post,
            self.api(&format!("issues/{number}/comments")),
            Some(&json!({"body": text})),
        )?;
        match response.status {
            201 => Ok(Some(true)),
            404 => Ok(None),
            _ => Err(refused(&response)),
        }
    }

    /// The address of something in the repository: `api("pulls/7")`.
    fn api(&self, path: &str) -> String {
        let options = &self.options;
        let mut url = format!(
            "{}/repos/{}/{}",
            options.api_url,
            encoded(&options.owner),
            encoded(&options.repo)
        );
        if !path.is_empty() {
            url.push('/');
            url.push_str(path);
        }
        url
    }

    fn send(
        &self,
        method: Method,
        url: String,
        body: Option<&Value>,
    ) -> Result<Response, ForgeError> {
        let mut headers = vec![
            (
                "Accept".to_owned(),
                "application/vnd.github+json".to_owned(),
            ),
            ("X-GitHub-Api-Version".to_owned(), API_VERSION.to_owned()),
            ("User-Agent".to_owned(), self.options.user_agent.clone()),
        ];
        if body.is_some() {
            headers.push(("Content-Type".to_owned(), "application/json".to_owned()));
        }
        let request = Request {
            method,
            url,
            headers,
            authorization: Some(Secret::new(format!(
                "Bearer {}",
                self.options.token.expose().trim()
            ))),
            body: body.map(|body| body.to_string().into_bytes()),
        };
        let response = self.transport.send(&request)?;
        match rate_limited(&response) {
            Some(limited) => Err(limited),
            None => Ok(response),
        }
    }

    fn number(id: &ChangeId) -> Result<u64, ForgeError> {
        id.as_str()
            .parse::<u64>()
            .ok()
            .filter(|number| *number > 0 && id.as_str() == number.to_string())
            .ok_or_else(|| ForgeError::NoSuchChange(id.clone()))
    }

    fn pull(&self, id: &ChangeId) -> Result<Pull, ForgeError> {
        let number = Self::number(id)?;
        let response = self.send(Method::Get, self.api(&format!("pulls/{number}")), None)?;
        match response.status {
            200 => parsed(&response, "the pull request"),
            404 => Err(ForgeError::NoSuchChange(id.clone())),
            _ => Err(refused(&response)),
        }
    }

    /// The pull requests from the branch `head` of this repository, newest
    /// first.
    fn pulls_of(&self, head: &str, state: &str) -> Result<Vec<Pull>, ForgeError> {
        let url = format!(
            "{}?state={state}&head={}&sort=created&direction=desc&per_page=30",
            self.api("pulls"),
            encoded(&format!("{}:{head}", self.options.owner)),
        );
        let response = self.send(Method::Get, url, None)?;
        if response.status != 200 {
            return Err(refused(&response));
        }
        let pulls: Vec<Pull> = parsed(&response, "the list of pull requests")?;
        let here = self.repository();
        Ok(pulls
            .into_iter()
            .filter(|pull| {
                pull.head.name == head
                    && pull
                        .head
                        .repo
                        .as_ref()
                        .is_none_or(|repo| repo.full_name.eq_ignore_ascii_case(&here))
            })
            .collect())
    }

    fn change(pull: &Pull) -> Change {
        let state = if pull.state == "open" {
            ChangeState::Open
        } else if pull.merged == Some(true) || pull.merged_at.is_some() {
            ChangeState::Merged {
                commit: pull
                    .merge_commit_sha
                    .as_deref()
                    .and_then(|sha| sha.parse().ok()),
            }
        } else {
            ChangeState::Closed { reason: None }
        };
        Change {
            id: ChangeId::new(pull.number.to_string()),
            head: pull.head.name.clone(),
            base: pull.base.name.clone(),
            title: pull.title.clone(),
            draft: pull.draft,
            state,
            head_commit: pull.head.sha.parse().ok(),
            held: pull
                .labels
                .iter()
                .any(|label| label.name.eq_ignore_ascii_case(HOLD_LABEL)),
            flagged: pull
                .labels
                .iter()
                .any(|label| label.name.eq_ignore_ascii_case(NEEDS_HUMAN_LABEL)),
            url: pull.html_url.clone(),
        }
    }

    /// What a merge request comes to without asking GitHub to merge: the
    /// change is merged or closed already, is a draft, or its head is not
    /// the commit that is meant.
    fn settled(pull: &Pull, request: &MergeRequest) -> Option<MergeResult> {
        let change = Self::change(pull);
        match change.state {
            ChangeState::Merged { commit } => return Some(MergeResult::Merged { commit }),
            ChangeState::Closed { .. } => {
                return Some(MergeResult::NotMergeable {
                    reason: "the pull request is closed".to_owned(),
                });
            }
            ChangeState::Open => {}
        }
        if change.head_commit.as_ref() != Some(&request.expected_head) {
            return Some(MergeResult::HeadMoved {
                actual: change.head_commit,
            });
        }
        if change.draft {
            return Some(MergeResult::NotMergeable {
                reason: "the pull request is a draft".to_owned(),
            });
        }
        None
    }

    fn create(&self, spec: &ChangeSpec, draft: bool) -> Result<Response, ForgeError> {
        self.send(
            Method::Post,
            self.api("pulls"),
            Some(&json!({
                "title": spec.title,
                "head": spec.head,
                "base": spec.base,
                "body": clip(&spec.body, MAX_BODY_BYTES),
                "draft": draft,
            })),
        )
    }

    fn graphql(&self, query: &str, variables: &Value) -> Result<(), ForgeError> {
        let response = self.send(
            Method::Post,
            self.graphql_url.clone(),
            Some(&json!({"query": query, "variables": variables})),
        )?;
        if response.status != 200 {
            return Err(refused(&response));
        }
        let answer: Value = parsed(&response, "the answer to a GraphQL request")?;
        match answer["errors"]
            .as_array()
            .and_then(|errors| errors.first())
        {
            None => Ok(()),
            Some(error) => Err(ForgeError::Refused {
                status: 200,
                reason: clip(
                    error["message"].as_str().unwrap_or("no explanation"),
                    MAX_REASON_BYTES,
                )
                .to_owned(),
            }),
        }
    }
}

impl Forge for GithubForge {
    fn kind(&self) -> &'static str {
        "github"
    }

    fn find_change(&self, head: &str) -> Result<Option<Change>, ForgeError> {
        if !is_valid_branch_name(head) {
            return Err(ForgeError::InvalidName(head.to_owned()));
        }
        let pulls = self.pulls_of(head, "all")?;
        // The open one when there is one; GitHub allows one per base.
        let chosen = pulls
            .iter()
            .find(|pull| pull.state == "open")
            .or_else(|| pulls.first());
        Ok(chosen.map(Self::change))
    }

    fn open_change(&self, spec: &ChangeSpec) -> Result<Change, ForgeError> {
        for name in [&spec.head, &spec.base] {
            if !is_valid_branch_name(name) {
                return Err(ForgeError::InvalidName(name.clone()));
            }
        }
        if spec.head == spec.base {
            return Err(ForgeError::InvalidRequest(format!(
                "a change from {} to itself",
                spec.head
            )));
        }
        let open = |forge: &Self| -> Result<Option<Change>, ForgeError> {
            Ok(forge
                .pulls_of(&spec.head, "open")?
                .first()
                .map(Self::change))
        };
        if let Some(change) = open(self)? {
            return Ok(change);
        }

        let mut response = self.create(spec, spec.draft)?;
        if response.status == 422 && spec.draft {
            let said = said(&response).to_ascii_lowercase();
            // Some plans have no drafts for private repositories.
            if said.contains("draft") && said.contains("not supported") {
                response = self.create(spec, false)?;
            }
        }
        match response.status {
            201 => Ok(Self::change(&parsed::<Pull>(
                &response,
                "the new pull request",
            )?)),
            422 => {
                let said = said(&response);
                let lower = said.to_ascii_lowercase();
                if lower.contains("already exists") {
                    // Opened between the look and the request, by an engine
                    // that died or by a person.
                    return open(self)?.ok_or_else(|| {
                        ForgeError::Unexpected(format!(
                            "GitHub says a pull request for {} exists and lists none",
                            spec.head
                        ))
                    });
                }
                if lower.contains("no commits between") {
                    return Err(ForgeError::NothingToMerge {
                        head: spec.head.clone(),
                        base: spec.base.clone(),
                    });
                }
                for (field, branch) in [("head", &spec.head), ("base", &spec.base)] {
                    if lower.contains(&format!("{field} invalid")) {
                        return Err(ForgeError::NoSuchBranch {
                            branch: branch.clone(),
                        });
                    }
                }
                Err(ForgeError::Refused {
                    status: 422,
                    reason: said,
                })
            }
            _ => Err(refused(&response)),
        }
    }

    fn set_draft(&self, id: &ChangeId, draft: bool) -> Result<(), ForgeError> {
        let pull = self.pull(id)?;
        let change = Self::change(&pull);
        if !matches!(change.state, ChangeState::Open) {
            return Err(ForgeError::NotOpen {
                id: id.clone(),
                state: change.state.name(),
            });
        }
        if change.draft == draft {
            return Ok(());
        }
        let mutation = if draft {
            "mutation($id: ID!) { convertPullRequestToDraft(input: {pullRequestId: $id}) { \
             pullRequest { isDraft } } }"
        } else {
            "mutation($id: ID!) { markPullRequestReadyForReview(input: {pullRequestId: $id}) { \
             pullRequest { isDraft } } }"
        };
        self.graphql(mutation, &json!({"id": pull.node_id}))
    }

    fn checks(&self, id: &ChangeId) -> Result<CheckSummary, ForgeError> {
        let pull = self.pull(id)?;
        let commit = encoded(&pull.head.sha);
        let mut summary = CheckSummary::default();

        let mut seen = 0;
        for page in 1..=MAX_PAGES {
            let url = format!(
                "{}?per_page={PER_PAGE}&page={page}",
                self.api(&format!("commits/{commit}/check-runs"))
            );
            let response = self.send(Method::Get, url, None)?;
            if response.status != 200 {
                return Err(refused(&response));
            }
            let runs: CheckRuns = parsed(&response, "the check runs")?;
            let count = runs.check_runs.len();
            seen += count;
            for run in runs.check_runs {
                let list = if run.status != "completed" {
                    &mut summary.pending
                } else if matches!(
                    run.conclusion.as_deref(),
                    Some("success" | "neutral" | "skipped")
                ) {
                    &mut summary.passed
                } else {
                    // Failure, cancelled, timed out, action required, stale,
                    // and whatever GitHub adds: not a success.
                    &mut summary.failed
                };
                list.push(run.name);
            }
            if count < PER_PAGE || seen >= runs.total_count {
                break;
            }
        }

        for page in 1..=MAX_PAGES {
            let url = format!(
                "{}?per_page={PER_PAGE}&page={page}",
                self.api(&format!("commits/{commit}/status"))
            );
            let response = self.send(Method::Get, url, None)?;
            if response.status != 200 {
                return Err(refused(&response));
            }
            let combined: CombinedStatus = parsed(&response, "the commit statuses")?;
            let count = combined.statuses.len();
            for status in combined.statuses {
                let list = match status.state.as_str() {
                    "success" => &mut summary.passed,
                    "pending" => &mut summary.pending,
                    _ => &mut summary.failed,
                };
                list.push(status.context);
            }
            if count < PER_PAGE {
                break;
            }
        }

        for list in [
            &mut summary.passed,
            &mut summary.failed,
            &mut summary.pending,
        ] {
            list.sort();
            list.dedup();
        }
        Ok(summary)
    }

    fn merge(&self, id: &ChangeId, request: &MergeRequest) -> Result<MergeResult, ForgeError> {
        let number = Self::number(id)?;
        let pull = self.pull(id)?;
        if let Some(result) = Self::settled(&pull, request) {
            return Ok(result);
        }

        let head = request.expected_head.as_str();
        let url = self.api(&format!(
            "compare/{}...{}",
            encoded_ref(&pull.base.name),
            encoded(head)
        ));
        let response = self.send(Method::Get, url, None)?;
        if response.status != 200 {
            return Err(refused(&response));
        }
        let comparison: Comparison = parsed(&response, "the comparison with the base branch")?;
        if comparison.behind_by > 0 {
            let base: Oid = comparison.base_commit.sha.parse().map_err(|_| {
                ForgeError::Unexpected(
                    "the comparison with the base branch names no commit".to_owned(),
                )
            })?;
            return Ok(MergeResult::Behind { base });
        }
        if comparison.ahead_by == 0 {
            return Ok(MergeResult::NotMergeable {
                reason: "the branch has nothing that the base branch lacks".to_owned(),
            });
        }

        let (title, body) = split_message(&request.message);
        let response = self.send(
            Method::Put,
            self.api(&format!("pulls/{number}/merge")),
            Some(&json!({
                "sha": head,
                "merge_method": "squash",
                "commit_title": clip(title, MAX_SUBJECT_BYTES),
                "commit_message": clip(body, MAX_BODY_BYTES),
            })),
        )?;
        match response.status {
            200 => {
                let answer: Value = parsed(&response, "the answer to the merge")?;
                Ok(MergeResult::Merged {
                    commit: answer["sha"].as_str().and_then(|sha| sha.parse().ok()),
                })
            }
            405 | 409 | 422 => {
                // Not merged by this request. Something may have happened
                // in between that explains it.
                let again = self.pull(id)?;
                if let Some(result) = Self::settled(&again, request) {
                    return Ok(result);
                }
                let said = said(&response);
                if said
                    .to_ascii_lowercase()
                    .contains("base branch was modified")
                {
                    // GitHub's word for "ask again": the next try compares
                    // with the base branch as it is then.
                    return Err(ForgeError::Refused {
                        status: response.status,
                        reason: said,
                    });
                }
                Ok(MergeResult::NotMergeable { reason: said })
            }
            _ => Err(refused(&response)),
        }
    }

    fn close(&self, id: &ChangeId, reason: &str) -> Result<(), ForgeError> {
        let number = Self::number(id)?;
        let change = Self::change(&self.pull(id)?);
        match change.state {
            ChangeState::Merged { .. } => {
                return Err(ForgeError::NotOpen {
                    id: id.clone(),
                    state: "merged",
                });
            }
            ChangeState::Closed { .. } => return Ok(()),
            ChangeState::Open => {}
        }
        if !reason.trim().is_empty() {
            self.upsert_comment(
                id,
                CLOSED_MARKER,
                &format!("Closed without merging: {}", reason.trim()),
            )?;
        }
        let response = self.send(
            Method::Patch,
            self.api(&format!("pulls/{number}")),
            Some(&json!({"state": "closed"})),
        )?;
        match response.status {
            200 => Ok(()),
            404 => Err(ForgeError::NoSuchChange(id.clone())),
            _ => Err(refused(&response)),
        }
    }

    fn upsert_comment(&self, id: &ChangeId, marker: &str, body: &str) -> Result<(), ForgeError> {
        let number = Self::number(id)?;
        match self.upsert(number, marker, body)? {
            Some(_) => Ok(()),
            None => Err(ForgeError::NoSuchChange(id.clone())),
        }
    }

    fn flag(&self, id: &ChangeId) -> Result<(), ForgeError> {
        let number = Self::number(id)?;
        let add = || {
            self.send(
                Method::Post,
                self.api(&format!("issues/{number}/labels")),
                Some(&json!({"labels": [NEEDS_HUMAN_LABEL]})),
            )
        };
        let mut response = add()?;
        // GitHub's documentation does not say what becomes of a label the
        // repository does not have. Where it is refused, the label is made
        // and the request made once more.
        if matches!(response.status, 404 | 422)
            && self.ensure_label(NEEDS_HUMAN_LABEL, NEEDS_HUMAN_LABEL_LOOKS)?
        {
            response = add()?;
        }
        match response.status {
            200 => Ok(()),
            404 => Err(ForgeError::NoSuchChange(id.clone())),
            _ => Err(refused(&response)),
        }
    }

    fn control_signals(&self) -> Result<ControlSignals, ForgeError> {
        Ok(match self.control()? {
            None => ControlSignals::default(),
            Some(view) => ControlSignals {
                stop: view.stop,
                place: Some(ControlPlace {
                    name: format!("issue #{} of {}", view.number, self.repository()),
                    stop_signal: format!("the label `{STOP_LABEL}`"),
                }),
            },
        })
    }

    fn note_control(&self, marker: &str, body: &str) -> Result<(), ForgeError> {
        let Some(number) = self.options.control_issue else {
            return Ok(());
        };
        match self.upsert(number, marker, body)? {
            Some(true) => {
                // The note tells people which label to use. A label has to
                // exist before it can be picked, and a name typed by hand
                // can be typed wrong, which nobody would notice: the
                // campaign would simply go on. So the engine makes it. One
                // that cannot be made changes nothing about the note.
                match self.ensure_label(STOP_LABEL, STOP_LABEL_LOOKS) {
                    Err(error) if error.is_interruption() => Err(error),
                    _ => Ok(()),
                }
            }
            Some(false) => Ok(()),
            None => Err(ForgeError::Refused {
                status: 404,
                reason: format!(
                    "{} has no issue #{number} that this token may write to \
                     (forge.control_issue)",
                    self.repository()
                ),
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_repository_is_read_from_the_address_of_a_remote() {
        let cases = [
            (
                "https://github.com/acme/widgets.git",
                Some(("acme", "widgets")),
            ),
            ("https://github.com/acme/widgets", Some(("acme", "widgets"))),
            (
                "https://github.com/acme/widgets/",
                Some(("acme", "widgets")),
            ),
            ("git@github.com:acme/widgets.git", Some(("acme", "widgets"))),
            (
                "ssh://git@github.com/acme/widgets.git",
                Some(("acme", "widgets")),
            ),
            (
                "ssh://git@ghe.example:2222/acme/wid.gets",
                Some(("acme", "wid.gets")),
            ),
            ("https://github.com/acme", None),
            ("https://github.com/acme/widgets/extra", None),
            ("/srv/git/acme/widgets.git", None),
            ("../widgets", None),
            ("https://github.com/ac me/widgets", None),
            ("", None),
        ];
        for (remote, expected) in cases {
            assert_eq!(
                GithubOptions::repository_of_remote(remote),
                expected.map(|(owner, repo)| (owner.to_owned(), repo.to_owned())),
                "{remote}"
            );
        }
    }

    struct Nowhere;

    impl Transport for Nowhere {
        fn send(&self, _request: &Request) -> Result<Response, ForgeError> {
            Err(ForgeError::Interrupted)
        }
    }

    #[test]
    fn graphql_is_asked_where_each_kind_of_github_has_it() {
        let forge = |api: &str| {
            let options = GithubOptions {
                api_url: api.to_owned(),
                ..GithubOptions::new("acme", "widgets", Secret::new("t"))
            };
            GithubForge::new(options, Box::new(Nowhere)).unwrap()
        };
        assert_eq!(
            forge("https://api.github.com").graphql_url,
            "https://api.github.com/graphql"
        );
        assert_eq!(
            forge("https://ghe.example/api/v3/").graphql_url,
            "https://ghe.example/api/graphql"
        );
        assert_eq!(
            forge("https://ghe.example/api/v3").api("pulls/7"),
            "https://ghe.example/api/v3/repos/acme/widgets/pulls/7"
        );
    }

    #[test]
    fn parts_of_an_address_are_encoded() {
        assert_eq!(encoded("treadmill/i000007"), "treadmill%2Fi000007");
        assert_eq!(encoded("acme:topic"), "acme%3Atopic");
        assert_eq!(encoded("a-b_c.d~e"), "a-b_c.d~e");
        assert_eq!(encoded("가"), "%EA%B0%80");
        assert_eq!(encoded_ref("release/1.x#y"), "release/1.x%23y");
    }

    #[test]
    fn a_commit_message_is_split_into_title_and_body() {
        assert_eq!(
            split_message("Title\n\nBody\nmore\n"),
            ("Title", "Body\nmore")
        );
        assert_eq!(split_message("  Title only \n"), ("Title only", ""));
        assert_eq!(split_message(""), ("", ""));
    }

    fn answer(status: u16, headers: &[(&str, &str)], body: &str) -> Response {
        Response {
            status,
            headers: headers
                .iter()
                .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
                .collect(),
            body: body.as_bytes().to_vec(),
        }
    }

    #[test]
    fn a_used_up_limit_is_told_from_a_missing_permission() {
        // The primary limit: nothing remaining, and the time it resets.
        let limited = rate_limited(&answer(
            403,
            &[
                ("x-ratelimit-remaining", "0"),
                ("x-ratelimit-reset", "1900000000"),
            ],
            r#"{"message":"API rate limit exceeded for user ID 1."}"#,
        ));
        assert!(matches!(
            limited,
            Some(ForgeError::RateLimited {
                retry_after: None,
                reset_at: Some(1_900_000_000)
            })
        ));

        // A secondary limit: asked to stay away for a while.
        let limited = rate_limited(&answer(
            429,
            &[("retry-after", "60"), ("x-ratelimit-remaining", "4000")],
            r#"{"message":"You have exceeded a secondary rate limit."}"#,
        ));
        assert!(matches!(
            limited,
            Some(ForgeError::RateLimited { retry_after: Some(wait), reset_at: None })
                if wait == Duration::from_secs(60)
        ));

        // A secondary limit that says nothing more than that it is one.
        let limited = rate_limited(&answer(
            403,
            &[("x-ratelimit-remaining", "4000")],
            r#"{"message":"You have exceeded a secondary rate limit. Please wait."}"#,
        ));
        assert!(matches!(
            limited,
            Some(ForgeError::RateLimited {
                retry_after: None,
                reset_at: None
            })
        ));

        // A permission that is missing is not a limit, and neither is
        // anything with another status.
        let forbidden = answer(
            403,
            &[("x-ratelimit-remaining", "4000")],
            r#"{"message":"Resource not accessible by personal access token"}"#,
        );
        assert!(rate_limited(&forbidden).is_none());
        assert!(rate_limited(&answer(404, &[("x-ratelimit-remaining", "0")], "{}")).is_none());
    }

    #[test]
    fn what_the_forge_said_becomes_one_short_line() {
        let validation = answer(
            422,
            &[],
            r#"{"message":"Validation Failed","errors":[{"resource":"PullRequest","code":"custom","message":"No commits between main and topic"}]}"#,
        );
        assert_eq!(
            said(&validation),
            "Validation Failed: No commits between main and topic"
        );
        let field = answer(
            422,
            &[],
            r#"{"message":"Validation Failed","errors":[{"resource":"PullRequest","field":"head","code":"invalid"}]}"#,
        );
        assert_eq!(said(&field), "Validation Failed: head invalid");
        assert_eq!(said(&answer(500, &[], "<html>")), "no explanation");
        assert_eq!(said(&answer(500, &[], "{}")), "no explanation");
        let long = format!(r#"{{"message":"{}"}}"#, "x".repeat(1000));
        assert_eq!(said(&answer(500, &[], &long)).len(), MAX_REASON_BYTES);
        let lines = answer(400, &[], r#"{"message":"one\ntwo"}"#);
        assert_eq!(said(&lines), "one two");
    }
}
