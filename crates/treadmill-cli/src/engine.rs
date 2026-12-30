//! The commands that set the engine to work: `attach`, `tick`, `doctor`.

use std::cell::Cell;
use std::fmt::Write as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, mpsc};
use std::thread;
use std::time::Duration;

use serde::Serialize;
use serde_json::json;
use treadmill_core::{
    CampaignState, CampaignStatus, Config, DEFAULT_FORGE_TOKEN_ENV, DependencyPolicy, Event,
    ForgeConfig, GithubConfig, IdleReason, MergeMode, Policy, SURFACE_FILE, SandboxKind, Source,
    StepState, Timestamp, WAIT_CHECKS, WAIT_REVERT, WAIT_REVIEW, WAIT_STOP,
    address_holds_credential, is_valid_mirror_branch, parse_duration,
};
use treadmill_engine::mirror::{MirrorError, Mirrored};
use treadmill_engine::ports::{
    Forges, JournalMirror as _, MirrorState, PortError, RecordError, StopAction, StopRequest,
    Workspace as _,
};
use treadmill_engine::sandbox::{self, home_dir, sandbox_of};
use treadmill_engine::world::{
    FORGE_DIR, GitMirror, GitWorkspace, ProcessRunner, REPO_DIR, SCRATCH_DIR, SystemHost,
    mirror_error,
};
use treadmill_engine::{
    EngineError, TickEnd, TickOptions, TickReport, World, control, names, read_configuration,
};
use treadmill_forge::http::{
    CurlOptions, CurlTransport, Method, NETWORK_ENVIRONMENT, Request, Secret, Transport as _,
};
use treadmill_forge::{Forge, GithubForge, GithubOptions, LocalForge, STOP_LABEL};
use treadmill_git::{Credential, Git, Options as GitOptions, is_valid_branch_name};
use treadmill_ledger::RunLock;
use treadmill_proc::{Bounds, Bwrap, Cancel, Sandbox};

use crate::alert::{WEBHOOK_ENV, Webhook};
use crate::budget::{self, Used};
use crate::campaign::{AnchorPolicy, Campaign, Layout, replay_into};
use crate::cli::TickArgs;
use crate::commands::{Io, check_name, describe_halt, plural, report_open_notes};
use crate::error::CliError;
use crate::heartbeat::Heartbeat;
use crate::notify::Activity;
use crate::signals::cancel_on_termination;

/// How often a running tick looks for a request to stop.
const WATCH_INTERVAL: Duration = Duration::from_millis(250);

const NOT_ATTACHED: &str = "the campaign is not attached to a repository; attach one with \
                            `treadmill attach --repo <URL|DIR>`";

/// Turns what the user typed for `--repo` into what is recorded: a URL as
/// it is, a directory as its absolute path.
///
/// The engine runs from timers and services with working directories of
/// their own, so a relative path would mean something else every time.
pub(crate) fn repository(text: &str) -> Result<String, CliError> {
    let text = text.trim();
    if text.is_empty() {
        return Err(CliError::Usage("--repo must not be empty".to_owned()));
    }
    if text.chars().any(char::is_control) {
        return Err(CliError::Usage(
            "--repo must not contain control characters".to_owned(),
        ));
    }
    // An address is written down as it is: in the journal, in the engine's
    // repository, in messages. A credential has no place in it, and the
    // refusal does not repeat the address for the same reason.
    if address_holds_credential(text) {
        return Err(CliError::Usage(format!(
            "--repo: the address carries a user name or a password of its own. Give it without, \
             and put the token for an https remote into the environment variable \
             {DEFAULT_FORGE_TOKEN_ENV}"
        )));
    }
    // `https://host/x`, `ssh://host/x`, and the short form `user@host:x`.
    let before_slash = text.split('/').next().unwrap_or(text);
    if text.contains("://") || before_slash.contains(':') {
        return Ok(text.to_owned());
    }
    let path = Path::new(text);
    let absolute = path.canonicalize().map_err(|error| {
        CliError::Usage(format!(
            "--repo: {text:?} is neither a URL nor a directory that can be read: {error}"
        ))
    })?;
    if !absolute.is_dir() {
        return Err(CliError::Usage(format!(
            "--repo: {} is not a directory",
            absolute.display()
        )));
    }
    absolute.into_os_string().into_string().map_err(|_| {
        CliError::Usage("--repo: the path of the repository is not valid UTF-8".to_owned())
    })
}

/// Checks a base branch name and returns the event that attaches the
/// campaign.
pub(crate) fn attachment(repo: &str, base: &str) -> Result<Event, CliError> {
    let repo = repository(repo)?;
    let base = base.trim();
    if !is_valid_branch_name(base) {
        return Err(CliError::Usage(format!(
            "--base: {base:?} is not a usable branch name"
        )));
    }
    Ok(Event::CampaignAttached {
        repo,
        base: base.to_owned(),
    })
}

pub(crate) fn attach(
    layout: &Layout,
    expected: Option<&str>,
    repo: &str,
    base: &str,
    now: Timestamp,
    io: &mut Io<'_>,
) -> Result<(), CliError> {
    let event = attachment(repo, base)?;
    let Event::CampaignAttached { repo, base } = &event else {
        return Err(CliError::Internal("not an attachment".to_owned()));
    };
    let mut campaign = open(layout, expected, now, io)?;
    let before = campaign
        .state()
        .campaign
        .as_ref()
        .and_then(|info| info.source.clone());
    if let Some(old) = &before
        && old.repo == *repo
        && old.base == *base
    {
        return io.say(format_args!("already attached to {repo}, branch {base}"));
    }
    campaign.record(now, &event)?;
    match before {
        Some(old) => io.say(format_args!(
            "attached to {repo}, branch {base} (was {}, branch {})",
            old.repo, old.base
        )),
        None => io.say(format_args!("attached to {repo}, branch {base}")),
    }
}

/// Opens the campaign for writing. The caller decides what a busy lock
/// means.
fn open(
    layout: &Layout,
    expected: Option<&str>,
    now: Timestamp,
    io: &mut Io<'_>,
) -> Result<Campaign, CliError> {
    let (campaign, notes) = Campaign::open(layout, now, false, AnchorPolicy::Enforce)?;
    report_open_notes(&notes, io);
    if campaign.state().campaign.is_none() {
        return Err(CliError::NotAllowed(format!(
            "no campaign has been created in {}; create one with `treadmill init`",
            layout.root().display()
        )));
    }
    check_name(campaign.state(), expected)?;
    Ok(campaign)
}

/// The user name git presents with a token. GitHub looks at the token only.
const TOKEN_USERNAME: &str = "x-access-token";

/// What git presents to the remote of the campaign, when the remote is an
/// `https` address and the environment holds a token under the default
/// name.
///
/// The name is fixed here and not read from the configuration, because the
/// configuration is in the repository and the repository has to be fetched
/// first.
fn git_credential(remote: &str) -> Option<Credential> {
    let origin = Credential::origin_of(remote)?;
    let token = std::env::var(DEFAULT_FORGE_TOKEN_ENV).ok()?;
    Credential::new(&origin, TOKEN_USERNAME, token.trim())
}

/// How many different `[forge]` tables one tick works with.
const MAX_FORGES: usize = 4;

/// The forges of one campaign.
struct CliForges {
    local: LocalForge,
    /// The GitHub forges, each made when a configuration first asks for it,
    /// with the table it was made from. Iterations that are open at the
    /// same time can have started from different tables.
    github: [OnceLock<(GithubConfig, GithubForge)>; MAX_FORGES],
    /// The address of the campaign's repository.
    remote: String,
    scratch: PathBuf,
    cancel: Cancel,
}

impl CliForges {
    fn make_github(&self, config: &GithubConfig) -> Result<GithubForge, PortError> {
        let named = config
            .repo
            .as_deref()
            .and_then(|repo| repo.split_once('/'))
            .map(|(owner, name)| (owner.to_owned(), name.to_owned()));
        let Some((owner, name)) =
            named.or_else(|| GithubOptions::repository_of_remote(&self.remote))
        else {
            return Err(PortError::new(format!(
                "the address of the repository ({}) does not say which repository at GitHub is \
                 meant; set [forge] repo = \"owner/name\" in {}",
                self.remote,
                names::CONFIG_FILE
            )));
        };
        let token = match std::env::var(&config.token_env) {
            Ok(token) if !token.trim().is_empty() => token,
            Ok(_) | Err(std::env::VarError::NotPresent) => {
                return Err(PortError::new(format!(
                    "the environment variable {} is not set; it holds the token for GitHub \
                     ([forge] token_env)",
                    config.token_env
                )));
            }
            Err(std::env::VarError::NotUnicode(_)) => {
                return Err(PortError::new(format!(
                    "the environment variable {} does not hold text",
                    config.token_env
                )));
            }
        };
        let options = GithubOptions {
            api_url: config.api_url.clone(),
            control_issue: config.control_issue,
            ..GithubOptions::new(owner, name, Secret::new(token))
        };
        let transport = CurlTransport::new(CurlOptions::new(&self.scratch), self.cancel.clone());
        GithubForge::new(options, Box::new(transport))
            .map_err(|error| PortError::from_error(&error))
    }

