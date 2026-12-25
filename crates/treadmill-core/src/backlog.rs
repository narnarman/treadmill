//! Backlog items: what the campaign could work on next.
//!
//! An item is one file in `.treadmill/backlog/`. Its head is a small TOML
//! table between two `+++` lines, which the engine reads and checks; the
//! rest is prose for people and agents.
//!
//! ```text
//! +++
//! id = "0012-advantage"
//! title = "Advantage and disadvantage for the dice roller"
//! kind = "feature"
//! status = "open"
//! priority = 2
//! source = "human"
//! +++
//!
//! ## What
//! ...
//! ```
//!
//! Agents change the backlog like everything else, through a change that is
//! merged. Two things the engine writes itself, into the same change: the
//! status of the item an iteration worked on ([`set_status`]), and where an
//! item that an agent added comes from ([`set_source`]).
//!
//! This is the format and its checks. Choosing the next item by priority
//! and source, finding new items when the backlog runs dry, and setting
//! aside items that keep failing build on it in later milestones.

use serde::{Deserialize, Serialize};

use crate::config::Problem;
use crate::plan::{WorkKind, is_valid_item_id, title_problem};

/// The line that opens and closes the head of an item file.
pub const FENCE: &str = "+++";

/// Largest accepted item file, in bytes.
pub const MAX_ITEM_BYTES: usize = 256 * 1024;

/// The priority of an item that does not state one.
pub const DEFAULT_PRIORITY: u32 = 3;

/// Where an item stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ItemStatus {
    /// Nobody has worked on it.
    Open,
    /// Work on it was started and is not merged.
    InProgress,
    /// Its work is merged.
    Done,
    /// It waits for something outside the campaign.
    Blocked,
    /// It failed too often; a person has to release it.
    Quarantined,
    /// It will not be done.
    Dropped,
}

impl ItemStatus {
    /// Every status, in the order of the documentation.
    pub const ALL: [Self; 6] = [
        Self::Open,
        Self::InProgress,
        Self::Done,
        Self::Blocked,
        Self::Quarantined,
        Self::Dropped,
    ];

    /// The word used in files.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::InProgress => "in_progress",
            Self::Done => "done",
            Self::Blocked => "blocked",
            Self::Quarantined => "quarantined",
            Self::Dropped => "dropped",
        }
    }

    /// Whether an iteration may take the item up.
    #[must_use]
    pub const fn is_selectable(self) -> bool {
        matches!(self, Self::Open | Self::InProgress)
    }
}

/// Who put an item on the backlog.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ItemSource {
    /// A person.
    Human,
    /// An experiment found a defect.
    Experiment,
    /// The planner came up with it.
    Ideation,
    /// Something that worked stopped working.
    Regression,
}

impl ItemSource {
    /// The word used in files.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Human => "human",
            Self::Experiment => "experiment",
            Self::Ideation => "ideation",
            Self::Regression => "regression",
        }
    }
}

/// The checked head of an item file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct BacklogItem {
    /// The identifier. The file is named after it.
    pub id: String,
    /// One line that says what the item is.
    pub title: String,
    /// The kind of work.
    pub kind: WorkKind,
    /// Where it stands.
    pub status: ItemStatus,
    /// 1 is the most urgent, 9 the least.
    pub priority: u32,
    /// Who put it on the backlog.
    pub source: ItemSource,
    /// How many iterations worked on it without a merge.
    pub attempts: u32,
    /// The iteration that created it; 0 when a person did.
    pub created_iter: u64,
}

/// Why an item's status could not be rewritten.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum BacklogError {
    /// The file cannot be read as an item in the first place.
    #[error("the item cannot be read: {}", list(.0))]
    Invalid(Vec<Problem>),
    /// The head has no line of the form `status = "..."` that could be
    /// replaced without touching anything else.
    #[error("the head has no line of its own that sets this, so it cannot be changed safely")]
    NoStatusLine,
}

fn list(problems: &[Problem]) -> String {
    problems
        .iter()
        .map(Problem::to_string)
        .collect::<Vec<_>>()
        .join("; ")
}

