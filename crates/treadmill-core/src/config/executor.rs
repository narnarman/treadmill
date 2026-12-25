//! The `[executor.<name>]` and `[phase.<name>]` tables: which program does
//! the work of a phase, and how it is started.
//!
//! An executor is a command line, or the engine's own agent talking to a
//! server (`kind = "openai-compat"`, see [`ApiConfig`]). What differs from
//! one agent program to the
//! next (how it takes its prompt, how it reports tokens, what it prints when
//! a plan's allowance is used up) is data in these tables, and for programs
//! that many people use the data ships with the engine as a *preset*.

use std::collections::BTreeMap;
use std::time::Duration;

use serde::Deserialize;

use super::{
    MAX_NAME_LEN, Problems, SandboxNetwork, is_valid_env_name, is_valid_gate_name, parse_size,
    positive_duration,
};
use crate::Phase;

/// Placeholder in `argv` for the file that holds the prompt.
pub const PROMPT_FILE_PLACEHOLDER: &str = "{prompt_file}";

/// Placeholder in `argv` for a file the program writes its final message to.
pub const LAST_MESSAGE_FILE_PLACEHOLDER: &str = "{last_message_file}";

/// Most calls of one executor at the same time that can be asked for.
const MAX_CONCURRENT_CALLS: u32 = 64;

/// Most `limit_patterns` an executor may have.
pub const MAX_LIMIT_PATTERNS: usize = 20;

/// Longest `limit_patterns` entry, in bytes.
pub const MAX_LIMIT_PATTERN_LEN: usize = 200;

const DEFAULT_EXECUTOR_TIMEOUT: Duration = Duration::from_secs(45 * 60);
const DEFAULT_EXECUTOR_MAX_OUTPUT: u64 = 256 * 1024 * 1024;

/// The phases in which an agent is called. The experiment phase runs gates
/// and experiments, which are commands of their own.
pub const AGENT_PHASES: [Phase; 3] = [Phase::Plan, Phase::Build, Phase::Feedback];

/// How the prompt reaches the program.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PromptVia {
    /// On standard input.
    Stdin,
    /// As the last argument. Only for short prompts: the operating system
    /// limits the length of one argument.
    Arg,
    /// In a file whose path replaces [`PROMPT_FILE_PLACEHOLDER`] in `argv`,
    /// or is added as the last argument when `argv` has no placeholder.
    File,
}

impl PromptVia {
    /// The name used in the configuration file.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Stdin => "stdin",
            Self::Arg => "arg",
            Self::File => "file",
        }
    }

    fn from_name(name: &str) -> Option<Self> {
        [Self::Stdin, Self::Arg, Self::File]
            .into_iter()
            .find(|way| way.as_str() == name)
    }
}

/// How the program's output says what the run consumed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UsageParser {
    /// It does not, or not in a form the engine reads. The run is charged
    /// for its time and counted as one agent run; tokens and cost stay
    /// unknown.
    None,
    /// Claude Code's `result` object, as printed with `--output-format json`
    /// or `stream-json`.
    ClaudeJson,
    /// The Codex CLI's `turn.completed` events, as printed with `--json`.
    CodexJsonl,
}

impl UsageParser {
    /// The name used in the configuration file.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::ClaudeJson => "claude-json",
            Self::CodexJsonl => "codex-jsonl",
        }
    }

    /// Whether a call read this way says how many tokens it used. A limit
    /// on tokens does not see an executor for which this is false.
    #[must_use]
    pub const fn reports_tokens(self) -> bool {
        matches!(self, Self::ClaudeJson | Self::CodexJsonl)
    }

    /// Whether a call read this way says what it cost. A limit on cost does
    /// not see an executor for which this is false.
    #[must_use]
    pub const fn reports_cost(self) -> bool {
        matches!(self, Self::ClaudeJson)
    }

    fn from_name(name: &str) -> Option<Self> {
        [Self::None, Self::ClaudeJson, Self::CodexJsonl]
            .into_iter()
            .find(|parser| parser.as_str() == name)
    }
}

/// The confinement keys of one `[executor.<name>]` table. They are read
/// only where `sandbox.kind` confines at all.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExecutorSandbox {
    /// What the executor's programs reach over the network. `None` leaves
    /// it to the kind: an agent program reaches what the machine reaches,
    /// because it has to call its own service; what the engine's own agent
    /// runs gets what `sandbox.network` says.
    pub network: Option<SandboxNetwork>,
    /// The hosts the programs reach when `network` is the allowlist. The
    /// list of the `[sandbox]` table is not added to it.
    pub allow: Vec<String>,
    /// Paths the programs may read although they are in the home
    /// directory. Each is absolute or starts with `~/`.
    pub read_only: Vec<String>,
    /// Paths the programs may write in addition to the working tree: where
    /// an agent program keeps its own settings and sign-in.
    pub writable: Vec<String>,
}

impl ExecutorSandbox {
    /// Whether the table of the executor says anything about confinement.
    #[must_use]
    pub fn is_default(&self) -> bool {
        self.network.is_none()
            && self.allow.is_empty()
            && self.read_only.is_empty()
            && self.writable.is_empty()
    }
}

/// One `[executor.<name>]` table, with its preset filled in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExecutorConfig {
    /// The name after `executor.`.
    pub name: String,
    /// The preset the table started from, with its version.
    pub preset: Option<(String, u32)>,
    /// The program and its arguments. Not a shell command line: each entry
    /// is one argument as given.
    pub argv: Vec<String>,
    /// How the prompt is handed over. Default: standard input.
    pub prompt_via: PromptVia,
    /// How consumption is read from the output. Default: not at all.
    pub usage_parser: UsageParser,
    /// Environment variables the program may see in addition to the basic
    /// ones. This is where an API key is let through, by name. With
    /// `kind = "openai-compat"` they are for the programs the model runs.
    pub env_allow: Vec<String>,
    /// Longest allowed run time of one call. Default: 45 minutes.
    pub timeout: Duration,
    /// Longest allowed silence. Default: none, because many programs print
    /// nothing until they are done.
    pub idle_timeout: Option<Duration>,
    /// Bytes of output after which the call is stopped. Default: 256 MiB.
    pub max_output: u64,
    /// Pieces of text that, found in the output of a failed call, mean that
    /// an allowance is used up and trying again right away is pointless.
    /// Compared without regard to ASCII case.
    pub limit_patterns: Vec<String>,
    /// How many calls of this executor may run at the same time, for a
    /// campaign with several lanes (`loop.lanes`). `None` leaves it to the
    /// number of lanes. A model server has one by default: a machine that
    /// answers one question well answers four at once badly or not at all.
    pub max_concurrent: Option<u32>,
    /// What this executor's programs get that the `[sandbox]` table does
    /// not give every command.
    pub sandbox: ExecutorSandbox,
    /// Set for `kind = "openai-compat"`: the work is done by the engine's
    /// own agent, which asks a model on a server. `argv` is empty then, and
    /// `idle_timeout` is the longest silence of the server within one
    /// answer.
    pub api: Option<ApiConfig>,
}