    /// The GitHub forge for `config`.
    fn github(&self, config: &GithubConfig) -> Result<&GithubForge, PortError> {
        for slot in &self.github {
            if slot.get().is_none() {
                let forge = self.make_github(config)?;
                let _ = slot.set((config.clone(), forge));
            }
            if let Some((made_for, forge)) = slot.get()
                && made_for == config
            {
                return Ok(forge);
            }
        }
        Err(PortError::new(format!(
            "the [forge] table changed more than {} times while the engine ran; the next tick \
             works with the new one",
            MAX_FORGES - 1
        )))
    }
}

impl Forges for CliForges {
    fn select(&self, config: &ForgeConfig) -> Result<&dyn Forge, PortError> {
        match config {
            ForgeConfig::Local => Ok(&self.local),
            ForgeConfig::Github(github) => Ok(self.github(github)?),
        }
    }
}

/// Git as the engine runs it for the repository at `remote`, with its
/// short-lived files below the state directory `root`.
fn engine_git(root: &Path, remote: &str, cancel: Cancel) -> Arc<Git> {
    let mut options = GitOptions::new(root.join(SCRATCH_DIR));
    // How this machine reaches the network, and the agent that holds its
    // ssh keys.
    options.env_allow = NETWORK_ENVIRONMENT
        .iter()
        .chain(&["SSH_AUTH_SOCK", "GIT_SSL_CAINFO"])
        .map(|name| (*name).to_owned())
        .collect();
    options.credential = git_credential(remote);
    Arc::new(Git::new(options, cancel))
}

/// The limits the engine goes by, as the last tick found them: from the
/// configuration at the commit of the base branch that the engine's
/// repository knows, or at the one the open iteration started from. Reaches
/// for nothing outside this machine. `None` before the first tick.
pub(crate) fn policy_on_disk(
    layout: &Layout,
    state: &CampaignState,
) -> Result<Option<Policy>, String> {
    let root = layout.root();
    let Some(source) = state
        .campaign
        .as_ref()
        .and_then(|info| info.source.as_ref())
    else {
        return Ok(None);
    };
    let repo = root.join(REPO_DIR);
    if !repo.is_dir() {
        return Ok(None);
    }
    let git = engine_git(root, &source.repo, Cancel::new());
    let pinned = state
        .current()
        .and_then(|iteration| match iteration.steps.get("plan.tree") {
            Some(StepState::Done { result }) => result.get("base")?.as_str()?.parse().ok(),
            _ => None,
        });
    let known = match pinned {
        Some(pinned) => Some(pinned),
        None => git
            .tracking_head(&repo, names::REMOTE, &source.base)
            .map_err(|error| error.to_string())?,
    };
    let Some(commit) = known else {
        return Ok(None);
    };
    let Some(bytes) = git
        .read_file(&repo, &commit, names::CONFIG_FILE)
        .map_err(|error| error.to_string())?
    else {
        return Err(format!("no {} on the base branch", names::CONFIG_FILE));
    };
    let surface = git
        .read_file(&repo, &commit, SURFACE_FILE)
        .map_err(|error| error.to_string())?;
    let surface = surface.as_deref().map(String::from_utf8_lossy);
    Config::from_files(&String::from_utf8_lossy(&bytes), surface.as_deref())
        .map(|config| Some(config.policy))
        .map_err(|error| error.to_string())
}

/// The real world of one campaign: its repository, its forges, its machine.
struct Parts {
    source: Source,
    git: Arc<Git>,
    workspace: GitWorkspace,
    forges: CliForges,
    mirror: GitMirror,
    host: SystemHost,
}

impl Parts {
    fn new(layout: &Layout, state: &CampaignState, cancel: Cancel) -> Result<Self, CliError> {
        let source = state
            .campaign
            .as_ref()
            .and_then(|info| info.source.clone())
            .ok_or_else(|| CliError::NotAllowed(NOT_ATTACHED.to_owned()))?;
        let root = layout.root();
        let scratch = root.join(SCRATCH_DIR);
        let git = engine_git(root, &source.repo, cancel.clone());
        let workspace = GitWorkspace::in_state_dir(Arc::clone(&git), root, source.base.clone());
        let mirror = GitMirror::new(
            Arc::clone(&git),
            workspace.repo(),
            layout.ledger_dir(),
            &scratch,
        );
        let local = LocalForge::new(
            Arc::clone(&git),
            workspace.repo(),
            names::REMOTE,
            root.join(FORGE_DIR),
        );
        Ok(Self {
            forges: CliForges {
                local,
                github: [const { OnceLock::new() }; MAX_FORGES],
                remote: source.repo.clone(),
                scratch,
                cancel,
            },
            source,
            git,
            workspace,
            mirror,
            host: SystemHost::new(root),
        })
    }
}