#[derive(Deserialize)]
struct RawItem {
    id: Option<String>,
    title: Option<String>,
    kind: Option<String>,
    status: Option<String>,
    priority: Option<i64>,
    source: Option<String>,
    attempts: Option<i64>,
    created_iter: Option<i64>,
}

/// The head and the body of an item file, and the byte range of the head
/// within the text.
struct Split<'a> {
    head: &'a str,
    head_start: usize,
    body: &'a str,
}

fn split(text: &str) -> Result<Split<'_>, &'static str> {
    let mut offset = 0;
    let mut lines = text.split_inclusive('\n');
    let first = lines.next().unwrap_or("");
    if first.trim_end_matches(['\n', '\r']) != FENCE {
        return Err("the first line must be +++, which opens the head");
    }
    offset += first.len();
    let head_start = offset;
    for line in lines {
        if line.trim_end_matches(['\n', '\r']) == FENCE {
            return Ok(Split {
                head: &text[head_start..offset],
                head_start,
                body: &text[offset + line.len()..],
            });
        }
        offset += line.len();
    }
    Err("the head is not closed: a second +++ line is missing")
}

/// Whether a file of this name is the file of the item `id`: `<id>.md`, or
/// `<id>-<anything>.md` for a name that says more.
#[must_use]
pub fn is_item_file(file_name: &str, id: &str) -> bool {
    let Some(stem) = file_name.strip_suffix(".md") else {
        return false;
    };
    match stem.strip_prefix(id) {
        Some("") => true,
        Some(rest) => rest.starts_with('-') && rest.len() > 1,
        None => false,
    }
}

impl BacklogItem {
    /// Reads and checks an item file. Returns the item and the prose that
    /// follows its head.
    ///
    /// Keys the engine does not know are ignored.
    ///
    /// # Errors
    ///
    /// Returns everything that is wrong with the head.
    pub fn parse(text: &str) -> Result<(Self, &str), Vec<Problem>> {
        let whole = |message: String| {
            vec![Problem {
                key: "item".to_owned(),
                message,
            }]
        };
        if text.len() > MAX_ITEM_BYTES {
            return Err(whole(format!(
                "is {} bytes long; the limit is {MAX_ITEM_BYTES}",
                text.len()
            )));
        }
        let parts = split(text).map_err(|message| whole(message.to_owned()))?;
        let raw: RawItem = toml::from_str(parts.head)
            .map_err(|error| whole(format!("the head is not valid TOML: {error}")))?;

        let mut problems = Vec::new();
        let mut add = |key: &str, message: String| {
            problems.push(Problem {
                key: key.to_owned(),
                message,
            });
        };

        let id = raw.id.unwrap_or_else(|| {
            add("id", "is required".to_owned());
            String::new()
        });
        if !id.is_empty() && !is_valid_item_id(&id) {
            add(
                "id",
                format!(
                    "{id:?} is not an item identifier; use lowercase letters, digits and \
                     hyphens, starting with a letter or digit"
                ),
            );
        }

        let title = raw.title.map(|title| title.trim().to_owned());
        match &title {
            None => add("title", "is required".to_owned()),
            Some(title) => {
                if let Some(problem) = title_problem(title) {
                    add("title", problem);
                }
            }
        }

        let kind = match raw.kind.as_deref() {
            None => {
                add("kind", "is required".to_owned());
                None
            }
            Some(text) => {
                let kind = WorkKind::parse(text);
                if kind.is_none() {
                    add(
                        "kind",
                        format!(
                            "{text:?} is not a kind; use one of {}",
                            WorkKind::expected()
                        ),
                    );
                }
                kind
            }
        };

        let status = match raw.status.as_deref() {
            None => {
                add("status", "is required".to_owned());
                None
            }
            Some(text) => {
                let status = ItemStatus::ALL
                    .into_iter()
                    .find(|status| status.as_str() == text);
                if status.is_none() {
                    add(
                        "status",
                        format!(
                            "{text:?} is not a status; use one of {}",
                            ItemStatus::ALL.map(ItemStatus::as_str).join(", ")
                        ),
                    );
                }
                status
            }
        };

        let priority = match raw.priority {
            None => DEFAULT_PRIORITY,
            Some(priority @ 1..=9) => u32::try_from(priority).unwrap_or(DEFAULT_PRIORITY),
            Some(other) => {
                add(
                    "priority",
                    format!("{other} is not a priority; use 1 (most urgent) to 9"),
                );
                DEFAULT_PRIORITY
            }
        };

        let source = match raw.source.as_deref() {
            None => ItemSource::Human,
            Some(text) => [
                ItemSource::Human,
                ItemSource::Experiment,
                ItemSource::Ideation,
                ItemSource::Regression,
            ]
            .into_iter()
            .find(|source| source.as_str() == text)
            .unwrap_or_else(|| {
                add(
                    "source",
                    format!(
                        "{text:?} is not a source; use human, experiment, ideation or regression"
                    ),
                );
                ItemSource::Human
            }),
        };

        let attempts = match raw.attempts {
            None => 0,
            Some(count) => u32::try_from(count).unwrap_or_else(|_| {
                add("attempts", "must be a count, 0 or more".to_owned());
                0
            }),
        };
        let created_iter = match raw.created_iter {
            None => 0,
            Some(iter) => u64::try_from(iter).unwrap_or_else(|_| {
                add(
                    "created_iter",
                    "must be an iteration number, 0 or more".to_owned(),
                );
                0
            }),
        };

        match (title, kind, status) {
            (Some(title), Some(kind), Some(status)) if problems.is_empty() => Ok((
                Self {
                    id,
                    title,
                    kind,
                    status,
                    priority,
                    source,
                    attempts,
                    created_iter,
                },
                parts.body,
            )),
            _ => Err(problems),
        }
    }
}