/// The keys of an executor of `kind = "openai-compat"`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApiConfig {
    /// The address up to and without `/chat/completions`, without a slash
    /// at the end. Such as `http://127.0.0.1:11434/v1`.
    pub base_url: String,
    /// The name the server knows the model by.
    pub model: String,
    /// The environment variable that holds the key, for a server that asks
    /// for one. The key itself is never in the configuration.
    pub api_key_env: Option<String>,
    /// Whether plain `http` is accepted for a server on another machine.
    /// To this machine itself it always is.
    pub allow_plain_http: bool,
    /// The size of the model's context in tokens, as the server is set up.
    pub context_window: Option<u64>,
    /// Most answers of the model in one call.
    pub max_turns: u32,
    /// Most tokens, sent and received, in one call.
    pub max_tokens: u64,
    /// Most tokens of one answer.
    pub max_answer_tokens: Option<u32>,
    /// The sampling temperature in thousandths; see
    /// [`ApiConfig::temperature`].
    pub temperature_milli: Option<u32>,
    /// Whether answers are asked for as streams. Without a stream a server
    /// that hangs is only noticed when the time of the call runs out.
    pub stream: bool,
    /// The programs the model may start with its `run` tool, by name. Empty
    /// means the tool is not offered.
    pub run_allow: Vec<String>,
    /// Longest run time of one such program.
    pub run_timeout: Duration,
    /// How much the model is told about the way to work.
    pub instructions: Instructions,
}

/// How much an `openai-compat` executor tells its model before the task.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Instructions {
    /// A few sentences. Every token of them is sent again with every
    /// question, and a capable model needs no more.
    #[default]
    Short,
    /// The same with the steps spelled out one by one, for a model that
    /// loses its way without them.
    Detailed,
}

impl Instructions {
    /// The name in the configuration.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Short => "short",
            Self::Detailed => "detailed",
        }
    }
}

impl ApiConfig {
    /// The sampling temperature, when one is set. Otherwise the server's
    /// own default is used.
    #[must_use]
    pub fn temperature(&self) -> Option<f64> {
        self.temperature_milli
            .map(|milli| f64::from(milli) / 1000.0)
    }

    /// The address answers are asked from.
    #[must_use]
    pub fn chat_url(&self) -> String {
        format!("{}/chat/completions", self.base_url)
    }

    /// The address that lists the models of the server.
    #[must_use]
    pub fn models_url(&self) -> String {
        format!("{}/models", self.base_url)
    }
}

/// Most turns of an `openai-compat` executor in one call, by default.
pub const DEFAULT_API_MAX_TURNS: u32 = 60;

/// Most tokens of an `openai-compat` executor in one call, by default.
pub const DEFAULT_API_MAX_TOKENS: u64 = 2_000_000;

/// Longest silence of a server within one answer, by default. Long,
/// because a model on a small machine can read a full context for minutes
/// before its first word.
pub const DEFAULT_API_IDLE_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// Longest run time of a program the model starts, by default.
pub const DEFAULT_API_RUN_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// Most entries of `run_allow`.
pub const MAX_RUN_ALLOW: usize = 64;

/// Whether `url` is plain HTTP to this machine itself: one of three hosts
/// and, at most, a port in digits before the path. An address with a user
/// in it is not interpreted.
#[must_use]
pub fn is_loopback_http(url: &str) -> bool {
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

/// A preset as shipped: a version, the day it was checked, and an executor
/// table.
struct Preset {
    name: &'static str,
    text: &'static str,
}

const PRESETS: [Preset; 5] = [
    Preset {
        name: "claude-code",
        text: include_str!("../../presets/claude-code.toml"),
    },
    Preset {
        name: "codex",
        text: include_str!("../../presets/codex.toml"),
    },
    Preset {
        name: "llama-cpp",
        text: include_str!("../../presets/llama-cpp.toml"),
    },
    Preset {
        name: "ollama",
        text: include_str!("../../presets/ollama.toml"),
    },
    Preset {
        name: "vllm",
        text: include_str!("../../presets/vllm.toml"),
    },
];

/// The names of the presets that ship with the engine.
#[must_use]
pub fn preset_names() -> Vec<&'static str> {
    PRESETS.iter().map(|preset| preset.name).collect()
}

/// The text of a shipped preset, for showing it to a person.
#[must_use]
pub fn preset_text(name: &str) -> Option<&'static str> {
    PRESETS
        .iter()
        .find(|preset| preset.name == name)
        .map(|preset| preset.text)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPreset {
    version: u32,
    /// The day the options were compared with the program's documentation.
    #[allow(dead_code, reason = "for people reading the file")]
    checked: String,
    executor: RawExecutor,
}

#[derive(Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawExecutor {
    kind: Option<String>,
    preset: Option<String>,
    argv: Option<Vec<String>>,
    prompt_via: Option<String>,
    usage_parser: Option<String>,
    env_allow: Option<Vec<String>>,
    timeout: Option<String>,
    idle_timeout: Option<String>,
    max_output: Option<String>,
    limit_patterns: Option<Vec<String>>,
    max_concurrent: Option<u32>,
    network: Option<String>,
    allow: Option<Vec<String>>,
    read_only: Option<Vec<String>>,
    writable: Option<Vec<String>>,
    base_url: Option<String>,
    model: Option<String>,
    api_key_env: Option<String>,
    allow_plain_http: Option<bool>,
    context_window: Option<u64>,
    max_turns: Option<u32>,
    max_tokens: Option<u64>,
    max_answer_tokens: Option<u32>,
    temperature: Option<f64>,
    stream: Option<bool>,
    run_allow: Option<Vec<String>>,
    run_timeout: Option<String>,
    instructions: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawPhase {
    executor: Option<String>,
}

fn load_preset(name: &str) -> Option<Result<(u32, RawExecutor), String>> {
    let preset = PRESETS.iter().find(|preset| preset.name == name)?;
    Some(
        toml::from_str::<RawPreset>(preset.text)
            .map(|raw| (raw.version, raw.executor))
            .map_err(|error| error.to_string()),
    )
}

impl RawExecutor {
    /// The fields of `self` where they are set, and those of `base`
    /// elsewhere. A list replaces the preset's list as a whole.
    fn over(self, base: Self) -> Self {
        Self {
            kind: self.kind.or(base.kind),
            preset: self.preset,
            argv: self.argv.or(base.argv),
            prompt_via: self.prompt_via.or(base.prompt_via),
            usage_parser: self.usage_parser.or(base.usage_parser),
            env_allow: self.env_allow.or(base.env_allow),
            network: self.network.or(base.network),
            allow: self.allow.or(base.allow),
            read_only: self.read_only.or(base.read_only),
            writable: self.writable.or(base.writable),
            timeout: self.timeout.or(base.timeout),
            idle_timeout: self.idle_timeout.or(base.idle_timeout),
            max_output: self.max_output.or(base.max_output),
            limit_patterns: self.limit_patterns.or(base.limit_patterns),
            max_concurrent: self.max_concurrent.or(base.max_concurrent),
            base_url: self.base_url.or(base.base_url),
            model: self.model.or(base.model),
            api_key_env: self.api_key_env.or(base.api_key_env),
            allow_plain_http: self.allow_plain_http.or(base.allow_plain_http),
            context_window: self.context_window.or(base.context_window),
            max_turns: self.max_turns.or(base.max_turns),
            max_tokens: self.max_tokens.or(base.max_tokens),
            max_answer_tokens: self.max_answer_tokens.or(base.max_answer_tokens),
            temperature: self.temperature.or(base.temperature),
            stream: self.stream.or(base.stream),
            run_allow: self.run_allow.or(base.run_allow),
            run_timeout: self.run_timeout.or(base.run_timeout),
            instructions: self.instructions.or(base.instructions),
        }
    }

