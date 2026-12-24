//! The plan of an iteration, as the engine checks it.
//!
//! The planning agent writes two files: `plan.md` for people and
//! `plan.json` for the engine. This module reads the second one. The engine
//! does not take the agent's word for anything, so the file is checked
//! field by field, and what is wrong with it is collected into a list that
//! goes back to the agent with the next attempt.
//!
//! ```json
//! {
//!   "item": "0012-advantage",
//!   "title": "Advantage and disadvantage for the dice roller",
//!   "kind": "feature",
//!   "rationale": "Players roll with advantage all the time; the roller cannot do it.",
//!   "acceptance": [
//!     {"text": "the test suite passes", "gate": "test"},
//!     {"text": "the roller has its own module", "file": "src/dice.rs"}
//!   ],
//!   "scope": ["src/dice.rs", "tests/dice.rs"],
//!   "risk": "low"
//! }
//! ```
//!
//! An acceptance criterion counts only in a form a machine can check: a
//! gate that must pass, or a file that must exist. Criteria about metrics
//! join these when the engine collects metrics. Fields the engine does not
//! know are ignored: an agent that adds notes of its own does no harm.

use serde::Serialize;
use serde_json::{Map, Value};

use crate::config::{Problem, is_valid_gate_name};

/// Largest accepted `plan.json`, in bytes.
pub const MAX_PLAN_BYTES: usize = 64 * 1024;

/// Longest accepted title, in characters.
pub const MAX_TITLE_CHARS: usize = 120;

/// Longest accepted rationale, in bytes.
pub const MAX_RATIONALE_BYTES: usize = 8 * 1024;

/// Most acceptance criteria a plan may have.
pub const MAX_CRITERIA: usize = 20;

/// Longest accepted text of one criterion, in bytes.
pub const MAX_CRITERION_BYTES: usize = 500;

/// Most paths a plan's scope may name.
pub const MAX_SCOPE_PATHS: usize = 50;

/// Longest accepted identifier of a backlog item, in bytes.
pub const MAX_ITEM_ID_LEN: usize = 63;

/// The kind of work an item or a plan is.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum WorkKind {
    /// Something the product could not do before.
    Feature,
    /// A defect.
    Bug,
    /// Tests for what exists.
    Test,
    /// Speed or resource use.
    Perf,
    /// The same behaviour, organized differently.
    Refactor,
    /// Documentation.
    Docs,
    /// Upkeep: dependencies, build files, tidying.
    Chore,
}

impl WorkKind {
    /// Every kind, in the order of the documentation.
    pub const ALL: [Self; 7] = [
        Self::Feature,
        Self::Bug,
        Self::Test,
        Self::Perf,
        Self::Refactor,
        Self::Docs,
        Self::Chore,
    ];

    /// The word used in files: `feature`, `bug`, and so on.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Feature => "feature",
            Self::Bug => "bug",
            Self::Test => "test",
            Self::Perf => "perf",
            Self::Refactor => "refactor",
            Self::Docs => "docs",
            Self::Chore => "chore",
        }
    }

    /// Reads the word used in files.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.as_str() == text)
    }

    pub(crate) fn expected() -> String {
        Self::ALL.map(Self::as_str).join(", ")
    }
}

/// How much could go wrong, in the planner's own estimate.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Risk {
    /// Little.
    Low,
    /// Something.
    Medium,
    /// A lot.
    High,
}

impl Risk {
    /// `low`, `medium` or `high`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
        }
    }
}

/// How one acceptance criterion is checked.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Check {
    /// The gate of this name passes.
    Gate(String),
    /// A file exists at this path in the finished tree.
    File(String),
}

/// One acceptance criterion.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Criterion {
    /// What it says, for people.
    pub text: String,
    /// How the engine checks it.
    pub check: Check,
}

/// A checked plan.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Plan {
    /// The identifier of the backlog item the iteration works on.
    pub item: String,
    /// One line that says what the iteration does. It becomes the title of
    /// the change.
    pub title: String,
    /// The kind of work.
    pub kind: WorkKind,
    /// Why this, why now.
    pub rationale: String,
    /// What must be true of the finished work. Never empty.
    pub acceptance: Vec<Criterion>,
    /// The paths the planner expects to touch. Never empty.
    pub scope: Vec<String>,
    /// The planner's estimate of the risk.
    pub risk: Risk,
}

