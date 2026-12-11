//! The `[executor.<name>]` and `[phase.<name>]` tables: which program does
//! the work of a phase, and how it is started.
//!
//! An executor is a command line. What differs from one agent program to the
//! next (how it takes its prompt, how it reports tokens, what it prints when
//! a plan's allowance is used up) is data in these tables, and for programs
//! that many people use the data ships with the engine as a *preset*.

use std::collections::BTreeMap;
use std::time::Duration;

use serde::Deserialize;

use super::{
    MAX_NAME_LEN, Problems, is_valid_env_name, is_valid_gate_name, parse_size, positive_duration,
};
use crate::Phase;

/// Placeholder in `argv` for the file that holds the prompt.
pub const PROMPT_FILE_PLACEHOLDER: &str = "{prompt_file}";

/// Placeholder in `argv` for a file the program writes its final message to.
pub const LAST_MESSAGE_FILE_PLACEHOLDER: &str = "{last_message_file}";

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
    /// ones. This is where an API key is let through, by name.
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
}

/// A preset as shipped: a version, the day it was checked, and an executor
/// table.
struct Preset {
    name: &'static str,
    text: &'static str,
}

const PRESETS: [Preset; 2] = [
    Preset {
        name: "claude-code",
        text: include_str!("../../presets/claude-code.toml"),
    },
    Preset {
        name: "codex",
        text: include_str!("../../presets/codex.toml"),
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
            timeout: self.timeout.or(base.timeout),
            idle_timeout: self.idle_timeout.or(base.idle_timeout),
            max_output: self.max_output.or(base.max_output),
            limit_patterns: self.limit_patterns.or(base.limit_patterns),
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

        match raw.kind.as_deref() {
            Some("command") => {}
            Some("openai-compat") => problems.add(
                key("kind"),
                "the built-in agent for OpenAI-compatible servers arrives with a later \
                 milestone; for now use kind = \"command\" with an agent program",
            ),
            Some(other) => problems.add(
                key("kind"),
                format!("{other:?} is not a kind of executor; use \"command\""),
            ),
            None if preset_failed => {}
            None => problems.add(key("kind"), "is required; use \"command\""),
        }

        let argv = raw.argv.unwrap_or_default();
        if argv.first().is_none_or(|program| program.trim().is_empty()) {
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
            .and_then(|text| positive_duration(&key("idle_timeout"), &text, problems));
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
    fn every_shipped_preset_is_a_valid_executor() {
        for name in preset_names() {
            let mut problems = Problems::default();
            let raw = RawExecutor {
                preset: Some(name.to_owned()),
                ..RawExecutor::default()
            };
            let executor = raw.check("agent", &mut problems);
            assert!(problems.0.is_empty(), "{name}: {:?}", problems.0);
            assert_eq!(executor.preset, Some((name.to_owned(), 1)));
            assert!(!executor.argv.is_empty());
            // An agent that hangs must not hold the loop for the whole
            // timeout, and one that reports nothing cannot be budgeted.
            assert!(executor.idle_timeout.is_some(), "{name}");
            assert_ne!(executor.usage_parser, UsageParser::None, "{name}");
            assert!(!executor.limit_patterns.is_empty(), "{name}");
            assert!(preset_text(name).is_some_and(|text| text.contains("checked = ")));
        }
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
            "the presets are claude-code, codex",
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
            "[executor.a]\nkind = \"openai-compat\"\nargv = [\"x\"]\n",
            "executor.a.kind",
            "later milestone",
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
}