    /// The keys that are set and belong to the other kind of executor.
    fn foreign_keys(&self, is_api: bool) -> Vec<&'static str> {
        let command = [
            ("argv", self.argv.is_some()),
            ("prompt_via", self.prompt_via.is_some()),
            ("usage_parser", self.usage_parser.is_some()),
            ("max_output", self.max_output.is_some()),
            ("limit_patterns", self.limit_patterns.is_some()),
        ];
        let api = [
            ("base_url", self.base_url.is_some()),
            ("model", self.model.is_some()),
            ("api_key_env", self.api_key_env.is_some()),
            ("allow_plain_http", self.allow_plain_http.is_some()),
            ("context_window", self.context_window.is_some()),
            ("max_turns", self.max_turns.is_some()),
            ("max_tokens", self.max_tokens.is_some()),
            ("max_answer_tokens", self.max_answer_tokens.is_some()),
            ("temperature", self.temperature.is_some()),
            ("stream", self.stream.is_some()),
            ("run_allow", self.run_allow.is_some()),
            ("run_timeout", self.run_timeout.is_some()),
            ("instructions", self.instructions.is_some()),
        ];
        let foreign: &[(&'static str, bool)] = if is_api { &command } else { &api };
        foreign
            .iter()
            .filter(|(_, set)| *set)
            .map(|(name, _)| *name)
            .collect()
    }

    /// Checks the keys of `kind = "openai-compat"`.
    fn check_api(&mut self, name: &str, problems: &mut Problems) -> ApiConfig {
        let key = |field: &str| format!("executor.{name}.{field}");
        let allow_plain_http = self.allow_plain_http.unwrap_or(false);

        let mut base_url = self.base_url.take().unwrap_or_default();
        while base_url.ends_with('/') {
            base_url.pop();
        }
        if base_url.is_empty() {
            problems.add(
                key("base_url"),
                "is required: the address of the server up to /chat/completions, such as \
                 \"http://127.0.0.1:11434/v1\"",
            );
        } else if base_url
            .chars()
            .any(|c| c.is_control() || c.is_whitespace())
            || base_url.contains(['?', '#'])
        {
            problems.add(
                key("base_url"),
                "must be a plain address, without spaces, a query or a fragment",
            );
        } else if base_url.contains('@') {
            // The value is not repeated: what stands before the sign may be
            // a password.
            problems.add(
                key("base_url"),
                "must not carry a user or a password; name the variable that holds the key in \
                 api_key_env",
            );
        } else if base_url.starts_with("https://") && base_url.len() > "https://".len() {
        } else if base_url.starts_with("http://") {
            if !is_loopback_http(&base_url) && !allow_plain_http {
                problems.add(
                    key("base_url"),
                    "is plain http to another machine: the prompts, the code and the key travel \
                     unprotected. Use https, or set allow_plain_http = true if that network is \
                     yours",
                );
            }
        } else {
            problems.add(key("base_url"), "must start with http:// or https://");
        }

        let model = self.model.take().unwrap_or_default();
        if model.trim().is_empty() {
            problems.add(
                key("model"),
                "is required: the name the server knows the model by",
            );
        } else if model.chars().any(char::is_control) || model.len() > 200 {
            problems.add(
                key("model"),
                "must be at most 200 bytes without control characters",
            );
        }

        let api_key_env = self.api_key_env.take();
        if api_key_env
            .as_deref()
            .is_some_and(|variable| !is_valid_env_name(variable))
        {
            // The value is not repeated: a key pasted here by mistake must
            // not travel on into logs.
            problems.add(
                key("api_key_env"),
                "is not the name of an environment variable; name the variable here, never the \
                 key",
            );
        }

        let context_window = self.context_window;
        if context_window.is_some_and(|tokens| tokens < 1024) {
            problems.add(
                key("context_window"),
                "must be at least 1024 tokens; the task and the tools alone need more",
            );
        }
        let max_turns = self.max_turns.unwrap_or(DEFAULT_API_MAX_TURNS);
        if !(1..=10_000).contains(&max_turns) {
            problems.add(key("max_turns"), "must be between 1 and 10000");
        }
        let max_tokens = self.max_tokens.unwrap_or(DEFAULT_API_MAX_TOKENS);
        if max_tokens == 0 {
            problems.add(key("max_tokens"), "must be greater than 0");
        }
        let max_answer_tokens = self.max_answer_tokens;
        if max_answer_tokens == Some(0) {
            problems.add(key("max_answer_tokens"), "must be greater than 0");
        }
        if let (Some(answer), Some(window)) = (max_answer_tokens, context_window)
            && u64::from(answer) >= window
        {
            problems.add(
                key("max_answer_tokens"),
                "must be smaller than context_window: the answer shares the context with the \
                 question",
            );
        }
        let temperature_milli = match self.temperature {
            None => None,
            Some(value) if (0.0..=2.0).contains(&value) =>
            {
                #[allow(
                    clippy::cast_possible_truncation,
                    clippy::cast_sign_loss,
                    reason = "between 0 and 2000 after the check"
                )]
                Some((value * 1000.0).round() as u32)
            }
            Some(_) => {
                problems.add(key("temperature"), "must be between 0 and 2");
                None
            }
        };