/// Whether `id` can identify a backlog item: 1 to [`MAX_ITEM_ID_LEN`]
/// lowercase letters, digits and hyphens, starting with a letter or digit.
/// The identifier is part of a file name and of commit trailers.
#[must_use]
pub fn is_valid_item_id(id: &str) -> bool {
    let mut bytes = id.bytes();
    bytes
        .next()
        .is_some_and(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
        && bytes.all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        && id.len() <= MAX_ITEM_ID_LEN
}

/// Why `path` cannot name a file inside the repository, or `None` when it
/// can.
#[must_use]
pub fn relative_path_problem(path: &str) -> Option<&'static str> {
    if path.is_empty() {
        return Some("must not be empty");
    }
    if path.len() > 255 {
        return Some("is too long");
    }
    if path.starts_with('/') {
        return Some("must be relative to the root of the repository");
    }
    if path.chars().any(char::is_control) {
        return Some("must not contain control characters");
    }
    if path.split('/').any(|segment| segment == "..") {
        return Some("must not leave the repository with ..");
    }
    None
}

/// Why `title` cannot be the title of an item or a plan, or `None`.
pub(crate) fn title_problem(title: &str) -> Option<String> {
    if title.trim().is_empty() {
        return Some("must not be empty".to_owned());
    }
    if title.chars().any(char::is_control) {
        return Some("must be one line without control characters".to_owned());
    }
    let length = title.chars().count();
    if length > MAX_TITLE_CHARS {
        return Some(format!(
            "is {length} characters long; the limit is {MAX_TITLE_CHARS}"
        ));
    }
    None
}

struct Reader<'a> {
    object: &'a Map<String, Value>,
    problems: Vec<Problem>,
}

impl<'a> Reader<'a> {
    fn add(&mut self, key: impl Into<String>, message: impl Into<String>) {
        self.problems.push(Problem {
            key: key.into(),
            message: message.into(),
        });
    }

    /// A required text field.
    fn text(&mut self, key: &str) -> Option<String> {
        match self.object.get(key) {
            None | Some(Value::Null) => {
                self.add(key, "is required");
                None
            }
            Some(Value::String(text)) => Some(text.clone()),
            Some(_) => {
                self.add(key, "must be a string");
                None
            }
        }
    }

    /// A required list.
    fn list(&mut self, key: &str) -> Option<&'a Vec<Value>> {
        let object = self.object;
        match object.get(key) {
            None | Some(Value::Null) => {
                self.add(key, "is required");
                None
            }
            Some(Value::Array(list)) => Some(list),
            Some(_) => {
                self.add(key, "must be a list");
                None
            }
        }
    }
}

impl Plan {
    /// Reads and checks the content of a `plan.json`.
    ///
    /// `gates` are the names of the gates the campaign defines: a criterion
    /// may only refer to one of them.
    ///
    /// # Errors
    ///
    /// Returns everything that is wrong with the file, each with the field
    /// it is about.
    pub fn from_json(bytes: &[u8], gates: &[&str]) -> Result<Self, Vec<Problem>> {
        let whole = |message: String| {
            vec![Problem {
                key: "plan.json".to_owned(),
                message,
            }]
        };
        if bytes.len() > MAX_PLAN_BYTES {
            return Err(whole(format!(
                "is {} bytes long; the limit is {MAX_PLAN_BYTES}",
                bytes.len()
            )));
        }
        let value: Value = serde_json::from_slice(bytes)
            .map_err(|error| whole(format!("is not valid JSON: {error}")))?;
        let Value::Object(object) = &value else {
            return Err(whole("must be a JSON object".to_owned()));
        };
        let mut reader = Reader {
            object,
            problems: Vec::new(),
        };

        let item = reader.text("item");
        if let Some(item) = &item
            && !is_valid_item_id(item)
        {
            reader.add(
                "item",
                format!(
                    "{item:?} is not an item identifier; use 1 to {MAX_ITEM_ID_LEN} lowercase \
                     letters, digits and hyphens, starting with a letter or digit"
                ),
            );
        }

        let title = reader.text("title").map(|title| title.trim().to_owned());
        if let Some(problem) = title.as_deref().and_then(title_problem) {
            reader.add("title", problem);
        }

        let kind = reader.text("kind").and_then(|text| {
            let kind = WorkKind::parse(&text);
            if kind.is_none() {
                reader.add(
                    "kind",
                    format!(
                        "{text:?} is not a kind; use one of {}",
                        WorkKind::expected()
                    ),
                );
            }
            kind
        });

        let rationale = reader.text("rationale");
        if let Some(rationale) = &rationale {
            if rationale.trim().is_empty() {
                reader.add("rationale", "must not be empty");
            } else if rationale.len() > MAX_RATIONALE_BYTES {
                reader.add(
                    "rationale",
                    format!(
                        "is {} bytes long; the limit is {MAX_RATIONALE_BYTES}",
                        rationale.len()
                    ),
                );
            }
        }

        let acceptance = reader.list("acceptance").map(|list| {
            let entries: Vec<&Value> = list.iter().collect();
            criteria(&entries, gates, &mut reader)
        });

        let scope = reader.list("scope").map(|list| {
            let entries: Vec<&Value> = list.iter().collect();
            if entries.is_empty() {
                reader.add("scope", "must name at least one path the work will touch");
            }
            if entries.len() > MAX_SCOPE_PATHS {
                reader.add(
                    "scope",
                    format!(
                        "names {} paths; the limit is {MAX_SCOPE_PATHS}",
                        entries.len()
                    ),
                );
            }
            let mut paths = Vec::new();
            for (index, entry) in entries.into_iter().enumerate() {
                match entry {
                    Value::String(path) => match relative_path_problem(path) {
                        Some(problem) => reader.add(format!("scope[{index}]"), problem),
                        None => paths.push(path.clone()),
                    },
                    _ => reader.add(format!("scope[{index}]"), "must be a string"),
                }
            }
            paths
        });

        let risk = reader.text("risk").and_then(|text| {
            let risk = [Risk::Low, Risk::Medium, Risk::High]
                .into_iter()
                .find(|risk| risk.as_str() == text);
            if risk.is_none() {
                reader.add(
                    "risk",
                    format!("{text:?} is not a risk; use low, medium or high"),
                );
            }
            risk
        });

        if !reader.problems.is_empty() {
            return Err(reader.problems);
        }
        match (item, title, kind, rationale, acceptance, scope, risk) {
            (
                Some(item),
                Some(title),
                Some(kind),
                Some(rationale),
                Some(acceptance),
                Some(scope),
                Some(risk),
            ) => Ok(Self {
                item,
                title,
                kind,
                rationale,
                acceptance,
                scope,
                risk,
            }),
            // Every missing value added a problem above.
            _ => Err(whole("could not be read".to_owned())),
        }
    }