/// Returns the item file `text` with its status changed to `status` and
/// nothing else touched.
///
/// The head is edited as text, one line of it, so that comments, the order
/// of keys and the prose stay as their author left them. The result is read
/// again and compared: if anything but the status differs, or the status is
/// not the new one, the edit is refused.
///
/// # Errors
///
/// Returns [`BacklogError::Invalid`] when the file is not a valid item and
/// [`BacklogError::NoStatusLine`] when the status cannot be replaced by
/// editing one line.
pub fn set_status(text: &str, status: ItemStatus) -> Result<String, BacklogError> {
    let (before, _) = BacklogItem::parse(text).map_err(BacklogError::Invalid)?;
    if before.status == status {
        return Ok(text.to_owned());
    }
    let expected = BacklogItem { status, ..before };
    set_line(text, "status", status.as_str(), &expected)
}

/// The text of an item file with its source changed and nothing else. An
/// item that does not state one gets the line at the start of its head.
///
/// Where an item comes from decides what is done first, so an unusual
/// spelling must not keep it from being set. When no edit of one line does
/// it (the key may stand in quotes, for one), the head is written anew from
/// what was read of it. Its comments and unknown keys are lost then.
///
/// # Errors
///
/// Returns [`BacklogError::Invalid`] when the file is not a valid item.
pub fn set_source(text: &str, source: ItemSource) -> Result<String, BacklogError> {
    let (before, _) = BacklogItem::parse(text).map_err(BacklogError::Invalid)?;
    if before.source == source {
        return Ok(text.to_owned());
    }
    let expected = BacklogItem { source, ..before };
    match set_line(text, "source", source.as_str(), &expected) {
        Err(BacklogError::NoStatusLine) => {}
        done => return done,
    }
    let parts = split(text).map_err(|_| BacklogError::NoStatusLine)?;
    // At the start, before any table the head may have.
    let at = parts.head_start;
    let ending = if text[..at].ends_with("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let edited = format!(
        "{}source = \"{}\"{ending}{}",
        &text[..at],
        source.as_str(),
        &text[at..]
    );
    if matches!(BacklogItem::parse(&edited), Ok((after, _)) if after == expected) {
        return Ok(edited);
    }
    let edited = format!(
        "{}{}{}",
        &text[..at],
        plain_head(&expected).replace('\n', ending),
        &text[at + parts.head.len()..]
    );
    match BacklogItem::parse(&edited) {
        Ok((after, _)) if after == expected => Ok(edited),
        _ => Err(BacklogError::NoStatusLine),
    }
}