        let mut run_allow = Vec::new();
        for (index, program) in self
            .run_allow
            .take()
            .unwrap_or_default()
            .into_iter()
            .enumerate()
        {
            let plain = !program.is_empty()
                && program.len() <= 100
                && !program.starts_with('-')
                && program
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "-_.+".contains(c));
            if !plain {
                problems.add(
                    format!("executor.{name}.run_allow[{index}]"),
                    "is not the name of a program; give names such as \"cargo\", without a path \
                     and without arguments",
                );
            } else if !run_allow.contains(&program) {
                run_allow.push(program);
            }
        }
        if run_allow.len() > MAX_RUN_ALLOW {
            problems.add(
                key("run_allow"),
                format!("has more than {MAX_RUN_ALLOW} entries"),
            );
        }

        let run_timeout = self
            .run_timeout
            .take()
            .and_then(|text| positive_duration(&key("run_timeout"), &text, problems))
            .unwrap_or(DEFAULT_API_RUN_TIMEOUT);

        // The model reads what its programs print, and it is no business of
        // theirs who asks the server.
        if let Some(variable) = &api_key_env
            && self.env_allow.iter().flatten().any(|name| name == variable)
        {
            problems.add(
                key("env_allow"),
                "names the variable of api_key_env; the key is for the engine, and the programs \
                 the model runs do not get it",
            );
        }

        let instructions = match self.instructions.as_deref() {
            None | Some("short") => Instructions::Short,
            Some("detailed") => Instructions::Detailed,
            Some(other) => {
                problems.add(
                    key("instructions"),
                    format!("{other:?} is not a way to instruct; use \"short\" or \"detailed\""),
                );
                Instructions::Short
            }
        };

        ApiConfig {
            instructions,
            base_url,
            model,
            api_key_env,
            allow_plain_http,
            context_window,
            max_turns,
            max_tokens,
            max_answer_tokens,
            temperature_milli,
            stream: self.stream.unwrap_or(true),
            run_allow,
            run_timeout,
        }
    }

    fn check(self, name: &str, problems: &mut Problems) -> ExecutorConfig {
        let key = |field: &str| format!("executor.{name}.{field}");
        if !is_valid_gate_name(name) {
            problems.add(
                format!("executor.{name}"),
                format!(
                    "{name:?} is not a valid name; use 1 to {MAX_NAME_LEN} lowercase letters, \
                     digits, hyphens and underscores, starting with a letter or digit"
                ),
            );
        }

        // A preset that cannot be used is one problem. The keys it would
        // have supplied are not reported as missing on top of it.
        let mut preset = None;
        let mut preset_failed = false;
        let raw = match self.preset.clone() {
            None => self,
            Some(wanted) => match load_preset(&wanted) {
                Some(Ok((version, base))) => {
                    preset = Some((wanted, version));
                    self.over(base)
                }
                Some(Err(message)) => {
                    preset_failed = true;
                    problems.add(
                        key("preset"),
                        format!(
                            "the preset {wanted:?} that ships with this engine is broken: \
                             {message}"
                        ),
                    );
                    self
                }
                None => {
                    preset_failed = true;
                    problems.add(
                        key("preset"),
                        format!(
                            "there is no preset {wanted:?}; the presets are {}",
                            preset_names().join(", ")
                        ),
                    );
                    self
                }
            },
        };

        let mut raw = raw;
        let is_api = match raw.kind.as_deref() {
            Some("command") => false,
            Some("openai-compat") => true,
            Some(other) => {
                problems.add(
                    key("kind"),
                    format!(
                        "{other:?} is not a kind of executor; use \"command\" or \
                         \"openai-compat\""
                    ),
                );
                false
            }
            None if preset_failed => false,
            None => {
                problems.add(
                    key("kind"),
                    "is required; use \"command\" or \"openai-compat\"",
                );
                false
            }
        };
        let kind_is_known = matches!(raw.kind.as_deref(), Some("command" | "openai-compat"));
        if kind_is_known {
            for field in raw.foreign_keys(is_api) {
                problems.add(
                    key(field),
                    if is_api {
                        "belongs to kind = \"command\"; an executor of kind = \"openai-compat\" \
                         starts no agent program"
                    } else {
                        "belongs to kind = \"openai-compat\"; an executor of kind = \"command\" \
                         leaves the model to its program"
                    },
                );
            }
        }
        let api = is_api.then(|| raw.check_api(name, problems));

        let argv = if is_api {
            Vec::new()
        } else {
            raw.argv.take().unwrap_or_default()
        };
        if is_api {
        } else if argv.first().is_none_or(|program| program.trim().is_empty()) {
            if !preset_failed {
                problems.add(
                    key("argv"),
                    "is required: the program and its arguments, one list entry each",
                );
            }
        } else if argv.iter().any(|arg| arg.contains('\0')) {
            problems.add(key("argv"), "must not contain a NUL character");
        }

        let prompt_via = match raw.prompt_via.as_deref() {
            None => PromptVia::Stdin,
            Some(name) => PromptVia::from_name(name).unwrap_or_else(|| {
                problems.add(
                    key("prompt_via"),
                    format!(
                        "{name:?} is not a way to pass the prompt; use \"stdin\", \"arg\" or \
                         \"file\""
                    ),
                );
                PromptVia::Stdin
            }),
        };
        let names_prompt_file = argv.iter().any(|arg| arg.contains(PROMPT_FILE_PLACEHOLDER));
        if names_prompt_file && prompt_via != PromptVia::File {
            problems.add(
                key("argv"),
                format!("uses {PROMPT_FILE_PLACEHOLDER}, which is only filled in with prompt_via = \"file\""),
            );
        }

        let usage_parser = match raw.usage_parser.as_deref() {
            None => UsageParser::None,
            Some(name) => UsageParser::from_name(name).unwrap_or_else(|| {
                problems.add(
                    key("usage_parser"),
                    format!(
                        "{name:?} is not a known output format; use \"none\", \"claude-json\" \
                         or \"codex-jsonl\""
                    ),
                );
                UsageParser::None
            }),
        };

        let mut env_allow = Vec::new();
        for (index, variable) in raw.env_allow.unwrap_or_default().into_iter().enumerate() {
            if !is_valid_env_name(&variable) {
                // The value is not repeated: a key pasted here by mistake
                // must not travel on into logs.
                problems.add(
                    format!("executor.{name}.env_allow[{index}]"),
                    "is not the name of an environment variable; list names here, never values",
                );
            } else if !env_allow.contains(&variable) {
                env_allow.push(variable);
            }
        }

        let timeout = raw
            .timeout
            .and_then(|text| positive_duration(&key("timeout"), &text, problems))
            .unwrap_or(DEFAULT_EXECUTOR_TIMEOUT);
        let idle_timeout = raw
            .idle_timeout
            .and_then(|text| positive_duration(&key("idle_timeout"), &text, problems))
            .or(is_api.then_some(DEFAULT_API_IDLE_TIMEOUT));
        let max_output = match raw.max_output.as_deref().map(parse_size) {
            None => DEFAULT_EXECUTOR_MAX_OUTPUT,
            Some(Ok(0)) => {
                problems.add(key("max_output"), "must be greater than 0");
                DEFAULT_EXECUTOR_MAX_OUTPUT
            }
            Some(Ok(bytes)) => bytes,
            Some(Err(message)) => {
                problems.add(key("max_output"), message);
                DEFAULT_EXECUTOR_MAX_OUTPUT
            }
        };

        let limit_patterns = raw.limit_patterns.unwrap_or_default();
        if limit_patterns.len() > MAX_LIMIT_PATTERNS {
            problems.add(
                key("limit_patterns"),
                format!("has more than {MAX_LIMIT_PATTERNS} entries"),
            );
        }
        for pattern in &limit_patterns {
            if pattern.trim().is_empty() {
                // An empty pattern is found in every output, and every
                // failure would then be taken for a used-up allowance.
                problems.add(key("limit_patterns"), "must not contain an empty entry");
            } else if pattern.len() > MAX_LIMIT_PATTERN_LEN {
                problems.add(
                    key("limit_patterns"),
                    format!("has an entry longer than {MAX_LIMIT_PATTERN_LEN} bytes"),
                );
            }
        }

        let network = match raw.network.as_deref() {
            None => None,
            Some("deny") => Some(SandboxNetwork::Deny),
            Some("host") => Some(SandboxNetwork::Host),
            Some("allowlist") => Some(SandboxNetwork::Allowlist),
            Some(other) => {
                problems.add(
                    key("network"),
                    format!("{other:?} is not a choice; use \"deny\", \"allowlist\" or \"host\""),
                );
                None
            }
        };
        let allow = super::check_allow(
            &format!("executor.{name}"),
            network,
            raw.allow.take(),
            problems,
        );
        let mut paths = |field: &str, given: Option<Vec<String>>| {
            let mut kept = Vec::new();
            for (index, path) in given.unwrap_or_default().into_iter().enumerate() {
                if !super::is_sandbox_path(&path) {
                    problems.add(
                        format!("executor.{name}.{field}[{index}]"),
                        format!(
                            "{path:?} is not a path the confinement can take: \
                             it has to start with / or ~/"
                        ),
                    );
                } else if !kept.contains(&path) {
                    kept.push(path);
                }
            }
            kept
        };
        let sandbox = ExecutorSandbox {
            network,
            allow,
            read_only: paths("read_only", raw.read_only.take()),
            writable: paths("writable", raw.writable.take()),
        };

        let max_concurrent = raw.max_concurrent.or(is_api.then_some(1));
        if max_concurrent.is_some_and(|calls| !(1..=MAX_CONCURRENT_CALLS).contains(&calls)) {
            problems.add(
                key("max_concurrent"),
                format!("must be between 1 and {MAX_CONCURRENT_CALLS}"),
            );
        }

        ExecutorConfig {
            name: name.to_owned(),
            preset,
            argv,
            prompt_via,
            usage_parser,
            env_allow,
            timeout,
            idle_timeout,
            max_output,
            limit_patterns,
            max_concurrent,
            sandbox,
            api,
        }
    }
}