    /// The gates the acceptance criteria name, each once, in order.
    #[must_use]
    pub fn required_gates(&self) -> Vec<&str> {
        let mut names: Vec<&str> = Vec::new();
        for criterion in &self.acceptance {
            if let Check::Gate(name) = &criterion.check
                && !names.contains(&name.as_str())
            {
                names.push(name);
            }
        }
        names
    }
}

fn criteria(entries: &[&Value], gates: &[&str], reader: &mut Reader<'_>) -> Vec<Criterion> {
    if entries.is_empty() {
        reader.add(
            "acceptance",
            "needs at least one criterion that a gate or a file can confirm",
        );
    }
    if entries.len() > MAX_CRITERIA {
        reader.add(
            "acceptance",
            format!(
                "has {} criteria; the limit is {MAX_CRITERIA}",
                entries.len()
            ),
        );
    }
    let mut checked = Vec::new();
    for (index, entry) in entries.iter().enumerate() {
        let key = |field: &str| format!("acceptance[{index}]{field}");
        let Value::Object(object) = entry else {
            reader.add(
                key(""),
                "must be an object with \"text\" and either \"gate\" or \"file\"",
            );
            continue;
        };
        let text = match object.get("text") {
            Some(Value::String(text)) if text.trim().is_empty() => {
                reader.add(key(".text"), "must not be empty");
                None
            }
            Some(Value::String(text)) if text.len() > MAX_CRITERION_BYTES => {
                reader.add(
                    key(".text"),
                    format!(
                        "is {} bytes long; the limit is {MAX_CRITERION_BYTES}",
                        text.len()
                    ),
                );
                None
            }
            Some(Value::String(text)) => Some(text.trim().to_owned()),
            Some(_) => {
                reader.add(key(".text"), "must be a string");
                None
            }
            None => {
                reader.add(key(".text"), "is required");
                None
            }
        };
        let present = |name: &str| object.get(name).filter(|value| !value.is_null());
        let check = match (present("gate"), present("file")) {
            (Some(_), Some(_)) => {
                reader.add(
                    key(""),
                    "names both a gate and a file; use one criterion for each",
                );
                None
            }
            (None, None) => {
                reader.add(
                    key(""),
                    "says how to check nothing; add \"gate\" (the name of a gate that must \
                     pass) or \"file\" (a path that must exist)",
                );
                None
            }
            (Some(Value::String(gate)), None) => {
                if gates.contains(&gate.as_str()) {
                    Some(Check::Gate(gate.clone()))
                } else if is_valid_gate_name(gate) {
                    reader.add(
                        key(".gate"),
                        format!(
                            "there is no gate named {gate:?}; the gates are {}",
                            if gates.is_empty() {
                                "none".to_owned()
                            } else {
                                gates.join(", ")
                            }
                        ),
                    );
                    None
                } else {
                    reader.add(key(".gate"), "is not the name of a gate");
                    None
                }
            }
            (None, Some(Value::String(file))) => match relative_path_problem(file) {
                Some(problem) => {
                    reader.add(key(".file"), problem);
                    None
                }
                None => Some(Check::File(file.clone())),
            },
            (Some(_), None) => {
                reader.add(key(".gate"), "must be a string");
                None
            }
            (None, Some(_)) => {
                reader.add(key(".file"), "must be a string");
                None
            }
        };
        if let (Some(text), Some(check)) = (text, check) {
            checked.push(Criterion { text, check });
        }
    }
    checked
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const GATES: [&str; 2] = ["build", "test"];

    fn good() -> Value {
        json!({
            "item": "0012-advantage",
            "title": "Advantage and disadvantage for the dice roller",
            "kind": "feature",
            "rationale": "Players roll with advantage all the time.",
            "acceptance": [
                {"text": "the tests pass", "gate": "test"},
                {"text": "the roller has a module", "file": "src/dice.rs"}
            ],
            "scope": ["src/dice.rs", "tests/dice.rs"],
            "risk": "low"
        })
    }

    fn read(value: &Value) -> Result<Plan, Vec<Problem>> {
        Plan::from_json(value.to_string().as_bytes(), &GATES)
    }

    fn keys(value: &Value) -> Vec<String> {
        read(value)
            .expect_err("the plan should be refused")
            .into_iter()
            .map(|problem| problem.key)
            .collect()
    }

    fn with(change: impl FnOnce(&mut Value)) -> Value {
        let mut value = good();
        change(&mut value);
        value
    }

    #[test]
    fn a_complete_plan_is_read() {
        let plan = read(&good()).unwrap();
        assert_eq!(plan.item, "0012-advantage");
        assert_eq!(plan.kind, WorkKind::Feature);
        assert_eq!(plan.risk, Risk::Low);
        assert_eq!(
            plan.acceptance,
            [
                Criterion {
                    text: "the tests pass".into(),
                    check: Check::Gate("test".into())
                },
                Criterion {
                    text: "the roller has a module".into(),
                    check: Check::File("src/dice.rs".into())
                },
            ]
        );
        assert_eq!(plan.scope, ["src/dice.rs", "tests/dice.rs"]);
        assert_eq!(plan.required_gates(), ["test"]);
    }

    #[test]
    fn extra_fields_and_surrounding_space_do_no_harm() {
        let value = with(|value| {
            value["notes"] = json!("the planner's own");
            value["title"] = json!("  A title with air around it \u{20}");
            value["acceptance"][0]["priority"] = json!(1);
        });
        let plan = read(&value).unwrap();
        assert_eq!(plan.title, "A title with air around it");
    }

    #[test]
    fn everything_wrong_is_reported_at_once() {
        let value = json!({
            "item": "Not An Id",
            "title": "",
            "kind": "magic",
            "acceptance": [],
            "scope": "src",
            "risk": "none"
        });
        assert_eq!(
            keys(&value),
            [
                "item",
                "title",
                "kind",
                "rationale",
                "acceptance",
                "scope",
                "risk"
            ]
        );
    }

    #[test]
    fn what_is_not_a_json_object_is_refused_whole() {
        for text in ["", "not json", "[]", "\"plan\"", "{\"item\": "] {
            let problems = Plan::from_json(text.as_bytes(), &GATES).unwrap_err();
            assert_eq!(problems.len(), 1, "{text:?}");
            assert_eq!(problems[0].key, "plan.json");
        }
        let huge = format!("{{\"item\": \"{}\"}}", "x".repeat(MAX_PLAN_BYTES));
        let problems = Plan::from_json(huge.as_bytes(), &GATES).unwrap_err();
        assert!(problems[0].message.contains("limit"), "{problems:?}");
        assert!(Plan::from_json(&[0xff, 0xfe], &GATES).is_err());
    }

    #[test]
    fn a_criterion_must_be_checkable() {
        let cases: [(Value, &str); 9] = [
            (json!({"text": "it works"}), "acceptance[0]"),
            (
                json!({"text": "x", "gate": "test", "file": "a"}),
                "acceptance[0]",
            ),
            (json!({"text": "x", "gate": "lint"}), "acceptance[0].gate"),
            (
                json!({"text": "x", "gate": "Not A Gate"}),
                "acceptance[0].gate",
            ),
            (json!({"text": "x", "gate": 3}), "acceptance[0].gate"),
            (
                json!({"text": "x", "file": "/etc/passwd"}),
                "acceptance[0].file",
            ),
            (
                json!({"text": "x", "file": "../outside"}),
                "acceptance[0].file",
            ),
            (json!({"gate": "test"}), "acceptance[0].text"),
            (json!("the tests pass"), "acceptance[0]"),
        ];
        for (criterion, key) in cases {
            let value = with(|value| value["acceptance"] = json!([criterion]));
            assert_eq!(keys(&value), [key], "{criterion}");
        }
        // The message names the gates there are.
        let value = with(|value| value["acceptance"] = json!([{"text": "x", "gate": "lint"}]));
        let problems = read(&value).unwrap_err();
        assert!(problems[0].message.contains("build, test"), "{problems:?}");
        // A null stands for "not given".
        let value = with(|value| {
            value["acceptance"] = json!([{"text": "x", "gate": "test", "file": null}])
        });
        assert!(read(&value).is_ok());
    }

    #[test]
    fn a_plan_without_gates_to_name_can_still_point_at_files() {
        let value = with(|value| value["acceptance"] = json!([{"text": "x", "file": "a.txt"}]));
        assert!(Plan::from_json(value.to_string().as_bytes(), &[]).is_ok());
        let value = with(|value| value["acceptance"] = json!([{"text": "x", "gate": "test"}]));
        let problems = Plan::from_json(value.to_string().as_bytes(), &[]).unwrap_err();
        assert!(problems[0].message.contains("none"), "{problems:?}");
    }

    #[test]
    fn limits_hold() {
        let long_title = with(|value| value["title"] = json!("t".repeat(MAX_TITLE_CHARS + 1)));
        assert_eq!(keys(&long_title), ["title"]);
        let exact = with(|value| value["title"] = json!("가".repeat(MAX_TITLE_CHARS)));
        assert!(
            read(&exact).is_ok(),
            "the limit counts characters, not bytes"
        );
        let two_lines = with(|value| value["title"] = json!("one\ntwo"));
        assert_eq!(keys(&two_lines), ["title"]);

        let long_rationale =
            with(|value| value["rationale"] = json!("r".repeat(MAX_RATIONALE_BYTES + 1)));
        assert_eq!(keys(&long_rationale), ["rationale"]);
        let blank = with(|value| value["rationale"] = json!("  \n "));
        assert_eq!(keys(&blank), ["rationale"]);

        let many: Vec<Value> = (0..=MAX_CRITERIA)
            .map(|_| json!({"text": "x", "gate": "test"}))
            .collect();
        let too_many = with(|value| value["acceptance"] = json!(many));
        assert_eq!(keys(&too_many), ["acceptance"]);

        let empty_scope = with(|value| value["scope"] = json!([]));
        assert_eq!(keys(&empty_scope), ["scope"]);
        let wide: Vec<String> = (0..=MAX_SCOPE_PATHS).map(|n| format!("f{n}")).collect();
        let wide_scope = with(|value| value["scope"] = json!(wide));
        assert_eq!(keys(&wide_scope), ["scope"]);
        let bad_scope = with(|value| value["scope"] = json!(["ok", "/abs", 7, "a/../../b"]));
        assert_eq!(keys(&bad_scope), ["scope[1]", "scope[2]", "scope[3]"]);
    }

    #[test]
    fn item_identifiers_are_file_name_safe() {
        for id in [
            "0012",
            "a",
            "0012-dice-roller",
            "x9",
            &"a".repeat(MAX_ITEM_ID_LEN),
        ] {
            assert!(is_valid_item_id(id), "{id}");
        }
        for id in [
            "",
            "-a",
            "A1",
            "a_b",
            "a b",
            "a/b",
            "a.md",
            "한글",
            &"a".repeat(MAX_ITEM_ID_LEN + 1),
        ] {
            assert!(!is_valid_item_id(id), "{id}");
        }
    }

    #[test]
    fn kinds_round_trip_through_their_words() {
        for kind in WorkKind::ALL {
            assert_eq!(WorkKind::parse(kind.as_str()), Some(kind));
            assert_eq!(
                serde_json::to_value(kind).unwrap(),
                Value::String(kind.as_str().to_owned())
            );
        }
        assert_eq!(WorkKind::parse("Feature"), None);
        assert_eq!(
            [Risk::Low, Risk::Medium, Risk::High].map(Risk::as_str),
            ["low", "medium", "high"]
        );
    }
}