/// The head of an item with every key in its plainest form.
fn plain_head(item: &BacklogItem) -> String {
    // A JSON string is a TOML string: the escapes it uses mean the same.
    let title = serde_json::Value::from(item.title.as_str());
    format!(
        "id = \"{}\"\ntitle = {title}\nkind = \"{}\"\nstatus = \"{}\"\npriority = {}\n\
         source = \"{}\"\nattempts = {}\ncreated_iter = {}\n",
        item.id,
        item.kind.as_str(),
        item.status.as_str(),
        item.priority,
        item.source.as_str(),
        item.attempts,
        item.created_iter
    )
}

/// `text` with the one line of its head that sets `key` set to `value`,
/// when that makes the item `expected`.
fn set_line(
    text: &str,
    key: &str,
    value: &str,
    expected: &BacklogItem,
) -> Result<String, BacklogError> {
    let parts = split(text).map_err(|_| BacklogError::NoStatusLine)?;

    let mut offset = parts.head_start;
    let mut target = None;
    for line in parts.head.split_inclusive('\n') {
        let is_status = line
            .trim_start()
            .strip_prefix(key)
            .is_some_and(|rest| rest.trim_start().starts_with('='));
        if is_status {
            if target.is_some() {
                // Two candidates: which one counts is TOML's business.
                return Err(BacklogError::NoStatusLine);
            }
            target = Some((offset, line));
        }
        offset += line.len();
    }
    let (start, line) = target.ok_or(BacklogError::NoStatusLine)?;

    let ending = if line.ends_with("\r\n") {
        "\r\n"
    } else if line.ends_with('\n') {
        "\n"
    } else {
        ""
    };
    let indent = &line[..line.len() - line.trim_start().len()];
    let mut edited = String::with_capacity(text.len() + 16);
    edited.push_str(&text[..start]);
    edited.push_str(indent);
    edited.push_str(key);
    edited.push_str(" = \"");
    edited.push_str(value);
    edited.push('"');
    edited.push_str(ending);
    edited.push_str(&text[start + line.len()..]);

    match BacklogItem::parse(&edited) {
        Ok((after, _)) if after == *expected => Ok(edited),
        _ => Err(BacklogError::NoStatusLine),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ITEM: &str = "+++\n\
        id = \"0012-advantage\"\n\
        title = \"Advantage and disadvantage for the dice roller\"\n\
        kind = \"feature\"\n\
        status = \"open\"          # set by the engine\n\
        priority = 2\n\
        source = \"ideation\"\n\
        attempts = 1\n\
        created_iter = 5\n\
        +++\n\
        \n\
        ## What\n\
        Roll twice, keep one.\n";

    fn keys(text: &str) -> Vec<String> {
        BacklogItem::parse(text)
            .expect_err("the item should be refused")
            .into_iter()
            .map(|problem| problem.key)
            .collect()
    }

    #[test]
    fn a_complete_item_is_read_with_its_prose() {
        let (item, body) = BacklogItem::parse(ITEM).unwrap();
        assert_eq!(
            item,
            BacklogItem {
                id: "0012-advantage".into(),
                title: "Advantage and disadvantage for the dice roller".into(),
                kind: WorkKind::Feature,
                status: ItemStatus::Open,
                priority: 2,
                source: ItemSource::Ideation,
                attempts: 1,
                created_iter: 5,
            }
        );
        assert_eq!(body, "\n## What\nRoll twice, keep one.\n");
    }

    #[test]
    fn the_short_form_gets_defaults_and_unknown_keys_are_ignored() {
        let text = "+++\nid = \"a\"\ntitle = \"T\"\nkind = \"bug\"\nstatus = \"in_progress\"\n\
                    labels = [\"x\"]\n+++\n";
        let (item, body) = BacklogItem::parse(text).unwrap();
        assert_eq!(item.priority, DEFAULT_PRIORITY);
        assert_eq!(item.source, ItemSource::Human);
        assert_eq!((item.attempts, item.created_iter), (0, 0));
        assert_eq!(body, "");
        // Windows line endings and a missing final newline are fine.
        let crlf =
            "+++\r\nid = \"a\"\r\ntitle = \"T\"\r\nkind = \"bug\"\r\nstatus = \"open\"\r\n+++";
        assert!(BacklogItem::parse(crlf).is_ok());
    }

    #[test]
    fn everything_wrong_with_the_head_is_reported() {
        let text = "+++\nid = \"Bad Id\"\nkind = \"magic\"\nstatus = \"later\"\npriority = 0\n\
                    source = \"dream\"\nattempts = -1\ncreated_iter = -2\n+++\n";
        assert_eq!(
            keys(text),
            [
                "id",
                "title",
                "kind",
                "status",
                "priority",
                "source",
                "attempts",
                "created_iter"
            ]
        );
        assert_eq!(keys("+++\n+++\n"), ["id", "title", "kind", "status"]);
    }

    #[test]
    fn what_is_not_an_item_file_is_refused_whole() {
        for text in [
            "",
            "# Just prose\n",
            "---\nid = \"a\"\n---\n",
            "+++\nid = \"a\"\n",
            " +++\nid = \"a\"\n+++\n",
            "+++\nid = \n+++\n",
            "+++\npriority = \"high\"\n+++\n",
        ] {
            assert_eq!(keys(text), ["item"], "{text:?}");
        }
        let huge = format!("{ITEM}{}", "x".repeat(MAX_ITEM_BYTES));
        assert_eq!(keys(&huge), ["item"]);
    }

    #[test]
    fn only_open_and_started_items_can_be_taken_up() {
        let selectable: Vec<&str> = ItemStatus::ALL
            .into_iter()
            .filter(|status| status.is_selectable())
            .map(ItemStatus::as_str)
            .collect();
        assert_eq!(selectable, ["open", "in_progress"]);
    }

    #[test]
    fn item_files_are_named_after_their_identifier() {
        assert!(is_item_file("0012.md", "0012"));
        assert!(is_item_file("0012-dice-roller.md", "0012"));
        assert!(!is_item_file("00123.md", "0012"));
        assert!(!is_item_file("0012-.md", "0012"));
        assert!(!is_item_file("0012.txt", "0012"));
        assert!(!is_item_file("x-0012.md", "0012"));
        assert!(!is_item_file("0012", "0012"));
    }

    #[test]
    fn the_status_is_changed_and_nothing_else() {
        let edited = set_status(ITEM, ItemStatus::Done).unwrap();
        let (item, body) = BacklogItem::parse(&edited).unwrap();
        assert_eq!(item.status, ItemStatus::Done);
        assert_eq!(body, "\n## What\nRoll twice, keep one.\n");
        // Exactly one line differs, and it is the status line.
        let changed: Vec<(&str, &str)> = ITEM
            .lines()
            .zip(edited.lines())
            .filter(|(old, new)| old != new)
            .collect();
        assert_eq!(
            changed,
            [(
                "status = \"open\"          # set by the engine",
                "status = \"done\""
            )]
        );
        assert_eq!(ITEM.lines().count(), edited.lines().count());
        // Setting what is already set changes nothing at all.
        assert_eq!(set_status(&edited, ItemStatus::Done).unwrap(), edited);
        // Every status can be written and read back.
        for status in ItemStatus::ALL {
            let text = set_status(ITEM, status).unwrap();
            assert_eq!(BacklogItem::parse(&text).unwrap().0.status, status);
        }
    }

    #[test]
    fn the_source_is_set_and_nothing_else() {
        let edited = set_source(ITEM, ItemSource::Human).unwrap();
        assert_eq!(
            edited,
            ITEM.replace("source = \"ideation\"", "source = \"human\"")
        );
        assert_eq!(set_source(&edited, ItemSource::Human).unwrap(), edited);

        // One that does not say gets a line, with the endings it uses, and
        // outside of any table somebody put into the head.
        let short = "+++\r\nid = \"a\"\r\ntitle = \"A\"\r\nkind = \"bug\"\r\nstatus = \
                     \"open\"\r\n[notes]\r\nx = 1\r\n+++\r\nBody\r\n";
        let edited = set_source(short, ItemSource::Ideation).unwrap();
        assert_eq!(
            edited,
            short.replacen("+++\r\n", "+++\r\nsource = \"ideation\"\r\n", 1)
        );
        // Without a line it is a person's already.
        assert_eq!(set_source(short, ItemSource::Human).unwrap(), short);
        assert!(set_source("no item", ItemSource::Human).is_err());
    }

    #[test]
    fn no_spelling_of_the_source_keeps_it_from_being_set() {
        for ending in ["\n", "\r\n"] {
            for line in [
                "\"source\" = \"human\"",
                "'source' = 'human'",
                "\"\\u0073ource\" = \"human\"",
                "source = \"\"\"\nhuman\"\"\"",
                "\"source\" = \"human\"\nsource_of = \"x\"",
            ] {
                let text = format!(
                    "+++\nid = \"a\"\n{line}\ntitle = 'Say \"\\hi\"'\nkind = \"bug\"\nstatus = \
                     \"open\"\n+++\nBody\n"
                )
                .replace('\n', ending);
                let (before, body) = BacklogItem::parse(&text).unwrap();
                assert_eq!(before.source, ItemSource::Human, "{text}");
                let edited = set_source(&text, ItemSource::Ideation).unwrap();
                let (after, same) = BacklogItem::parse(&edited).unwrap();
                assert_eq!(
                    after,
                    BacklogItem {
                        source: ItemSource::Ideation,
                        ..before
                    }
                );
                assert_eq!(body, same);
            }
        }
    }

    #[test]
    fn line_endings_and_indentation_survive_the_edit() {
        let crlf = "+++\r\nid = \"a\"\r\ntitle = \"T\"\r\nkind = \"bug\"\r\n  status = \"open\"\r\n+++\r\nbody\r\n";
        let edited = set_status(crlf, ItemStatus::Blocked).unwrap();
        assert_eq!(
            edited,
            "+++\r\nid = \"a\"\r\ntitle = \"T\"\r\nkind = \"bug\"\r\n  status = \"blocked\"\r\n+++\r\nbody\r\n"
        );
        let unterminated = "+++\nid = \"a\"\ntitle = \"T\"\nkind = \"bug\"\nstatus = \"open\"\n+++";
        assert!(
            set_status(unterminated, ItemStatus::Done)
                .unwrap()
                .ends_with("+++")
        );
    }

    #[test]
    fn an_edit_that_would_touch_more_is_refused() {
        // The status is set inside an inline table of another name: there is
        // no line of its own to replace.
        let dotted = "+++\nid = \"a\"\ntitle = \"T\"\nkind = \"bug\"\n\"status\" = \"open\"\n+++\n";
        assert_eq!(
            set_status(dotted, ItemStatus::Done),
            Err(BacklogError::NoStatusLine)
        );
        // A line inside a multi-line string looks like the status line; the
        // edit would rewrite the title, and the comparison catches it.
        let decoy = "+++\nid = \"a\"\ntitle = \"\"\"T\nstatus = \"x\" \"\"\"\nkind = \"bug\"\n\
                     status = \"open\"\n+++\n";
        let result = set_status(decoy, ItemStatus::Done);
        assert!(
            matches!(
                result,
                Err(BacklogError::NoStatusLine | BacklogError::Invalid(_))
            ),
            "{result:?}"
        );
        // What is not an item stays untouched.
        assert!(matches!(
            set_status("# prose\n", ItemStatus::Done),
            Err(BacklogError::Invalid(_))
        ));
    }

    #[test]
    fn the_body_may_contain_fences_of_its_own() {
        let text = format!("{ITEM}\n+++\nstatus = \"dropped\"\n+++\n");
        let (item, body) = BacklogItem::parse(&text).unwrap();
        assert_eq!(item.status, ItemStatus::Open);
        assert!(body.contains("status = \"dropped\""));
        let edited = set_status(&text, ItemStatus::Done).unwrap();
        assert!(
            edited.contains("status = \"dropped\""),
            "the body is left alone"
        );
        assert_eq!(
            BacklogItem::parse(&edited).unwrap().0.status,
            ItemStatus::Done
        );
    }
}