/// Which executor each agent phase uses, by name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PhaseExecutors {
    /// For the plan phase.
    pub plan: String,
    /// For the build phase.
    pub build: String,
    /// For the feedback phase.
    pub feedback: String,
}

impl PhaseExecutors {
    /// The executor name for `phase`; `None` for the experiment phase,
    /// which calls no agent.
    #[must_use]
    pub fn get(&self, phase: Phase) -> Option<&str> {
        match phase {
            Phase::Plan => Some(&self.plan),
            Phase::Build => Some(&self.build),
            Phase::Feedback => Some(&self.feedback),
            Phase::Experiment => None,
        }
    }
}

/// Checks the `[executor.*]` and `[phase.*]` tables together.
///
/// Returns the executors in name order and, when there is at least one, the
/// executor of each agent phase. A configuration without executors is valid:
/// it can still run gates.
pub(super) fn check(
    executors: BTreeMap<String, RawExecutor>,
    mut phases: BTreeMap<String, RawPhase>,
    problems: &mut Problems,
) -> (Vec<ExecutorConfig>, Option<PhaseExecutors>) {
    let executors: Vec<ExecutorConfig> = executors
        .into_iter()
        .map(|(name, raw)| raw.check(&name, problems))
        .collect();
    // With one executor there is nothing to choose.
    let only = match executors.as_slice() {
        [one] => Some(one.name.clone()),
        _ => None,
    };

    let mut resolve = |phase: Phase, problems: &mut Problems| {
        let key = format!("phase.{phase}.executor");
        match phases.remove(phase.as_str()).and_then(|raw| raw.executor) {
            Some(name) => {
                if !executors.iter().any(|executor| executor.name == name) {
                    problems.add(key, format!("there is no [executor.{name}] table"));
                }
                name
            }
            None => only.clone().unwrap_or_else(|| {
                if executors.len() > 1 {
                    problems.add(key, "is required when there is more than one executor");
                }
                String::new()
            }),
        }
    };
    let chosen = PhaseExecutors {
        plan: resolve(Phase::Plan, problems),
        build: resolve(Phase::Build, problems),
        feedback: resolve(Phase::Feedback, problems),
    };
    for unknown in phases.keys() {
        problems.add(
            format!("phase.{unknown}"),
            "is not a phase that calls an agent; those are plan, build and feedback",
        );
    }

    let chosen = (!executors.is_empty()).then_some(chosen);
    (executors, chosen)
}

#[cfg(test)]
mod tests {
    use super::super::{Config, ConfigError, Problem};
    use super::*;

    const MINIMAL: &str = "version = 1\n[campaign]\nname = \"demo\"\n";
    const SCRIPT: &str = "[executor.script]\nkind = \"command\"\nargv = [\"./agent.sh\"]\n";

    fn parse(extra: &str) -> Config {
        Config::from_toml_str(&format!("{MINIMAL}{extra}"))
            .unwrap_or_else(|error| panic!("rejected:\n{error}"))
    }

    fn problems_of(extra: &str) -> Vec<Problem> {
        match Config::from_toml_str(&format!("{MINIMAL}{extra}")) {
            Err(ConfigError::Invalid(problems)) => problems,
            other => panic!("expected problems, got {other:?}"),
        }
    }

    /// Asserts that `extra` yields exactly one problem, about `key`, whose
    /// message contains `needle`.
    fn assert_problem(extra: &str, key: &str, needle: &str) {
        let problems = problems_of(extra);
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert_eq!(problems[0].key, key, "{problems:?}");
        assert!(
            problems[0].message.contains(needle),
            "{:?} does not mention {needle:?}",
            problems[0].message
        );
    }

    #[test]
    fn a_model_server_is_asked_one_thing_at_a_time_unless_the_file_says_otherwise() {
        let server = "[executor.a]\nkind = \"openai-compat\"\n\
                      base_url = \"http://127.0.0.1:1/v1\"\nmodel = \"m\"\n";
        let calls = |text: &str| parse(text).executors[0].max_concurrent;
        assert_eq!(calls(server), Some(1));
        assert_eq!(calls(&format!("{server}max_concurrent = 4\n")), Some(4));
        assert_eq!(calls(SCRIPT), None);
        assert_eq!(calls(&format!("{SCRIPT}max_concurrent = 2\n")), Some(2));
        for wrong in [0, 65] {
            assert_problem(
                &format!("{SCRIPT}max_concurrent = {wrong}\n"),
                "executor.script.max_concurrent",
                "between 1 and 64",
            );
        }
    }

    #[test]
    fn every_shipped_preset_is_a_valid_executor() {
        for name in preset_names() {
            let mut problems = Problems::default();
            let for_a_server = ["llama-cpp", "ollama", "vllm"].contains(&name);
            let raw = RawExecutor {
                preset: Some(name.to_owned()),
                // The one thing no preset can know.
                model: for_a_server.then(|| "some-model".to_owned()),
                ..RawExecutor::default()
            };
            let executor = raw.check("agent", &mut problems);
            assert!(problems.0.is_empty(), "{name}: {:?}", problems.0);
            assert_eq!(executor.preset, Some((name.to_owned(), 1)));
            // An agent that hangs must not hold the loop for the whole
            // timeout.
            assert!(executor.idle_timeout.is_some(), "{name}");
            assert!(preset_text(name).is_some_and(|text| text.contains("checked = ")));
            if for_a_server {
                let api = executor.api.as_ref().unwrap();
                assert!(is_loopback_http(&api.base_url), "{name}");
                assert!(executor.argv.is_empty());
            } else {
                assert!(!executor.argv.is_empty());
                // One that reports nothing cannot be budgeted.
                assert_ne!(executor.usage_parser, UsageParser::None, "{name}");
                assert!(!executor.limit_patterns.is_empty(), "{name}");
            }
        }
        // A preset for a server still needs the name of the model.
        let mut problems = Problems::default();
        let raw = RawExecutor {
            preset: Some("ollama".to_owned()),
            ..RawExecutor::default()
        };
        let _ = raw.check("agent", &mut problems);
        assert_eq!(problems.0.len(), 1, "{:?}", problems.0);
        assert_eq!(problems.0[0].key, "executor.agent.model");
        assert_eq!(preset_text("nothing"), None);
    }

