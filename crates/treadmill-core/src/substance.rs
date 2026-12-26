//! Whether a change does anything, and whether an item is new at all.
//!
//! Two ways to be busy without getting anywhere can be told from the
//! change itself: moving files around and shifting blank space where a
//! feature was asked for, and writing down as new what the backlog already
//! has. Both questions are answered from what can be known for sure. What
//! a line of code means takes a parser for every language there is, so a
//! change of nothing but comments counts as a change here.

use crate::backlog::{BacklogItem, ItemStatus};
use crate::plan::WorkKind;

/// What a change consists of that does nothing. Files the engine and the
/// agents keep about the iteration are not looked at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hollow {
    /// Nothing but those files was touched.
    Nothing,
    /// Only blank lines and spaces at the ends of lines differ.
    Blank,
    /// Files have other names, and at most blank space differs elsewhere.
    Moved,
}

impl Hollow {
    /// Whether work of `kind` can come down to this.
    ///
    /// Documents, refactoring and chores can. A defect can lie in the
    /// name of a file, in a blank line of a text the program prints, or in
    /// whether a script may be run, and so can one of a test; a new
    /// feature or a faster program does not come from any of these.
    #[must_use]
    pub const fn fits(self, kind: WorkKind) -> bool {
        match kind {
            WorkKind::Docs | WorkKind::Refactor | WorkKind::Chore => true,
            WorkKind::Bug | WorkKind::Test => !matches!(self, Self::Nothing),
            WorkKind::Feature | WorkKind::Perf => false,
        }
    }

    /// What the change comes down to, after "the change".
    #[must_use]
    pub const fn describe(self) -> &'static str {
        match self {
            Self::Nothing => {
                "touches nothing but the plan, the backlog and the notes of the iteration"
            }
            Self::Blank => "changes nothing but blank lines and spaces at the ends of lines",
            Self::Moved => "gives files another name and leaves what is in them as it was",
        }
    }
}

/// Whether two texts differ in nothing but blank lines and blank space at
/// the ends of lines. Blank space at the start of a line is not blank in
/// every language, and neither is blank space inside one.
#[must_use]
pub fn same_but_for_blanks(a: &[u8], b: &[u8]) -> bool {
    fn lines(text: &[u8]) -> impl Iterator<Item = &[u8]> {
        text.split(|byte| *byte == b'\n')
            .map(<[u8]>::trim_ascii_end)
            .filter(|line| !line.is_empty())
    }
    lines(a).eq(lines(b))
}

/// A title as far as two titles are compared: its letters and digits in
/// small letters, in words.
fn words(title: &str) -> String {
    title
        .split(|letter: char| !letter.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_lowercase)
        .collect::<Vec<_>>()
        .join(" ")
}

/// Whether two titles say the same, whatever their case and punctuation.
#[must_use]
pub fn same_title(a: &str, b: &str) -> bool {
    let a = words(a);
    !a.is_empty() && a == words(b)
}

/// What is wrong with taking up `new`, an item that `backlog` does not
/// have, when it says the same as one that is there under another name.
///
/// This is what keeps an item that was finished, dropped or set aside from
/// coming back as somebody else.
#[must_use]
pub fn refuse_duplicate(new: &BacklogItem, backlog: &[BacklogItem]) -> Option<String> {
    let known = backlog
        .iter()
        .find(|item| item.id != new.id && same_title(&item.title, &new.title))?;
    let advice = match known.status {
        ItemStatus::Done => {
            "That work was done. If something about it is wrong now, write an item whose title \
             says what is wrong"
        }
        ItemStatus::Dropped => "It was decided against. Plan something else",
        _ => "Work on that item when it may be planned, and plan something else until then",
    };
    Some(format!(
        "the new item {:?} has the title of the item {:?} on the base branch, which has the \
         status {:?}. {advice}",
        new.id,
        known.id,
        known.status.as_str()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backlog::ItemSource;

    fn item(id: &str, title: &str, status: ItemStatus) -> BacklogItem {
        BacklogItem {
            id: id.to_owned(),
            title: title.to_owned(),
            kind: WorkKind::Feature,
            status,
            priority: 100,
            source: ItemSource::Ideation,
            attempts: 0,
            created_iter: 0,
        }
    }

    #[test]
    fn only_blank_lines_and_line_ends_are_blank() {
        let text = b"fn a() {\n    b();\n}\n";
        for same in [
            &b"fn a() {\r\n    b();\r\n}\r\n"[..],
            b"\n\nfn a() {  \n\n    b();\t\n}",
        ] {
            assert!(same_but_for_blanks(text, same));
        }
        for other in [
            &b"fn a() {\nb();\n}\n"[..],
            b"fn a() {\n    b() ;\n}\n",
            b"fn a() {\n    b();\n",
            b"fn a() { b(); }",
            b"",
        ] {
            assert!(!same_but_for_blanks(text, other));
        }
        assert!(same_but_for_blanks(b"", b" \n\n"));
    }

    #[test]
    fn what_a_kind_of_work_can_come_down_to() {
        let all = [Hollow::Nothing, Hollow::Blank, Hollow::Moved];
        for hollow in all {
            for kind in WorkKind::ALL {
                let expected = match kind {
                    WorkKind::Docs | WorkKind::Refactor | WorkKind::Chore => true,
                    WorkKind::Bug | WorkKind::Test => hollow != Hollow::Nothing,
                    WorkKind::Feature | WorkKind::Perf => false,
                };
                assert_eq!(hollow.fits(kind), expected, "{hollow:?} {kind:?}");
            }
        }
    }

    #[test]
    fn titles_are_compared_by_their_words() {
        assert!(same_title("Add a pause menu.", "add  a Pause-menu"));
        assert!(same_title(
            "일시정지 메뉴를 더한다",
            "일시정지  메뉴를 더한다!"
        ));
        assert!(!same_title("Add a pause menu", "Add a start menu"));
        assert!(!same_title("Add a pause menu", "Add pause menu"));
        // Titles without a word in them say nothing, least of all the same.
        assert!(!same_title("...", "!!!"));
    }

    #[test]
    fn an_item_does_not_come_back_under_another_name() {
        let backlog = [
            item("a", "Add a pause menu", ItemStatus::Done),
            item("b", "Use another engine", ItemStatus::Dropped),
            item("c", "Read the settings file", ItemStatus::Open),
        ];
        let refused = |title: &str| {
            refuse_duplicate(&item("new", title, ItemStatus::Open), &backlog).unwrap_or_default()
        };
        assert!(refused("add a pause menu").contains("That work was done"));
        assert!(refused("Use another engine!").contains("decided against"));
        assert!(refused("Read the settings file").contains("\"c\""));
        assert_eq!(refused("The pause menu does not close"), "");
        // The same item is no duplicate of itself.
        let same = item("a", "Add a pause menu", ItemStatus::Open);
        assert_eq!(refuse_duplicate(&same, &backlog), None);
    }
}