fn world_error(error: &(dyn std::error::Error + 'static)) -> CliError {
    CliError::World(PortError::from_error(error).message)
}

/// What an error of the engine means on the command line.
fn from_engine(error: EngineError) -> CliError {
    match error {
        EngineError::NotAttached => CliError::NotAllowed(NOT_ATTACHED.to_owned()),
        EngineError::Config(text) => CliError::CampaignConfig(format!(
            "the configuration of the campaign cannot be used: {text}"
        )),
        // The ledger's own error comes back as it was, with its exit code.
        EngineError::Ledger(RecordError::Storage(inner)) => match inner.downcast::<CliError>() {
            Ok(error) => *error,
            Err(other) => CliError::Internal(other.to_string()),
        },
        EngineError::Ledger(refused @ RecordError::Refused { .. }) => {
            CliError::Internal(refused.to_string())
        }
        EngineError::Port(error) => CliError::World(error.message),
        EngineError::Forge(error) => world_error(&error),
    }
}

/// Watches for a request to stop while a tick runs, and passes it on to
/// whatever the tick is running.
///
/// A request to pause needs no watcher: the engine sees it before its next
/// step. A request to stop is for the step that is running now, which may
/// be an agent an hour into its work, and only the cancel flag reaches
/// that.
struct Watcher {
    /// Dropping this end wakes the thread and ends it.
    stop: Option<mpsc::Sender<()>>,
    thread: Option<thread::JoinHandle<()>>,
}

impl Watcher {
    /// `outer` is the flag of whoever runs the ticks, when that is not the
    /// tick itself. Once it is set, the tick is to end as well.
    fn start(state_dir: &Path, cancel: Cancel, outer: Option<Cancel>) -> Self {
        let (stop, stopped) = mpsc::channel::<()>();
        let dir = state_dir.to_owned();
        let thread = thread::spawn(move || {
            loop {
                if outer.as_ref().is_some_and(Cancel::is_cancelled)
                    || control::read_request(&dir)
                        .is_some_and(|request| request.action == StopAction::Stop)
                {
                    cancel.cancel();
                    return;
                }
                match stopped.recv_timeout(WATCH_INTERVAL) {
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    // The tick is over.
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

impl Drop for Watcher {
    fn drop(&mut self) {
        drop(self.stop.take());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Where the campaign stands after a tick, in a sentence.
fn describe_end(end: &TickEnd, state: &CampaignState) -> String {
    // The iteration that waits for `reason`: the one whose wait ended the
    // tick, when there are several.
    let waiting = |reason: &str| {
        let nearest = state.nearest_wait().into_iter();
        let all = state.waits.iter().map(|(iter, wait)| (Some(*iter), wait));
        nearest
            .chain(all)
            .filter(|(_, wait)| wait.reason == reason)
            .find_map(|(iter, _)| iter)
            .unwrap_or_else(|| state.next_iter.saturating_sub(1))
    };
    match end {
        TickEnd::Idle {
            reason: IdleReason::Halted,
        } => match &state.status {
            CampaignStatus::Halted { reason, .. } => {
                format!("the campaign is halted ({})", describe_halt(reason))
            }
            _ => "the campaign is halted".to_owned(),
        },
        TickEnd::Idle {
            reason: IdleReason::Paused,
        } => match &state.status {
            CampaignStatus::Paused { reason, .. } => {
                format!("the campaign is paused ({reason})")
            }
            _ => "the campaign is paused".to_owned(),
        },
        TickEnd::Idle {
            reason: IdleReason::NotCreated,
        } => "there is no campaign".to_owned(),
        TickEnd::Waiting {
            until: Some(until),
            reason,
        } if reason == WAIT_CHECKS => format!(
            "waiting for the forge's checks on the change of iteration {}; the next look is due \
             at {until}",
            waiting(reason)
        ),
        TickEnd::Waiting {
            until: Some(until),
            reason,
        } if reason == WAIT_REVIEW => {
            let iter = waiting(reason);
            format!(
                "waiting for a person to decide the change of iteration {iter} (branch {}); the \
                 forge takes no more requests for now, and the next look at the change is due \
                 at {until}",
                names::branch(iter)
            )
        }
        TickEnd::Waiting {
            until: Some(until),
            reason,
        } if reason == WAIT_REVERT => {
            let iter = waiting(reason);
            format!(
                "waiting for a person to decide the change that undoes the merge of iteration \
                 {iter} (branch {}); the forge takes no more requests for now, and the next \
                 look at the change is due at {until}",
                names::revert_branch(iter)
            )
        }
        TickEnd::Waiting {
            until: Some(until),
            reason,
        } if reason == WAIT_STOP => format!(
            "resting, because a person asked for it at the forge; the forge takes no more \
             requests for now, and the next look at the request is due at {until}"
        ),
        TickEnd::Waiting {
            until: Some(until),
            reason,
        } => format!("waiting until {until} ({reason})"),
        TickEnd::Waiting {
            until: None,
            reason,
        } if reason == WAIT_STOP => "resting, because a person asked for it at the forge: the \
                                     stop signal is on the place the campaign is steered from \
                                     ([forge] control_issue). The campaign goes on by itself \
                                     at the first tick after the signal is taken off"
            .to_owned(),
        TickEnd::Waiting {
            until: None,
            reason,
        } if reason == WAIT_REVIEW => {
            let iter = waiting(reason);
            format!(
                "waiting for a person to decide the change of iteration {iter} (branch {}): \
                 merge it into the base branch, or delete the branch to turn it down",
                names::branch(iter)
            )
        }
        TickEnd::Waiting {
            until: None,
            reason,
        } if reason == WAIT_REVERT => {
            let iter = waiting(reason);
            format!(
                "the merge of iteration {iter} left the base branch failing the gates; waiting \
                 for a person to decide the change that undoes it (branch {}): merge it to put \
                 the base branch back, or close it once the base branch is repaired in another \
                 way",
                names::revert_branch(iter)
            )
        }
        TickEnd::Waiting {
            until: None,
            reason,
        } => format!("waiting for {reason}"),
        TickEnd::Paused { reason } => {
            format!("paused at an operator's request ({reason})")
        }
        TickEnd::Interrupted => "stopped before the campaign came to rest".to_owned(),
        TickEnd::TimeLimit => "the time limit of the tick was reached".to_owned(),
        TickEnd::IterationLimit => "the iteration limit of the tick was reached".to_owned(),
    }
}

pub(crate) fn tick(
    layout: &Layout,
    expected: Option<&str>,
    args: &TickArgs,
    now: Timestamp,
    io: &mut Io<'_>,
) -> Result<(), CliError> {
    let cancel = cancel_on_termination()?;
    let ended = tick_under(layout, expected, args, now, io, &cancel, None)?;
    ended.failed.map_or(Ok(()), Err)
}

/// Sends what the tick recorded that a person should hear of to the
/// webhook, when the machine has one. An alert that does not arrive is a
/// warning and nothing more: the record is in the ledger, `status` shows
/// it, and a halted campaign is what the watchdog reports for as long as
/// it lasts.
fn send_alerts(layout: &Layout, campaign: &mut Campaign, io: &mut Io<'_>) {
    let alerts = campaign.take_alerts();
    if alerts.is_empty() {
        return;
    }
    let Some(webhook) = Webhook::to(
        std::env::var_os(WEBHOOK_ENV).as_deref(),
        &layout.root().join(SCRATCH_DIR),
        Cancel::new(),
    ) else {
        return;
    };
    let name = campaign
        .state()
        .campaign
        .as_ref()
        .map_or_else(|| "?".to_owned(), |info| info.name.clone());
    // Each alert is dated as its record is: a tick can run for hours, and
    // what it sends at its end did not happen when it began.
    for (at, alert) in &alerts {
        if let Err(why) = webhook.send(&name, *at, alert) {
            io.note(format_args!("warning: {why}"));
        }
    }
}

/// How a tick ended, for whoever decides when the next one is due.
#[derive(Debug)]
pub(crate) struct Ended {
    /// Iterations the tick finished.
    pub(crate) iterations: u64,
    /// When the campaign's wait ends by itself, if it waits for a time.
    pub(crate) wake_at: Option<Timestamp>,
    /// What a scheduler should hear of although the tick did its part: a
    /// step that waits to be tried again, or a campaign that is halted.
    pub(crate) failed: Option<CliError>,
    /// Whether the time limit ended the tick, so that there is more to do.
    pub(crate) cut_short: bool,
    /// The campaign in a sentence.
    pub(crate) summary: String,
}

/// Who runs ticks one after another, and what it wants from each.
pub(crate) struct Keeper<'a> {
    /// Set when the keeper itself is told to end. The tick's own flag is
    /// separate, because a request to stop one step must not end the
    /// keeper.
    pub(crate) terminate: &'a Cancel,
    /// Told about every record.
    pub(crate) activity: &'a Activity,
}

/// One tick. `cancel` ends the step that is running.
pub(crate) fn tick_under(
    layout: &Layout,
    expected: Option<&str>,
    args: &TickArgs,
    now: Timestamp,
    io: &mut Io<'_>,
    cancel: &Cancel,
    keeper: Option<&Keeper<'_>>,
) -> Result<Ended, CliError> {
    let time_limit = args
        .time_limit
        .as_deref()
        .map(|text| match parse_duration(text) {
            Ok(limit) if limit.is_zero() => Err("must be longer than zero".to_owned()),
            other => other,
        })
        .transpose()
        .map_err(|message| CliError::Usage(format!("--time-limit: {message}")))?;
    if args.max_iterations == Some(0) {
        return Err(CliError::Usage(
            "--max-iterations: must be at least 1".to_owned(),
        ));
    }

    let mut campaign = match open(layout, expected, now, io) {
        // Ticks come from a timer, and the one before this may still be at
        // work. That is the normal case, not a failure.
        Err(CliError::Busy { holder, .. }) => {
            if args.json {
                io.json(&json!({"end": {"end": "busy"}, "engine_pid": holder}))?;
            }
            io.note(format_args!(
                "another treadmill process{} is at work on the campaign; this tick leaves it to \
                 that one",
                holder.map_or_else(String::new, |pid| format!(" ({pid})"))
            ));
            return Ok(Ended {
                iterations: 0,
                wake_at: None,
                failed: None,
                cut_short: false,
                summary: "another treadmill process is at work on the campaign".to_owned(),
            });
        }
        other => other?,
    };

    let parts = Parts::new(layout, campaign.state(), cancel.clone())?;
    parts
        .git
        .check_version()
        .map_err(|error| CliError::Usage(PortError::from_error(&error).message))?;
    parts
        .workspace
        .prepare(&parts.source.repo)
        .map_err(|error| CliError::World(error.message))?;

    let result = {
        let _watcher = Watcher::start(
            layout.root(),
            cancel.clone(),
            keeper.map(|keeper| keeper.terminate.clone()),
        );
        // The sign of life is given while the engine has the campaign, and
        // ends with a last word when it lets go.
        let (_heartbeat, pulse) = Heartbeat::start(
            layout.root(),
            now,
            campaign.seq(),
            campaign.state(),
            keeper.map(|keeper| keeper.activity.clone()),
        );
        campaign.watch(pulse);
        treadmill_engine::tick(
            World {
                host: &parts.host,
                ledger: &mut campaign,
                workspace: &parts.workspace,
                runner: &ProcessRunner,
                forges: &parts.forges,
                mirror: &parts.mirror,
                cancel,
            },
            &TickOptions {
                time_limit,
                max_iterations: args.max_iterations,
                turns: None,
            },
        )
    };
    // What the tick handed over to a person is told whether or not the
    // tick itself ended well: the records are made.
    send_alerts(layout, &mut campaign, io);
    let report = result.map_err(from_engine)?;
    // The limits are for the reader's information here. Where they cannot
    // be read, the tick has said so in its own words.
    let used = policy_on_disk(layout, campaign.state())
        .ok()
        .flatten()
        .map(|policy| {
            budget::used(
                campaign.state(),
                &policy.budget,
                treadmill_engine::ports::Host::now(&parts.host),
            )
        })
        .unwrap_or_default();
    show_tick(&report, campaign.state(), &used, args.json, io)?;
    // Said on standard error either way: a timer's log keeps it.
    for warning in &report.warnings {
        io.note(format_args!("warning: {warning}"));
    }

    let failed = if let Some(trouble) = report.trouble.clone() {
        Some(CliError::Trouble(trouble))
    } else if let (
        TickEnd::Idle {
            reason: IdleReason::Halted,
        },
        CampaignStatus::Halted { reason, .. },
    ) = (&report.end, &campaign.state().status)
    {
        Some(CliError::Halted(describe_halt(reason)))
    } else {
        None
    };
    Ok(Ended {
        iterations: report.iterations,
        wake_at: campaign
            .state()
            .nearest_wait()
            .and_then(|(_, wait)| wait.until),
        failed,
        cut_short: matches!(report.end, TickEnd::TimeLimit),
        summary: describe_end(&report.end, campaign.state()),
    })
}

fn show_tick(
    report: &TickReport,
    state: &CampaignState,
    used: &[Used],
    as_json: bool,
    io: &mut Io<'_>,
) -> Result<(), CliError> {
    if as_json {
        return io.json(&json!({
            "end": report.end,
            "budget": used,
            "iterations": report.iterations,
            "records": report.records,
            "trouble": report.trouble,
            "warnings": report.warnings,
            "status": state.status,
            "totals": state.totals,
            "next_iteration": state.next_iter,
        }));
    }
    io.say(format_args!(
        "tick: {} finished, {} written",
        plural(report.iterations, "iteration", "iterations"),
        plural(report.records, "record", "records"),
    ))?;
    for budget in used {
        io.say(format_args!("used: {}", budget.line()))?;
    }
    io.say(format_args!("now:  {}", describe_end(&report.end, state)))
}

// ---------------------------------------------------------------------------
// ledger restore
// ---------------------------------------------------------------------------

/// The reason of the pause a restored campaign is left in.
const RESTORED_PAUSE: &str = "restored from the copy of the journal; resume when the engine that \
                              wrote the copy is stopped for good";

/// What the copy of the journal does not hold, and a restore therefore
/// does not bring back.
const NOT_RESTORED: &str = "not restored, because the copy holds the journal and nothing else: \
                            working trees, the output of earlier runs, measurements, and the \
                            change records of the local forge";

/// What a failure to read the journal back means on the command line.
fn restore_error(error: &MirrorError) -> CliError {
    match error {
        MirrorError::NoMirror(_)
        | MirrorError::NotAJournal { .. }
        | MirrorError::Refused { .. }
        | MirrorError::Occupied(_) => CliError::NotAllowed(error.to_string()),
        other => CliError::World(mirror_error(other).message),
    }
}

/// Whether the journal in `staged` is one this command puts in place: a
/// campaign, the one that was asked for, at rest between two iterations.
fn acceptable(staged: &Path, expected: Option<&str>) -> Result<(), String> {
    let mut state = CampaignState::new();
    treadmill_ledger::scan(staged, replay_into(&mut state)).map_err(|error| error.to_string())?;
    let Some(info) = &state.campaign else {
        return Err("it holds no campaign".to_owned());
    };
    if let Some(expected) = expected
        && info.name != expected
    {
        return Err(format!(
            "it is the journal of the campaign {:?}, not of {expected:?}",
            info.name
        ));
    }
    if info.source.is_none() {
        return Err("its campaign was never attached to a repository".to_owned());
    }
    if let Some(open) = state.current() {
        // The engine copies its journal between two iterations only.
        return Err(format!(
            "it ends in the middle of iteration {}, and the working tree of that iteration is \
             not in the copy",
            open.iter
        ));
    }
    Ok(())
}

pub(crate) fn restore(
    layout: &Layout,
    expected: Option<&str>,
    repo: &str,
    branch: &str,
    now: Timestamp,
    io: &mut Io<'_>,
) -> Result<(), CliError> {
    let repo = repository(repo)?;
    let branch = branch.trim();
    if !is_valid_mirror_branch(branch) {
        return Err(CliError::Usage(format!(
            "--branch: {branch:?} is not a branch a journal is copied to; such a branch is \
             below treadmill/ and is not the branch of an iteration"
        )));
    }
    let root = layout.root();
    let ledger_dir = layout.ledger_dir();
    let occupied = || {
        CliError::NotAllowed(format!(
            "{} already holds a campaign's ledger; a journal is restored into a state \
             directory that has none",
            root.display()
        ))
    };
    // Asked before the remote is: this is the mistake that is made most.
    if std::fs::read_dir(&ledger_dir).is_ok_and(|mut entries| entries.next().is_some()) {
        return Err(occupied());
    }
    let lock = RunLock::try_acquire(root)
        .map_err(CliError::io(format!("cannot lock {}", root.display())))?
        .ok_or_else(|| CliError::Busy {
            dir: root.to_owned(),
            holder: RunLock::holder_hint(root),
        })?;

    let cancel = cancel_on_termination()?;
    let git = engine_git(root, &repo, cancel);
    git.check_version()
        .map_err(|error| CliError::Usage(PortError::from_error(&error).message))?;
    let engine_repo = root.join(REPO_DIR);
    git.ensure_repository(&engine_repo, names::REMOTE, &repo)
        .map_err(|error| world_error(&error))?;
    let mirror = GitMirror::new(
        Arc::clone(&git),
        &engine_repo,
        &ledger_dir,
        root.join(SCRATCH_DIR),
    );
    // The journal that is read back is, as a rule, that of an active
    // campaign: the engine that wrote the copy was at work. Between the
    // moment it is in place and the record of the pause this command can
    // die, or lose the terminal it writes to, and a tick of this machine's
    // timer would find a campaign to work on. So the pause is asked for
    // before the journal is put in place, the way a busy engine is asked:
    // a tick honours a request before it does anything else.
    let hold = StopRequest {
        action: StopAction::Pause,
        reason: RESTORED_PAUSE.to_owned(),
    };
    let held = Cell::new(false);
    let restored = mirror
        .on(branch, &[])
        .restore(|staged| {
            acceptable(staged, expected)?;
            control::write_request(root, &hold, now).map_err(|error| {
                format!(
                    "the request that holds the campaign until it is paused could not be left \
                     in {}: {error}",
                    control::request_path(root).display()
                )
            })?;
            held.set(true);
            Ok(())
        })
        .map_err(|error| {
            // Nothing was put in place, so there is nothing to hold. A
            // request this command did not leave is not its to remove.
            if held.get() {
                let _ = control::clear_request(root);
            }
            match error {
                MirrorError::Occupied(_) => occupied(),
                other => restore_error(&other),
            }
        })?;
    // The campaign is opened as every command opens it, lock and all.
    drop(lock);

    let (mut campaign, notes) = Campaign::open(layout, now, false, AnchorPolicy::Enforce)?;
    report_open_notes(&notes, io);
    let Some((name, source)) = campaign
        .state()
        .campaign
        .as_ref()
        .and_then(|info| Some((info.name.clone(), info.source.clone()?)))
    else {
        return Err(CliError::Internal(
            "the restored journal holds no attached campaign".to_owned(),
        ));
    };
    let head_seq = restored.head.map_or(0, |head| head.seq);
    campaign.record(
        now,
        &Event::LedgerRestored {
            branch: branch.to_owned(),
            commit: restored.commit.to_string(),
            head_seq,
        },
    )?;
    io.say(format_args!(
        "restored campaign {name} into {} from the branch {branch} of {repo}: {}, up to record \
         {head_seq} (commit {} of that branch)",
        root.display(),
        plural(restored.records, "record", "records"),
        restored.commit.short(12)
    ))?;

    // The campaign works on the repository it was restored from, under
    // whatever address this machine has for it.
    if source.repo != repo {
        campaign.record(
            now,
            &Event::CampaignAttached {
                repo: repo.clone(),
                base: source.base.clone(),
            },
        )?;
        io.say(format_args!(
            "attached to {repo}, branch {} (was {})",
            source.base, source.repo
        ))?;
    }
    // Nothing starts before a person has said that the other engine is
    // gone.
    if matches!(campaign.state().status, CampaignStatus::Active) {
        campaign.record(
            now,
            &Event::CampaignPaused {
                reason: RESTORED_PAUSE.to_owned(),
            },
        )?;
    }
    // The campaign is at rest on record now, so the request has done what
    // it was left for. A tick that got in first has honoured and removed
    // it already.
    control::clear_request(root).map_err(CliError::io(format!(
        "cannot remove {}",
        control::request_path(root).display()
    )))?;

    // The copy moves on with the records just made. An engine that still
    // works from the old state directory finds a copy that is not its
    // journal's any more, and halts.
    let after = match mirror.on(branch, &[]).publish() {
        Ok(Mirrored::Published { head_seq, .. } | Mirrored::UpToDate { head_seq }) => io.say(
            format_args!("the branch {branch} now ends at record {head_seq}, written from here"),
        ),
        Ok(Mirrored::Diverged { detail }) => Err(CliError::NotAllowed(format!(
            "the journal was restored, and in the meantime {detail}. The engine that writes \
             that branch is still at work. Stop it, remove {} and restore again",
            root.display()
        ))),
        Err(error) => {
            io.note(format_args!(
                "warning: the restored journal could not be pushed to the branch {branch}: {}. \
                 The first tick after `treadmill resume` tries again",
                mirror_error(&error).message
            ));
            Ok(())
        }
    };
    after?;

    io.say(format_args!("{NOT_RESTORED}"))?;
    match &campaign.state().status {
        CampaignStatus::Paused { reason, .. } if reason == RESTORED_PAUSE => io.say(format_args!(
            "the campaign is paused. Make sure the engine that wrote the copy is stopped for \
             good, then run `treadmill resume`"
        )),
        CampaignStatus::Paused { reason, .. } => io.say(format_args!(
            "the campaign is paused, as it was when the copy was made ({reason}); `treadmill \
             resume` lets it continue"
        )),
        CampaignStatus::Halted { reason, .. } => io.say(format_args!(
            "the campaign is halted, as it was when the copy was made ({}); `treadmill resume` \
             lets it continue",
            describe_halt(reason)
        )),
        CampaignStatus::Active => Ok(()),
    }
}

// ---------------------------------------------------------------------------
// doctor
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Level {
    Ok,
    Warn,
    Fail,
}

#[derive(Debug, Serialize)]
struct Finding {
    check: &'static str,
    level: Level,
    detail: String,
}

#[derive(Default)]
struct Findings(Vec<Finding>);

impl Findings {
    fn add(&mut self, check: &'static str, level: Level, detail: impl Into<String>) {
        self.0.push(Finding {
            check,
            level,
            detail: detail.into(),
        });
    }

    fn count(&self, level: Level) -> u64 {
        self.0
            .iter()
            .filter(|finding| finding.level == level)
            .count() as u64
    }
}

/// Where a program would be found: as given when it names a path, else in
/// the directories of `PATH`.
fn find_program(program: &str, path: Option<&std::ffi::OsStr>) -> Option<PathBuf> {
    let runnable = |file: &Path| {
        file.metadata()
            .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
    };
    if program.contains('/') {
        let file = PathBuf::from(program);
        return runnable(&file).then_some(file);
    }
    std::env::split_paths(path?)
        .filter(|dir| !dir.as_os_str().is_empty())
        .map(|dir| dir.join(program))
        .find(|file| runnable(file))
}

/// Whether the server of an `openai-compat` executor is there, takes the
/// key, and knows the model. One short question for the list of models:
/// no model is asked anything, so nothing is spent.
fn check_model_server(
    parts: &Parts,
    executor: &treadmill_core::ExecutorConfig,
    api: &treadmill_core::ApiConfig,
    findings: &mut Findings,
) {
    let name = &executor.name;
    if find_program("curl", std::env::var_os("PATH").as_deref()).is_none() {
        findings.add(
            "executor",
            Level::Fail,
            format!(
                "{name}: the program \"curl\" is not on the PATH of this process; the requests \
                 to the model server are made with it"
            ),
        );
        return;
    }
    let key = match &api.api_key_env {
        None => None,
        Some(variable) => match std::env::var(variable) {
            Ok(key) if !key.trim().is_empty() => Some(key.trim().to_owned()),
            _ => {
                findings.add(
                    "executor",
                    Level::Fail,
                    format!(
                        "{name}: the key is read from the environment variable {variable}, \
                         which is not set for this process"
                    ),
                );
                return;
            }
        },
    };
    let options = CurlOptions {
        timeout: Duration::from_secs(15),
        connect_timeout: Duration::from_secs(5),
        plain_http: api.allow_plain_http,
        ..CurlOptions::new(&parts.forges.scratch)
    };
    let request = Request {
        method: Method::Get,
        url: api.models_url(),
        headers: vec![("Accept".to_owned(), "application/json".to_owned())],
        authorization: key.map(|key| Secret::new(format!("Bearer {key}"))),
        body: None,
    };
    let response = match CurlTransport::new(options, parts.forges.cancel.clone()).send(&request) {
        Ok(response) => response,
        Err(error) => {
            findings.add(
                "executor",
                Level::Fail,
                format!(
                    "{name}: the model server at {} gives no answer: {}. Is it running, and is \
                     base_url its address?",
                    api.base_url,
                    PortError::from_error(&error).message
                ),
            );
            return;
        }
    };
    match response.status {
        401 | 403 => findings.add(
            "executor",
            Level::Fail,
            format!(
                "{name}: the model server at {} refuses the key (status {}){}",
                api.base_url,
                response.status,
                match &api.api_key_env {
                    Some(variable) => format!("; it was read from {variable}"),
                    None => "; name the variable that holds one in api_key_env".to_owned(),
                }
            ),
        ),
        200 => {
            let listed: Vec<String> = serde_json::from_slice::<serde_json::Value>(&response.body)
                .ok()
                .and_then(|list| {
                    Some(
                        list.get("data")?
                            .as_array()?
                            .iter()
                            .filter_map(|model| model.get("id")?.as_str().map(str::to_owned))
                            .collect(),
                    )
                })
                .unwrap_or_default();
            // Ollama lists a model with its tag, and takes the name without.
            let known = listed
                .iter()
                .any(|id| *id == api.model || id.strip_suffix(":latest") == Some(&api.model));
            if known {
                findings.add(
                    "executor",
                    Level::Ok,
                    format!("{name}: the model {} at {}", api.model, api.base_url),
                );
            } else if listed.is_empty() {
                findings.add(
                    "executor",
                    Level::Warn,
                    format!(
                        "{name}: the server at {} answers and lists no models, so whether it \
                         knows {} shows at the first call",
                        api.base_url, api.model
                    ),
                );
            } else {
                let mut shown: Vec<&str> = listed.iter().map(String::as_str).take(8).collect();
                if listed.len() > shown.len() {
                    shown.push("...");
                }
                findings.add(
                    "executor",
                    Level::Fail,
                    format!(
                        "{name}: the server at {} does not list the model {}. It has: {}",
                        api.base_url,
                        api.model,
                        shown.join(", ")
                    ),
                );
            }
        }
        status => findings.add(
            "executor",
            Level::Warn,
            format!(
                "{name}: the server at {} answers the question for its models with status \
                 {status}, so whether it knows {} shows at the first call",
                api.base_url, api.model
            ),
        ),
    }
    if api.context_window.is_none() {
        findings.add(
            "executor",
            Level::Warn,
            format!(
                "{name}: context_window is not set. A server that cuts a long conversation to \
                 fit without saying so (Ollama does) then goes unnoticed; set it to the size the \
                 server is started with"
            ),
        );
    }
}

/// The directories of `path` that a command confined like this finds empty
/// or does not find.
fn hidden_path_entries(path: Option<&std::ffi::OsStr>, bwrap: &Bwrap) -> Vec<PathBuf> {
    let mut hidden: Vec<PathBuf> = Vec::new();
    for directory in path.map(std::env::split_paths).into_iter().flatten() {
        if directory.is_absolute() && !hidden.contains(&directory) && bwrap.hides(&directory) {
            hidden.push(directory);
        }
    }
    hidden
}

/// Whether the confinement the configuration asks for can be set up on
/// this machine, and what it leaves open.
fn check_sandbox(
    parts: &Parts,
    config: &Config,
    path: Option<&std::ffi::OsStr>,
    findings: &mut Findings,
) {
    if config.sandbox.kind == SandboxKind::None {
        match config.merge.mode {
            MergeMode::Auto => findings.add(
                "sandbox",
                Level::Warn,
                "kind none with merge mode auto: what the agents write is run by the gates as \
                 this user, with this user's home directory in reach, and merged without a \
                 person. Set [sandbox] kind = \"bwrap\" to confine gates and experiments",
            ),
            MergeMode::Review => {
                findings.add("sandbox", Level::Ok, "kind none: commands run as this user")
            }
        }
        return;
    }

    let home = home_dir();
    let state = treadmill_engine::ports::Host::run_dir(&parts.host, "");
    let bounded = sandbox_of(&config.sandbox, home.as_deref(), &[&state]);
    // First without the bounds, to say which of the two cannot be had.
    let sandbox = match &bounded {
        Sandbox::Bwrap(bwrap) => Sandbox::Bwrap(Bwrap {
            bounds: Bounds::default(),
            ..bwrap.clone()
        }),
        Sandbox::None => Sandbox::None,
    };
    if find_program("bwrap", path).is_none() {
        findings.add(
            "sandbox",
            Level::Fail,
            "the program \"bwrap\" (bubblewrap) is not on the PATH of this process; \
             sandbox.kind = \"bwrap\" needs it",
        );
        return;
    }
    // Tried the way a gate would get it: in a directory below the state.
    let scratch = &parts.forges.scratch;
    let tried = std::fs::create_dir_all(scratch)
        .map_err(|error| format!("cannot create {}: {error}", scratch.display()))
        .and_then(|()| sandbox::check(&sandbox, scratch, scratch, &parts.forges.cancel));
    if let Err(why) = tried {
        findings.add(
            "sandbox",
            Level::Fail,
            format!(
                "{why}. bubblewrap needs unprivileged user namespaces: see \
                 `sysctl user.max_user_namespaces`, and on Ubuntu 24.04 and later \
                 `sysctl kernel.apparmor_restrict_unprivileged_userns`"
            ),
        );
        return;
    }
    findings.add(
        "sandbox",
        Level::Ok,
        format!(
            "bwrap: agents, gates and experiments are confined; gates and experiments \
             with network {}",
            crate::checks::network_in_words(&config.sandbox)
        ),
    );
    match crate::checks::bounds_in_words(&config.sandbox) {
        None => findings.add(
            "sandbox",
            Level::Ok,
            "no bound on memory, processor time or tasks: a confined command can use what \
             the machine has until its time is up (sandbox.memory_max, cpu_max, tasks_max)",
        ),
        Some(bounds) => match sandbox::check(&bounded, scratch, scratch, &parts.forges.cancel) {
            Ok(()) => findings.add(
                "sandbox",
                Level::Ok,
                format!("each confined command is bounded: {bounds}"),
            ),
            Err(why) => {
                findings.add(
                    "sandbox",
                    Level::Fail,
                    // A group that came up and does not hold a bound says
                    // itself what is missing.
                    if why.contains("is not kept") {
                        why
                    } else {
                        format!(
                            "{why}. The bounds are kept by a control group that \
                             `systemd-run --user --scope` makes: that takes the service \
                             manager of this user (`systemctl --user status`; for a user \
                             that is not logged in, `loginctl enable-linger`), \
                             XDG_RUNTIME_DIR in the environment of this process, and \
                             control groups of the second version. A bound on memory takes \
                             a systemd that knows OOMPolicy= for a scope: 253, or the 252 \
                             of RHEL 9 with its updates"
                        )
                    },
                );
                return;
            }
        },
    }
    // What each executor's programs reach: an agent program is left the
    // network unless its table says otherwise.
    for executor in &config.executors {
        let Sandbox::Bwrap(own) =
            sandbox::sandbox_of_executor(&config.sandbox, executor, home.as_deref(), &[&state])
        else {
            continue;
        };
        let what = if executor.api.is_some() {
            "what the model has run"
        } else {
            "the agent program"
        };
        let network = match &own.network {
            treadmill_proc::Network::Deny => "has no network".to_owned(),
            treadmill_proc::Network::Host => "reaches the network".to_owned(),
            treadmill_proc::Network::Allow(allow) => {
                format!("reaches only {}", allow.hosts.join(", "))
            }
        };
        let also = if executor.sandbox.writable.is_empty() {
            String::new()
        } else {
            format!(", and may write {}", executor.sandbox.writable.join(", "))
        };
        findings.add(
            "sandbox",
            Level::Ok,
            format!("{}: {what} {network}{also}", executor.name),
        );
        // A program that lives in a directory the confinement empties is not
        // there for itself.
        let program = executor
            .argv
            .first()
            .and_then(|program| find_program(program, path));
        // A script that is handed to an interpreter is as much the program.
        let files = executor
            .argv
            .iter()
            .skip(1)
            .map(PathBuf::from)
            .filter(|word| word.is_absolute() && word.exists());
        for file in program.into_iter().chain(files) {
            if own.hides(&file) {
                findings.add(
                    "sandbox",
                    Level::Warn,
                    format!(
                        "{}: {} is in a directory that is empty for this executor once it is \
                         confined. List what it needs from there under its read_only",
                        executor.name,
                        file.display()
                    ),
                );
            }
        }
    }

    let Sandbox::Bwrap(bwrap) = &sandbox else {
        return;
    };
    let hidden = hidden_path_entries(path, bwrap);
    if !hidden.is_empty() {
        let list: Vec<String> = hidden
            .iter()
            .map(|directory| directory.display().to_string())
            .collect();
        findings.add(
            "sandbox",
            Level::Warn,
            format!(
                "the PATH names directories that confined commands find empty: {}. Home \
                 directories, mounted disks and other places outside the system are hidden. \
                 List what the gates need from there under sandbox.read_only",
                list.join(", ")
            ),
        );
    }
}

fn check_configuration(parts: &Parts, config: &Config, findings: &mut Findings) {
    let path = std::env::var_os("PATH");
    for executor in &config.executors {
        if let Some(api) = &executor.api {
            check_model_server(parts, executor, api, findings);
            continue;
        }
        let Some(program) = executor.argv.first() else {
            continue;
        };
        match find_program(program, path.as_deref()) {
            Some(file) => findings.add(
                "executor",
                Level::Ok,
                format!("{}: {}", executor.name, file.display()),
            ),
            None => findings.add(
                "executor",
                Level::Fail,
                format!(
                    "{}: the program {program:?} is not on the PATH of this process, or is not \
                     executable",
                    executor.name
                ),
            ),
        }
    }

    check_sandbox(parts, config, path.as_deref(), findings);

    let required = config.gates.iter().filter(|gate| gate.required).count();
    if required == 0 {
        findings.add(
            "gates",
            Level::Warn,
            "no required gate is defined: nothing decides whether a change is good, and \
             nothing is merged without a person",
        );
    } else {
        findings.add(
            "gates",
            Level::Ok,
            format!(
                "{}, {} required",
                plural(config.gates.len() as u64, "gate", "gates"),
                required
            ),
        );
    }

    match config.merge.mode {
        MergeMode::Auto => findings.add(
            "merge",
            Level::Ok,
            "mode auto: changes that pass the gates and the policy are merged",
        ),
        MergeMode::Review => findings.add(
            "merge",
            Level::Warn,
            "mode review: every change waits for a person, and the next iteration waits with \
             it. Set [merge] mode = \"auto\" to let the engine merge",
        ),
    }
    // What a change of dependency files comes to, where that differs from
    // what the mode says already.
    match (config.merge.mode, config.merge.dependencies) {
        (_, DependencyPolicy::Deny) => findings.add(
            "merge",
            Level::Ok,
            "merge.dependencies is \"deny\": a change that touches dependency files is closed \
             unmerged",
        ),
        (MergeMode::Auto, DependencyPolicy::Review) => findings.add(
            "merge",
            Level::Ok,
            "a change that touches dependency files waits for a person (merge.dependencies)",
        ),
        (MergeMode::Auto, DependencyPolicy::Allow) => findings.add(
            "merge",
            Level::Warn,
            "merge.dependencies is \"allow\": a change that adds or updates a dependency is \
             merged without a person looking at it",
        ),
        (MergeMode::Review, DependencyPolicy::Review | DependencyPolicy::Allow) => {}
    }
}

pub(crate) fn doctor(
    layout: &Layout,
    expected: Option<&str>,
    as_json: bool,
    now: Timestamp,
    io: &mut Io<'_>,
) -> Result<(), CliError> {
    // The checks fetch into the engine's repository, so the campaign has to
    // be ours for the moment: a busy lock is reported as for any command.
    let campaign = open(layout, expected, now, io)?;
    let state = campaign.state();
    let mut findings = Findings::default();

    if let Some(info) = &state.campaign {
        findings.add(
            "campaign",
            Level::Ok,
            format!(
                "{}, {}, {} finished",
                info.name,
                state.status.name(),
                plural(state.totals.iterations, "iteration", "iterations")
            ),
        );
    }
    if let Some(request) = control::read_request(layout.root()) {
        findings.add(
            "request",
            Level::Warn,
            format!(
                "a request to {} is waiting ({}); the next tick pauses the campaign. \
                 `treadmill resume` withdraws it",
                match request.action {
                    StopAction::Pause => "pause",
                    StopAction::Stop => "stop",
                },
                request.reason
            ),
        );
    }

    let head_seq = campaign.head().map_or(0, |head| head.seq);
    match Parts::new(layout, state, Cancel::new()) {
        Err(error) => findings.add("repository", Level::Fail, error.to_string()),
        Ok(parts) => check_world(&parts, state, head_seq, &mut findings),
    }

    let (failed, warned) = (findings.count(Level::Fail), findings.count(Level::Warn));
    if as_json {
        io.json(&json!({
            "state_dir": layout.root(),
            "checks": findings.0,
            "failed": failed,
            "warnings": warned,
        }))?;
    } else {
        for finding in &findings.0 {
            let mark = match finding.level {
                Level::Ok => "ok  ",
                Level::Warn => "warn",
                Level::Fail => "FAIL",
            };
            let mut lines = finding.detail.lines();
            let mut text = format!(
                "{mark}  {:<11} {}",
                finding.check,
                lines.next().unwrap_or("")
            );
            for line in lines {
                let _ = write!(text, "\n{:18}{line}", "");
            }
            io.say(format_args!("{text}"))?;
        }
    }
    if failed > 0 {
        return Err(CliError::ChecksFailed(format!(
            "{} failed; a tick would not get far",
            plural(failed, "check", "checks")
        )));
    }
    if !as_json {
        io.say(format_args!(
            "{}",
            if warned == 0 {
                "everything a tick needs is in place".to_owned()
            } else {
                format!(
                    "a tick can run; look at the {}",
                    plural(warned, "warning", "warnings")
                )
            }
        ))?;
    }
    Ok(())
}

fn check_world(parts: &Parts, state: &CampaignState, head_seq: u64, findings: &mut Findings) {
    match parts.git.check_version() {
        Ok(version) => findings.add("git", Level::Ok, format!("version {version}")),
        Err(error) => {
            findings.add("git", Level::Fail, PortError::from_error(&error).message);
            return;
        }
    }

    let source = &parts.source;
    // A directory that is a checkout refuses a push to the branch it has
    // checked out, and the merge of a change is such a push.
    if !source.repo.contains("://")
        && let Ok(Some(layout)) = parts.git.inspect_remote_directory(Path::new(&source.repo))
        && layout.refuses_push_to(&source.base)
    {
        findings.add(
            "repository",
            Level::Fail,
            format!(
                "{} has the branch {} checked out, and git refuses a push to a branch that is \
                 checked out, so no change could be merged.\nAttach a bare copy instead (git \
                 clone --bare {} <DIR>), or check out another branch there",
                source.repo, source.base, source.repo
            ),
        );
        return;
    }
    if let Err(error) = parts.workspace.prepare(&source.repo) {
        findings.add("repository", Level::Fail, error.message);
        return;
    }
    match parts.workspace.fetch_base() {
        Ok(Some(_)) => {}
        Ok(None) => {
            findings.add(
                "repository",
                Level::Fail,
                format!("{} has no branch {}", source.repo, source.base),
            );
            return;
        }
        Err(error) => {
            findings.add(
                "repository",
                Level::Fail,
                format!("{} cannot be fetched from: {}", source.repo, error.message),
            );
            return;
        }
    }

    match read_configuration(state, &parts.host, &parts.workspace) {
        Ok((base, config)) => {
            findings.add(
                "repository",
                Level::Ok,
                format!(
                    "{}, branch {} at {}",
                    source.repo,
                    source.base,
                    base.short(12)
                ),
            );
            findings.add(
                "config",
                Level::Ok,
                format!("{} on that commit", names::CONFIG_FILE),
            );
            check_configuration(parts, &config, findings);
            check_forge(parts, &config, findings);
            check_mirror(parts, &config, head_seq, findings);
        }
        Err(EngineError::Config(text)) => findings.add("config", Level::Fail, text),
        Err(error) => findings.add("repository", Level::Fail, from_engine(error).to_string()),
    }
}

/// How the copy of the journal at the remote stands. Nothing is pushed:
/// `doctor` only looks.
fn check_mirror(parts: &Parts, config: &Config, head_seq: u64, findings: &mut Findings) {
    let Some(branch) = &config.ledger.mirror_branch else {
        findings.add(
            "mirror",
            Level::Ok,
            "none: the journal is in this state directory only. [ledger] mirror = \"branch\" \
             keeps a copy of it at the remote",
        );
        return;
    };
    match parts.mirror.look(branch) {
        Ok(MirrorState::Follows { head_seq: copied }) if copied == head_seq => findings.add(
            "mirror",
            Level::Ok,
            format!("the branch {branch} holds all {head_seq} records of the journal"),
        ),
        Ok(MirrorState::Follows { head_seq: 0 }) => findings.add(
            "mirror",
            Level::Ok,
            format!(
                "the branch {branch} does not exist yet; the next tick that finds no iteration \
                 open makes it"
            ),
        ),
        Ok(MirrorState::Follows { head_seq: copied }) => findings.add(
            "mirror",
            Level::Ok,
            format!(
                "the branch {branch} holds the journal up to record {copied} of {head_seq}; it \
                 moves on when no iteration is open"
            ),
        ),
        Ok(MirrorState::Diverged { detail }) => findings.add(
            "mirror",
            Level::Fail,
            format!("{detail}.\nA tick halts the campaign over this and starts nothing"),
        ),
        Err(error) => findings.add(
            "mirror",
            Level::Warn,
            format!(
                "the branch {branch} cannot be looked at: {}. A tick goes on without the copy \
                 and says so",
                error.message
            ),
        ),
    }
}

/// Whether the forge the configuration asks for can be used from here.
fn check_forge(parts: &Parts, config: &Config, findings: &mut Findings) {
    let github = match &config.forge {
        ForgeConfig::Local => {
            findings.add(
                "forge",
                Level::Ok,
                "local: a change is a branch and a record in the state directory, and a merge \
                 is a push to the base branch",
            );
            return;
        }
        ForgeConfig::Github(github) => github,
    };
    if find_program("curl", std::env::var_os("PATH").as_deref()).is_none() {
        findings.add(
            "forge",
            Level::Fail,
            "github: the program \"curl\" is not on the PATH of this process; the requests to \
             GitHub are made with it",
        );
        return;
    }
    let forge = match parts.forges.github(github) {
        Ok(forge) => forge,
        Err(error) => {
            findings.add("forge", Level::Fail, format!("github: {}", error.message));
            return;
        }
    };
    match forge.view() {
        Err(error) => findings.add(
            "forge",
            Level::Fail,
            format!(
                "github: {} cannot be asked about {}: {}",
                github.api_url,
                forge.repository(),
                PortError::from_error(&error).message
            ),
        ),
        Ok(view) if view.archived => findings.add(
            "forge",
            Level::Fail,
            format!(
                "github: {} is archived and takes no changes",
                view.full_name
            ),
        ),
        Ok(view) if view.can_push == Some(false) => findings.add(
            "forge",
            Level::Fail,
            format!(
                "github: the token in {} may read {} and not write to it. It needs write \
                 access to contents and pull requests",
                github.token_env, view.full_name
            ),
        ),
        Ok(view) if view.squash_allowed == Some(false) => findings.add(
            "forge",
            Level::Fail,
            format!(
                "github: squash merging is switched off for {}, and that is how the engine \
                 merges. Allow it in the settings of the repository",
                view.full_name
            ),
        ),
        Ok(view) => findings.add(
            "forge",
            if view.can_push.is_some() {
                Level::Ok
            } else {
                Level::Warn
            },
            format!(
                "github: {}, token from {}{}",
                view.full_name,
                github.token_env,
                match view.can_push {
                    Some(_) => ", may write",
                    None => "; GitHub did not say what the token may do",
                }
            ),
        ),
    }

    check_steering(forge, github, findings);

    if Credential::origin_of(&parts.source.repo).is_some() {
        match &parts.git.options().credential {
            Some(_) => findings.add(
                "git access",
                Level::Ok,
                format!("git presents the token in {DEFAULT_FORGE_TOKEN_ENV} to the remote"),
            ),
            None => findings.add(
                "git access",
                Level::Warn,
                format!(
                    "{DEFAULT_FORGE_TOKEN_ENV} is not set, so fetching and pushing is left to \
                     the git configuration of this machine (a credential helper)"
                ),
            ),
        }
    }

    if config.merge.mode == MergeMode::Auto {
        if config.merge.require_ci {
            findings.add(
                "checks",
                Level::Ok,
                format!(
                    "a change is merged after GitHub's checks have passed on it; the engine \
                     waits up to {} for them",
                    crate::checks::human_duration(config.merge.ci_timeout)
                ),
            );
        } else {
            findings.add(
                "checks",
                Level::Warn,
                "merge.require_ci is off: changes are merged without waiting for the \
                 repository's own checks",
            );
        }
    }
}

/// Whether a person can ask the campaign to rest through GitHub, and
/// whether somebody has. One request that changes nothing.
fn check_steering(forge: &GithubForge, github: &GithubConfig, findings: &mut Findings) {
    let Some(number) = github.control_issue else {
        findings.add(
            "steering",
            Level::Ok,
            format!(
                "none: the campaign is paused and resumed on this machine only. [forge] \
                 control_issue = <N> names an issue whose label {STOP_LABEL} makes it rest"
            ),
        );
        return;
    };
    match forge.control() {
        Err(error) => findings.add(
            "steering",
            Level::Fail,
            format!(
                "the control issue #{number} cannot be read: {}.\nA tick starts nothing while \
                 it cannot find out whether the campaign was asked to rest",
                PortError::from_error(&error).message
            ),
        ),
        Ok(None) => {}
        Ok(Some(view)) => {
            let what = if view.pull_request {
                "pull request"
            } else {
                "issue"
            };
            let place = match &view.url {
                Some(url) => format!("{what} #{number} ({url})"),
                None => format!("{what} #{number}"),
            };
            if view.stop {
                findings.add(
                    "steering",
                    Level::Warn,
                    format!(
                        "{place} carries the label {STOP_LABEL}: the campaign rests, and goes \
                         on by itself once the label is taken off"
                    ),
                );
            } else {
                findings.add(
                    "steering",
                    Level::Ok,
                    format!(
                        "{place}: the label {STOP_LABEL} on it makes the campaign rest{}",
                        if view.open {
                            ""
                        } else {
                            ". It is closed, and its labels are read all the same"
                        }
                    ),
                );
            }
        }
    }
}

/// Leaves a request for the engine that holds the lock, and says so.
pub(crate) fn ask_running_engine(
    layout: &Layout,
    action: StopAction,
    reason: &str,
    now: Timestamp,
    io: &mut Io<'_>,
) -> Result<(), CliError> {
    let request = StopRequest {
        action,
        reason: reason.to_owned(),
    };
    control::write_request(layout.root(), &request, now).map_err(CliError::io(format!(
        "cannot leave a request in {}",
        control::request_path(layout.root()).display()
    )))?;
    io.say(format_args!(
        "{}",
        match action {
            StopAction::Pause => {
                "an engine is at work on the campaign. It was asked to pause: it finishes the \
                 step it is at and then starts nothing new"
            }
            StopAction::Stop => {
                "an engine is at work on the campaign. It was asked to stop: it ends what it is \
                 running and pauses the campaign"
            }
        }
    ))
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    #[test]
    fn a_url_is_kept_and_a_directory_becomes_absolute() {
        for url in [
            "https://example.org/team/project.git",
            "ssh://git@example.org/project.git",
            "git@example.org:team/project.git",
            "file:///srv/git/project.git",
        ] {
            assert_eq!(repository(url).unwrap(), url);
        }

        let dir = tempfile::tempdir().unwrap();
        let absolute = dir.path().canonicalize().unwrap();
        assert_eq!(
            repository(dir.path().to_str().unwrap()).unwrap(),
            absolute.to_str().unwrap()
        );

        for bad in ["", "  ", "/no/such/directory/anywhere", "a\nb"] {
            assert!(
                matches!(repository(bad), Err(CliError::Usage(_))),
                "{bad:?}"
            );
        }
        let file = dir.path().join("file");
        fs::write(&file, "x").unwrap();
        assert!(matches!(
            repository(file.to_str().unwrap()),
            Err(CliError::Usage(_))
        ));

        // An address with a credential of its own is not taken, and the
        // refusal does not repeat it. Put together here: no file of this
        // repository holds such an address.
        let password = ["correct-horse", "-battery-staple"].concat();
        for bad in [
            format!("https://builder:{password}@example.org/team/project.git"),
            format!("https://{password}@example.org/team/project.git"),
            format!("ssh://builder:{password}@example.org/project.git"),
        ] {
            match repository(&bad) {
                Err(CliError::Usage(message)) => assert!(!message.contains(&password)),
                other => panic!("{other:?}"),
            }
        }
    }

    #[test]
    fn a_wait_says_what_it_is_for() {
        let state = CampaignState {
            next_iter: 4,
            ..CampaignState::default()
        };
        let until = Timestamp::from_micros(1_800_000_000_000_000).unwrap();
        let waiting = |until: Option<Timestamp>, reason: &str| {
            describe_end(
                &TickEnd::Waiting {
                    until,
                    reason: reason.to_owned(),
                },
                &state,
            )
        };
        assert_eq!(
            waiting(None, WAIT_REVIEW),
            "waiting for a person to decide the change of iteration 3 (branch \
             treadmill/i000003): merge it into the base branch, or delete the branch to turn it \
             down"
        );
        // The forge asked to be left alone while a change waits for a
        // person: what the campaign waits for is still the person.
        assert_eq!(
            waiting(Some(until), WAIT_REVIEW),
            "waiting for a person to decide the change of iteration 3 (branch \
             treadmill/i000003); the forge takes no more requests for now, and the next look at \
             the change is due at 2027-01-15T08:00:00.000000Z"
        );
        assert_eq!(
            waiting(Some(until), "rate_limit"),
            "waiting until 2027-01-15T08:00:00.000000Z (rate_limit)"
        );
        // A campaign that rests because it was asked to at its forge says
        // where the request is, and that nobody has to resume it.
        assert_eq!(
            waiting(None, WAIT_STOP),
            "resting, because a person asked for it at the forge: the stop signal is on the \
             place the campaign is steered from ([forge] control_issue). The campaign goes on \
             by itself at the first tick after the signal is taken off"
        );
        assert_eq!(
            waiting(Some(until), WAIT_STOP),
            "resting, because a person asked for it at the forge; the forge takes no more \
             requests for now, and the next look at the request is due at \
             2027-01-15T08:00:00.000000Z"
        );
        // What waits can be the change that undoes a merge. It has a
        // branch of its own, and the person needs that name.
        assert_eq!(
            waiting(None, WAIT_REVERT),
            "the merge of iteration 3 left the base branch failing the gates; waiting for a \
             person to decide the change that undoes it (branch treadmill/revert-i000003): \
             merge it to put the base branch back, or close it once the base branch is \
             repaired in another way"
        );
        assert_eq!(
            waiting(Some(until), WAIT_REVERT),
            "waiting for a person to decide the change that undoes the merge of iteration 3 \
             (branch treadmill/revert-i000003); the forge takes no more requests for now, and \
             the next look at the change is due at 2027-01-15T08:00:00.000000Z"
        );
    }

    #[test]
    fn a_base_branch_has_to_be_a_branch_name() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().to_str().unwrap();
        assert!(attachment(repo, "main").is_ok());
        assert!(attachment(repo, "release/1.x").is_ok());
        for bad in ["", "-x", "a..b", "with space", "HEAD"] {
            assert!(
                matches!(attachment(repo, bad), Err(CliError::Usage(_))),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn a_program_is_looked_up_like_a_shell_would() {
        let dir = tempfile::tempdir().unwrap();
        let tool = dir.path().join("tool");
        fs::write(&tool, "#!/bin/sh\n").unwrap();
        let path = std::env::join_paths([Path::new("/nonexistent"), dir.path()]).unwrap();

        // Not executable yet.
        assert_eq!(find_program("tool", Some(&path)), None);
        fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(find_program("tool", Some(&path)), Some(tool.clone()));
        assert_eq!(find_program("other", Some(&path)), None);
        assert_eq!(find_program("tool", None), None);
        // A name with a slash is a path, and PATH does not matter.
        assert_eq!(
            find_program(tool.to_str().unwrap(), None),
            Some(tool.clone())
        );
        assert_eq!(find_program("/nonexistent/tool", Some(&path)), None);
    }
}