    #[test]
    fn what_a_reader_reports_is_known_before_anything_runs() {
        let reports = |parser: UsageParser| (parser.reports_tokens(), parser.reports_cost());
        assert_eq!(reports(UsageParser::None), (false, false));
        assert_eq!(reports(UsageParser::ClaudeJson), (true, true));
        assert_eq!(reports(UsageParser::CodexJsonl), (true, false));
    }

    #[test]
    fn a_file_without_executors_is_valid_and_has_no_agent() {
        let config = parse("");
        assert!(config.executors.is_empty());
        assert_eq!(config.phases, None);
        for phase in Phase::ALL {
            assert_eq!(config.executor_for(phase), None);
        }
    }

    #[test]
    fn a_plain_command_gets_the_defaults() {
        let config = parse(SCRIPT);
        assert_eq!(
            config.executors,
            vec![ExecutorConfig {
                name: "script".into(),
                preset: None,
                argv: vec!["./agent.sh".into()],
                prompt_via: PromptVia::Stdin,
                usage_parser: UsageParser::None,
                env_allow: vec![],
                timeout: Duration::from_secs(45 * 60),
                idle_timeout: None,
                max_output: 256 * 1024 * 1024,
                limit_patterns: vec![],
                max_concurrent: None,
                sandbox: ExecutorSandbox::default(),
                api: None,
            }]
        );
    }

    #[test]
    fn every_key_is_read_as_written() {
        let config = parse(
            r#"
            [executor.mine]
            kind = "command"
            argv = ["agent", "--prompt", "{prompt_file}", "--out", "{last_message_file}"]
            prompt_via = "file"
            usage_parser = "codex-jsonl"
            env_allow = ["AGENT_KEY", "AGENT_KEY", "_OTHER"]
            timeout = "1h30m"
            idle_timeout = "90s"
            max_output = "1MiB"
            limit_patterns = ["quota", "Try again later"]
            "#,
        );
        assert_eq!(
            config.executors,
            vec![ExecutorConfig {
                name: "mine".into(),
                preset: None,
                argv: [
                    "agent",
                    "--prompt",
                    "{prompt_file}",
                    "--out",
                    "{last_message_file}"
                ]
                .map(String::from)
                .to_vec(),
                prompt_via: PromptVia::File,
                usage_parser: UsageParser::CodexJsonl,
                // Named twice, allowed once.
                env_allow: vec!["AGENT_KEY".into(), "_OTHER".into()],
                timeout: Duration::from_secs(90 * 60),
                idle_timeout: Some(Duration::from_secs(90)),
                max_output: 1024 * 1024,
                limit_patterns: vec!["quota".into(), "Try again later".into()],
                max_concurrent: None,
                sandbox: ExecutorSandbox::default(),
                api: None,
            }]
        );
    }

    #[test]
    fn a_preset_fills_in_what_the_table_leaves_out() {
        let config = parse("[executor.cloud]\npreset = \"claude-code\"\n");
        let cloud = &config.executors[0];
        assert_eq!(cloud.name, "cloud");
        assert_eq!(cloud.preset, Some(("claude-code".into(), 1)));
        assert_eq!(cloud.argv[..2], ["claude", "-p"]);
        assert_eq!(cloud.prompt_via, PromptVia::Stdin);
        assert_eq!(cloud.usage_parser, UsageParser::ClaudeJson);
        assert_eq!(cloud.env_allow, ["ANTHROPIC_API_KEY"]);
        assert_eq!(cloud.idle_timeout, Some(Duration::from_secs(15 * 60)));
        assert_eq!(
            cloud.limit_patterns,
            ["You've hit your", "You\u{2019}ve hit your"]
        );

        let config = parse("[executor.other]\npreset = \"codex\"\n");
        let other = &config.executors[0];
        assert_eq!(other.argv[..2], ["codex", "exec"]);
        assert!(
            other
                .argv
                .iter()
                .any(|arg| arg == LAST_MESSAGE_FILE_PLACEHOLDER)
        );
        assert_eq!(other.usage_parser, UsageParser::CodexJsonl);
    }

    #[test]
    fn what_the_table_says_wins_over_the_preset() {
        let config = parse(
            r#"
            [executor.cloud]
            preset = "claude-code"
            argv = ["claude", "-p", "--output-format", "json", "--bare"]
            env_allow = []
            timeout = "10m"
            "#,
        );
        let cloud = &config.executors[0];
        // A list replaces the preset's list; it is not added to it.
        assert_eq!(
            cloud.argv,
            ["claude", "-p", "--output-format", "json", "--bare"]
        );
        assert!(cloud.env_allow.is_empty());
        assert_eq!(cloud.timeout, Duration::from_secs(600));
        // Untouched keys keep the preset's values.
        assert_eq!(cloud.usage_parser, UsageParser::ClaudeJson);
        assert_eq!(cloud.idle_timeout, Some(Duration::from_secs(15 * 60)));
        assert_eq!(cloud.preset, Some(("claude-code".into(), 1)));
    }

    #[test]
    fn executor_values_are_checked() {
        assert_problem(
            "[executor.a]\npreset = \"clade-code\"\n",
            "executor.a.preset",
            "the presets are claude-code, codex, llama-cpp, ollama, vllm",
        );
        assert_problem(
            "[executor.a]\nargv = [\"x\"]\n",
            "executor.a.kind",
            "is required",
        );
        assert_problem(
            "[executor.a]\nkind = \"plugin\"\nargv = [\"x\"]\n",
            "executor.a.kind",
            "not a kind of executor",
        );
        assert_problem(
            "[executor.a]\nkind = \"openai-compat\"\nargv = [\"x\"]\n\
             base_url = \"http://localhost:1/v1\"\nmodel = \"m\"\n",
            "executor.a.argv",
            "belongs to kind = \"command\"",
        );
        assert_problem(
            "[executor.a]\nkind = \"command\"\nargv = [\"x\"]\nmodel = \"m\"\n",
            "executor.a.model",
            "belongs to kind = \"openai-compat\"",
        );
        assert_problem(
            "[executor.a]\nkind = \"command\"\n",
            "executor.a.argv",
            "is required",
        );
        assert_problem(
            "[executor.a]\nkind = \"command\"\nargv = []\n",
            "executor.a.argv",
            "is required",
        );
        assert_problem(
            "[executor.a]\nkind = \"command\"\nargv = [\" \", \"x\"]\n",
            "executor.a.argv",
            "is required",
        );
        assert_problem(
            "[executor.a]\nkind = \"command\"\nargv = [\"x\", \"a\\u0000b\"]\n",
            "executor.a.argv",
            "NUL",
        );
        assert_problem(
            "[executor.a]\nkind = \"command\"\nargv = [\"x\"]\nprompt_via = \"pipe\"\n",
            "executor.a.prompt_via",
            "\"stdin\", \"arg\" or \"file\"",
        );
        assert_problem(
            "[executor.a]\nkind = \"command\"\nargv = [\"x\", \"{prompt_file}\"]\n",
            "executor.a.argv",
            "prompt_via = \"file\"",
        );
        assert_problem(
            "[executor.a]\nkind = \"command\"\nargv = [\"x\"]\nusage_parser = \"regex\"\n",
            "executor.a.usage_parser",
            "not a known output format",
        );
        assert_problem(
            "[executor.a]\nkind = \"command\"\nargv = [\"x\"]\ntimeout = \"0s\"\n",
            "executor.a.timeout",
            "longer than zero",
        );
        assert_problem(
            "[executor.a]\nkind = \"command\"\nargv = [\"x\"]\nidle_timeout = \"soon\"\n",
            "executor.a.idle_timeout",
            "",
        );
        assert_problem(
            "[executor.a]\nkind = \"command\"\nargv = [\"x\"]\nmax_output = \"0B\"\n",
            "executor.a.max_output",
            "greater than 0",
        );
        assert_problem(
            "[executor.Big]\nkind = \"command\"\nargv = [\"x\"]\n",
            "executor.Big",
            "not a valid name",
        );
    }

    #[test]
    fn an_environment_value_in_place_of_a_name_is_refused_without_repeating_it() {
        let problems = problems_of(
            "[executor.a]\nkind = \"command\"\nargv = [\"x\"]\n\
             env_allow = [\"GOOD\", \"hunter2-not-a-name\"]\n",
        );
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert_eq!(problems[0].key, "executor.a.env_allow[1]");
        assert!(problems[0].message.contains("names here, never values"));
        assert!(!problems[0].message.contains("hunter2"));
    }

    #[test]
    fn a_pattern_that_would_match_everything_is_refused() {
        // An empty pattern is found in every output: every failure would
        // look like a used-up allowance and the loop would wait instead of
        // counting it.
        for pattern in ["", "  "] {
            assert_problem(
                &format!("{SCRIPT}limit_patterns = [\"quota\", \"{pattern}\"]\n"),
                "executor.script.limit_patterns",
                "empty entry",
            );
        }
        let long = "x".repeat(MAX_LIMIT_PATTERN_LEN + 1);
        assert_problem(
            &format!("{SCRIPT}limit_patterns = [\"{long}\"]\n"),
            "executor.script.limit_patterns",
            "longer than",
        );
        let many = vec!["\"quota\""; MAX_LIMIT_PATTERNS + 1].join(", ");
        assert_problem(
            &format!("{SCRIPT}limit_patterns = [{many}]\n"),
            "executor.script.limit_patterns",
            "more than",
        );
        let most = vec!["\"quota\""; MAX_LIMIT_PATTERNS].join(", ");
        parse(&format!("{SCRIPT}limit_patterns = [{most}]\n"));
    }

    #[test]
    fn a_credential_in_an_executor_table_is_refused() {
        let key = format!("sk-{}", "a1".repeat(12));
        let problems = problems_of(&format!(
            "[executor.a]\nkind = \"command\"\nargv = [\"agent\", \"--api-key\", \"{key}\"]\n"
        ));
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert_eq!(problems[0].key, "executor.a.argv[2]");
        assert!(!problems[0].message.contains(&key));
    }

    #[test]
    fn an_unknown_key_in_an_executor_or_phase_table_is_an_error() {
        for extra in [
            format!("{SCRIPT}colour = \"red\"\n"),
            format!("{SCRIPT}[phase.plan]\nexecutor = \"script\"\nmodel = \"big\"\n"),
        ] {
            let error = Config::from_toml_str(&format!("{MINIMAL}{extra}")).unwrap_err();
            let ConfigError::Syntax(message) = &error else {
                panic!("{extra:?} gave {error:?}");
            };
            assert!(message.contains("unknown field"), "{message}");
        }
    }

    const TWO: &str = "[executor.big]\npreset = \"claude-code\"\n\
                       [executor.small]\nkind = \"command\"\nargv = [\"./agent.sh\"]\n";

    #[test]
    fn one_executor_serves_every_agent_phase() {
        let config = parse(SCRIPT);
        for phase in AGENT_PHASES {
            assert_eq!(
                config.executor_for(phase).map(|e| e.name.as_str()),
                Some("script")
            );
        }
        // The experiment phase runs gates, not an agent.
        assert_eq!(config.executor_for(Phase::Experiment), None);
    }

    #[test]
    fn with_several_executors_every_agent_phase_names_one() {
        let config = parse(&format!(
            "{TWO}[phase.plan]\nexecutor = \"big\"\n[phase.build]\nexecutor = \"small\"\n\
             [phase.feedback]\nexecutor = \"big\"\n"
        ));
        assert_eq!(
            config.phases,
            Some(PhaseExecutors {
                plan: "big".into(),
                build: "small".into(),
                feedback: "big".into(),
            })
        );
        assert_eq!(
            config.executor_for(Phase::Build).map(|e| e.name.as_str()),
            Some("small")
        );
        assert_eq!(
            config
                .executor_for(Phase::Feedback)
                .map(|e| e.name.as_str()),
            Some("big")
        );

        // Guessing which of two programs was meant would spend the wrong
        // account's money.
        let problems = problems_of(&format!("{TWO}[phase.plan]\nexecutor = \"big\"\n"));
        let keys: Vec<&str> = problems.iter().map(|p| p.key.as_str()).collect();
        assert_eq!(keys, ["phase.build.executor", "phase.feedback.executor"]);
        assert!(problems[0].message.contains("more than one executor"));
    }

    #[test]
    fn a_phase_can_only_name_an_executor_that_exists_and_a_phase_that_has_an_agent() {
        assert_problem(
            &format!("{SCRIPT}[phase.build]\nexecutor = \"scirpt\"\n"),
            "phase.build.executor",
            "no [executor.scirpt] table",
        );
        assert_problem(
            "[phase.plan]\nexecutor = \"ghost\"\n",
            "phase.plan.executor",
            "no [executor.ghost] table",
        );
        assert_problem(
            &format!("{SCRIPT}[phase.experiment]\nexecutor = \"script\"\n"),
            "phase.experiment",
            "plan, build and feedback",
        );
        assert_problem(
            &format!("{SCRIPT}[phase.deploy]\n"),
            "phase.deploy",
            "not a phase that calls an agent",
        );
        // An empty table for a real phase changes nothing.
        let config = parse(&format!("{SCRIPT}[phase.plan]\n"));
        assert_eq!(
            config.executor_for(Phase::Plan).map(|e| e.name.as_str()),
            Some("script")
        );
    }

    const LOCAL: &str = "[executor.local]\nkind = \"openai-compat\"\n\
                         base_url = \"http://127.0.0.1:11434/v1/\"\nmodel = \"some-model:7b\"\n";

    #[test]
    fn a_server_executor_gets_the_defaults() {
        let config = parse(LOCAL);
        assert_eq!(
            config.executors,
            vec![ExecutorConfig {
                name: "local".into(),
                preset: None,
                argv: vec![],
                prompt_via: PromptVia::Stdin,
                usage_parser: UsageParser::None,
                env_allow: vec![],
                timeout: Duration::from_secs(45 * 60),
                idle_timeout: Some(Duration::from_secs(10 * 60)),
                max_output: 256 * 1024 * 1024,
                limit_patterns: vec![],
                max_concurrent: Some(1),
                sandbox: ExecutorSandbox::default(),
                api: Some(ApiConfig {
                    // The slash at the end is gone.
                    base_url: "http://127.0.0.1:11434/v1".into(),
                    model: "some-model:7b".into(),
                    api_key_env: None,
                    allow_plain_http: false,
                    context_window: None,
                    max_turns: 60,
                    max_tokens: 2_000_000,
                    max_answer_tokens: None,
                    temperature_milli: None,
                    stream: true,
                    run_allow: vec![],
                    run_timeout: Duration::from_secs(5 * 60),
                    instructions: Instructions::Short,
                }),
            }]
        );
        let api = config.executors[0].api.as_ref().unwrap();
        assert_eq!(api.chat_url(), "http://127.0.0.1:11434/v1/chat/completions");
        assert_eq!(api.models_url(), "http://127.0.0.1:11434/v1/models");
        assert_eq!(api.temperature(), None);
    }

    #[test]
    fn every_key_of_a_server_executor_is_read_as_written() {
        let config = parse(
            r#"
            [executor.far]
            kind = "openai-compat"
            base_url = "https://models.example/v1"
            model = "big"
            api_key_env = "MODEL_KEY"
            context_window = 32768
            max_turns = 12
            max_tokens = 500000
            max_answer_tokens = 4096
            temperature = 0.2
            stream = false
            run_allow = ["cargo", "cargo", "make"]
            run_timeout = "20m"
            env_allow = ["CARGO_HOME", "CARGO_HOME"]
            timeout = "1h"
            idle_timeout = "90s"
            "#,
        );
        let executor = &config.executors[0];
        assert_eq!(executor.timeout, Duration::from_secs(3600));
        assert_eq!(executor.idle_timeout, Some(Duration::from_secs(90)));
        let api = executor.api.as_ref().unwrap();
        assert_eq!(api.base_url, "https://models.example/v1");
        assert_eq!(api.api_key_env.as_deref(), Some("MODEL_KEY"));
        assert_eq!(api.context_window, Some(32768));
        assert_eq!((api.max_turns, api.max_tokens), (12, 500_000));
        assert_eq!(api.max_answer_tokens, Some(4096));
        assert_eq!(api.temperature(), Some(0.2));
        assert!(!api.stream);
        assert_eq!(api.run_allow, ["cargo", "make"]);
        assert_eq!(api.run_timeout, Duration::from_secs(20 * 60));
        assert_eq!(executor.env_allow, ["CARGO_HOME"]);
    }

    #[test]
    fn a_server_executor_is_checked_key_by_key() {
        let with = |lines: &str| format!("{LOCAL}{lines}");
        let base = "[executor.local]\nkind = \"openai-compat\"\n";
        assert_problem(
            &format!("{base}model = \"m\"\n"),
            "executor.local.base_url",
            "is required",
        );
        assert_problem(
            &format!("{base}base_url = \"http://localhost:1/v1\"\n"),
            "executor.local.model",
            "is required",
        );
        for (address, needle) in [
            ("ftp://localhost/v1", "must start with http:// or https://"),
            ("localhost:11434/v1", "must start with http:// or https://"),
            ("http://localhost:1/v1?x=1", "plain address"),
            ("http://local host:1/v1", "plain address"),
            (
                "http://192.168.0.7:11434/v1",
                "plain http to another machine",
            ),
            (
                "http://localhost.example:1/v1",
                "plain http to another machine",
            ),
        ] {
            assert_problem(
                &format!("{base}model = \"m\"\nbase_url = \"{address}\"\n"),
                "executor.local.base_url",
                needle,
            );
        }
        // What stands before the sign is not repeated.
        let stand_in = ["http://someone", "qqqq@localhost:1/v1"].join(":");
        let problems = problems_of(&format!("{base}model = \"m\"\nbase_url = \"{stand_in}\"\n"));
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(problems[0].message.contains("must not carry a user"));
        assert!(!problems[0].message.contains("qqqq"), "{problems:?}");

        parse(&format!(
            "{base}model = \"m\"\nbase_url = \"http://192.168.0.7:11434/v1\"\n\
             allow_plain_http = true\n"
        ));
        parse(&format!(
            "{base}model = \"m\"\nbase_url = \"http://[::1]:8080/v1\"\n"
        ));

        assert_problem(
            &with("api_key_env = \"not a name\"\n"),
            "executor.local.api_key_env",
            "never the key",
        );
        assert_problem(
            &with("context_window = 512\n"),
            "executor.local.context_window",
            "at least 1024",
        );
        assert_problem(
            &with("max_turns = 0\n"),
            "executor.local.max_turns",
            "between",
        );
        assert_problem(
            &with("max_tokens = 0\n"),
            "executor.local.max_tokens",
            "greater than 0",
        );
        assert_problem(
            &with("context_window = 4096\nmax_answer_tokens = 4096\n"),
            "executor.local.max_answer_tokens",
            "smaller than context_window",
        );
        assert_problem(
            &with("temperature = 2.5\n"),
            "executor.local.temperature",
            "between 0 and 2",
        );
        for entry in ["/usr/bin/cargo", "cargo test", "-rf", ""] {
            assert_problem(
                &with(&format!("run_allow = [\"cargo\", \"{entry}\"]\n")),
                "executor.local.run_allow[1]",
                "not the name of a program",
            );
        }
        assert_problem(
            &with("instructions = \"long\"\n"),
            "executor.local.instructions",
            "use \"short\" or \"detailed\"",
        );
        assert_eq!(
            parse(&with("instructions = \"detailed\"\n")).executors[0]
                .api
                .as_ref()
                .unwrap()
                .instructions,
            Instructions::Detailed
        );
        assert_problem(
            &with("max_output = \"1MiB\"\n"),
            "executor.local.max_output",
            "belongs to kind = \"command\"",
        );
        assert_problem(
            &with("run_timeout = \"0s\"\n"),
            "executor.local.run_timeout",
            "",
        );
        assert_problem(
            &with("api_key_env = \"MODEL_KEY\"\nenv_allow = [\"HOME\", \"MODEL_KEY\"]\n"),
            "executor.local.env_allow",
            "the programs the model runs do not get it",
        );
    }

    #[test]
    fn only_this_machine_counts_as_loopback() {
        for url in [
            "http://127.0.0.1",
            "http://127.0.0.1:8080/v1",
            "http://localhost:11434/v1",
            "http://[::1]:1/x",
        ] {
            assert!(is_loopback_http(url), "{url}");
        }
        for url in [
            "https://127.0.0.1/",
            "http://127.0.0.1.example/",
            "http://localhost@example.org/",
            "http://localhost:80@example.org/",
            "http://localhost:x/",
            "http://[::1/",
            "http://10.0.0.1/",
        ] {
            assert!(!is_loopback_http(url), "{url}");
        }
    }
}
