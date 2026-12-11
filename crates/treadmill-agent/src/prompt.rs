//! Prompts from templates.
//!
//! A template is text with placeholders: `{{mission}}`. Rendering puts a
//! value in the place of each. That is all there is to it, on purpose:
//!
//! * **Values are data.** The text of a value is copied in and never looked
//!   at again. A mission file or a test log that happens to contain
//!   `{{something}}` stays what it is; it cannot pull another value into
//!   the prompt.
//! * **A template is checked, not trusted.** A placeholder that is not
//!   closed, has a name that cannot be one, or asks for a value nobody
//!   gave is an error that says where. A person who edits a template finds
//!   the typo before an agent is paid to read it.
//! * **Every prompt can be traced.** A template has a fingerprint, and so
//!   has each rendered prompt. Recorded next to an outcome, they say which
//!   instructions led to it.
//!
//! No conditions, no loops. What varies from call to call is decided by the
//! code that makes the values: a section that does not apply is an empty
//! value, and the blank lines it leaves behind are closed up.

use std::collections::{BTreeMap, BTreeSet};

use treadmill_core::Fingerprint;

/// The placeholder that stands for two opening braces: a template writes
/// `{{open_braces}}` where the prompt should say `{{`.
pub const OPEN_BRACES: &str = "open_braces";

const OPEN: &str = "{{";
const CLOSE: &str = "}}";
const MAX_PLACEHOLDER_NAME_LEN: usize = 64;

/// A template or the values for it cannot be used.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum RenderError {
    /// A `{{` has no `}}` after it on the same line.
    #[error(
        "the template {template}, line {line}: {{{{ is not closed by }}}} on the same line; \
         write {{{{open_braces}}}} for two braces that are meant as text"
    )]
    Unclosed {
        /// The template's name.
        template: String,
        /// The line of the `{{`, from 1.
        line: usize,
    },
    /// What stands between `{{` and `}}` cannot be a placeholder name.
    #[error(
        "the template {template}, line {line}: {name:?} is not a placeholder name; a name is \
         made of lowercase letters, digits and underscores and starts with a letter"
    )]
    BadName {
        /// The template's name.
        template: String,
        /// The line of the placeholder, from 1.
        line: usize,
        /// What was found.
        name: String,
    },
    /// The template has a placeholder for which there is no value.
    #[error(
        "the template {template}, line {line}: there is no value named {name}; the values \
         are {}",
        known.join(", ")
    )]
    Unknown {
        /// The template's name.
        template: String,
        /// The line of the placeholder, from 1.
        line: usize,
        /// The placeholder.
        name: String,
        /// The names that have a value.
        known: Vec<String>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Part {
    Text(String),
    Value { name: String, line: usize },
}

/// A parsed template.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Template {
    name: String,
    parts: Vec<Part>,
    fingerprint: Fingerprint,
}

/// A prompt ready to be given to an agent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rendered {
    /// The prompt. It ends with exactly one line break.
    pub text: String,
    /// The fingerprint of `text`.
    pub fingerprint: Fingerprint,
    /// The fingerprint of the template it was made from.
    pub template: Fingerprint,
}

fn is_placeholder_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    name.len() <= MAX_PLACEHOLDER_NAME_LEN
        && bytes.next().is_some_and(|byte| byte.is_ascii_lowercase())
        && bytes.all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
}

impl Template {
    /// Parses `text`. `name` says which template this is in error messages.
    ///
    /// A placeholder is `{{name}}`; spaces around the name are allowed.
    /// Every `{{` starts one, so two opening braces that are meant as text
    /// are written `{{open_braces}}`. A `}}` without a `{{` before it is
    /// plain text.
    ///
    /// # Errors
    ///
    /// Returns [`RenderError::Unclosed`] or [`RenderError::BadName`] for
    /// the first placeholder that is not well formed.
    pub fn parse(name: &str, text: &str) -> Result<Self, RenderError> {
        let mut parts = Vec::new();
        let mut rest = text;
        let mut line = 1;
        while let Some(start) = rest.find(OPEN) {
            let (before, opened) = rest.split_at(start);
            line += before.matches('\n').count();
            if !before.is_empty() {
                parts.push(Part::Text(before.to_owned()));
            }
            let inside = &opened[OPEN.len()..];
            let end = inside
                .find(CLOSE)
                .filter(|end| !inside[..*end].contains('\n'))
                .ok_or_else(|| RenderError::Unclosed {
                    template: name.to_owned(),
                    line,
                })?;
            let placeholder = inside[..end].trim_matches(' ');
            if !is_placeholder_name(placeholder) {
                return Err(RenderError::BadName {
                    template: name.to_owned(),
                    line,
                    name: placeholder.to_owned(),
                });
            }
            parts.push(Part::Value {
                name: placeholder.to_owned(),
                line,
            });
            rest = &inside[end + CLOSE.len()..];
        }
        if !rest.is_empty() {
            parts.push(Part::Text(rest.to_owned()));
        }
        Ok(Self {
            name: name.to_owned(),
            parts,
            fingerprint: Fingerprint::of(&[text]),
        })
    }

    /// The name given to [`parse`](Self::parse).
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The fingerprint of the template's text: its version.
    #[must_use]
    pub const fn fingerprint(&self) -> Fingerprint {
        self.fingerprint
    }

    /// The names of the values the template asks for, without
    /// [`OPEN_BRACES`].
    #[must_use]
    pub fn placeholders(&self) -> BTreeSet<&str> {
        self.parts
            .iter()
            .filter_map(|part| match part {
                Part::Value { name, .. } if name != OPEN_BRACES => Some(name.as_str()),
                _ => None,
            })
            .collect()
    }

    /// Puts `values` in the places the template names.
    ///
    /// A value the template does not use is ignored: a template may leave
    /// things out. The result is tidied a little: runs of empty lines
    /// become one empty line, and the prompt neither starts nor ends with
    /// one.
    ///
    /// # Errors
    ///
    /// Returns [`RenderError::Unknown`] for the first placeholder without a
    /// value.
    pub fn render(&self, values: &BTreeMap<&str, &str>) -> Result<Rendered, RenderError> {
        let mut text = String::new();
        for part in &self.parts {
            match part {
                Part::Text(literal) => text.push_str(literal),
                Part::Value { name, .. } if name == OPEN_BRACES => text.push_str(OPEN),
                Part::Value { name, line } => {
                    let value = values
                        .get(name.as_str())
                        .ok_or_else(|| RenderError::Unknown {
                            template: self.name.clone(),
                            line: *line,
                            name: name.clone(),
                            known: values.keys().map(|key| (*key).to_owned()).collect(),
                        })?;
                    text.push_str(value);
                }
            }
        }
        let text = tidy(&text);
        Ok(Rendered {
            fingerprint: Fingerprint::of(&[&text]),
            template: self.fingerprint,
            text,
        })
    }
}

/// Runs of empty lines become one, none at either end, one line break at
/// the end.
fn tidy(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 1);
    let mut breaks = 0;
    for character in text.trim_matches('\n').chars() {
        if character == '\n' {
            breaks += 1;
            if breaks > 2 {
                continue;
            }
        } else {
            breaks = 0;
        }
        out.push(character);
    }
    out.push('\n');
    out
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    fn values<'a>(pairs: &[(&'a str, &'a str)]) -> BTreeMap<&'a str, &'a str> {
        pairs.iter().copied().collect()
    }

    #[test]
    fn values_take_the_place_of_their_placeholders() {
        let template = Template::parse(
            "build",
            "# Task\n\n{{mission}}\n\nAttempt {{ attempt }} of {{max_attempts}}.\n",
        )
        .unwrap();
        assert_eq!(template.name(), "build");
        assert_eq!(
            template.placeholders().into_iter().collect::<Vec<_>>(),
            ["attempt", "max_attempts", "mission"]
        );
        let rendered = template
            .render(&values(&[
                ("mission", "Make a game engine."),
                ("attempt", "2"),
                ("max_attempts", "3"),
                ("unused", "ignored"),
            ]))
            .unwrap();
        assert_eq!(
            rendered.text,
            "# Task\n\nMake a game engine.\n\nAttempt 2 of 3.\n"
        );
    }

    #[test]
    fn a_value_is_never_read_as_template_text() {
        let template = Template::parse("t", "{{a}} and {{b}}").unwrap();
        let rendered = template
            .render(&values(&[("a", "{{b}} {{nothing}} {{"), ("b", "{{a}}")]))
            .unwrap();
        assert_eq!(rendered.text, "{{b}} {{nothing}} {{ and {{a}}\n");
    }

    #[test]
    fn braces_meant_as_text_have_a_spelling() {
        let template = Template::parse(
            "t",
            "Write {{open_braces}} name }} in workflows. A lone }} or { or } is text.",
        )
        .unwrap();
        assert!(template.placeholders().is_empty());
        assert_eq!(
            template.render(&BTreeMap::new()).unwrap().text,
            "Write {{ name }} in workflows. A lone }} or { or } is text.\n"
        );
        // A value cannot take the spelling over.
        let rendered = template
            .render(&values(&[("open_braces", "surprise")]))
            .unwrap();
        assert!(rendered.text.starts_with("Write {{ name"));
    }

    #[test]
    fn a_placeholder_that_is_not_well_formed_is_an_error_with_its_line() {
        assert_eq!(
            Template::parse("plan", "one\ntwo {{mission\nthree }}"),
            Err(RenderError::Unclosed {
                template: "plan".into(),
                line: 2,
            })
        );
        assert_eq!(
            Template::parse("plan", "{{a}}\n\n{{"),
            Err(RenderError::Unclosed {
                template: "plan".into(),
                line: 3,
            })
        );
        for (text, name) in [
            ("{{}}", ""),
            ("{{  }}", ""),
            ("{{Mission}}", "Mission"),
            ("{{1st}}", "1st"),
            ("{{a-b}}", "a-b"),
            ("{{a b}}", "a b"),
            ("{{\ta}}", "\ta"),
            ("{{{a}}}", "{a"),
            ("{{a.b}}", "a.b"),
        ] {
            assert_eq!(
                Template::parse("plan", &format!("x\n{text}")),
                Err(RenderError::BadName {
                    template: "plan".into(),
                    line: 2,
                    name: name.into(),
                }),
                "{text:?}"
            );
        }
        let long = "a".repeat(MAX_PLACEHOLDER_NAME_LEN + 1);
        assert!(Template::parse("plan", &format!("{{{{{long}}}}}")).is_err());
        assert!(Template::parse("plan", &format!("{{{{{}}}}}", &long[1..])).is_ok());

        let message = Template::parse("plan", "{{mission")
            .unwrap_err()
            .to_string();
        assert_eq!(
            message,
            "the template plan, line 1: {{ is not closed by }} on the same line; write \
             {{open_braces}} for two braces that are meant as text"
        );
    }

    #[test]
    fn a_placeholder_without_a_value_is_an_error_that_lists_the_values() {
        let template = Template::parse("feedback", "{{verdict}}\n{{lessons}} {{verdikt}}").unwrap();
        let error = template
            .render(&values(&[("verdict", "pass"), ("lessons", "none")]))
            .unwrap_err();
        assert_eq!(
            error,
            RenderError::Unknown {
                template: "feedback".into(),
                line: 2,
                name: "verdikt".into(),
                known: vec!["lessons".into(), "verdict".into()],
            }
        );
        assert_eq!(
            error.to_string(),
            "the template feedback, line 2: there is no value named verdikt; the values are \
             lessons, verdict"
        );
    }

    #[test]
    fn empty_values_leave_no_holes() {
        let template = Template::parse(
            "t",
            "\n\n# Rules\n\n{{rules}}\n\n{{previous}}\n\n{{extra}}\n\n# Task\n\n{{task}}\n\n\n",
        )
        .unwrap();
        let rendered = template
            .render(&values(&[
                ("rules", "Do not push."),
                ("previous", ""),
                ("extra", ""),
                ("task", "Fix it.\n\n\n\nThen stop."),
            ]))
            .unwrap();
        assert_eq!(
            rendered.text,
            "# Rules\n\nDo not push.\n\n# Task\n\nFix it.\n\nThen stop.\n"
        );
        // Nothing at all is still one line break, not an empty file.
        let nothing = Template::parse("t", "{{a}}").unwrap();
        assert_eq!(nothing.render(&values(&[("a", "")])).unwrap().text, "\n");
        let empty = Template::parse("t", "").unwrap();
        assert_eq!(empty.render(&BTreeMap::new()).unwrap().text, "\n");
        // Spaces and single line breaks are the template's business.
        let spaced = Template::parse("t", "  a  \n  b\t").unwrap();
        assert_eq!(
            spaced.render(&BTreeMap::new()).unwrap().text,
            "  a  \n  b\t\n"
        );
    }

    #[test]
    fn fingerprints_follow_the_text() {
        let one = Template::parse("a", "Do {{task}}.").unwrap();
        let same_text = Template::parse("b", "Do {{task}}.").unwrap();
        let other = Template::parse("a", "Do {{task}}!").unwrap();
        assert_eq!(one.fingerprint(), same_text.fingerprint());
        assert_ne!(one.fingerprint(), other.fingerprint());

        let first = one.render(&values(&[("task", "this")])).unwrap();
        let again = one.render(&values(&[("task", "this")])).unwrap();
        let second = one.render(&values(&[("task", "that")])).unwrap();
        assert_eq!(first, again);
        assert_eq!(first.template, one.fingerprint());
        assert_eq!(first.fingerprint, Fingerprint::of(&["Do this.\n"]));
        assert_ne!(first.fingerprint, second.fingerprint);
        assert_eq!(first.template, second.template);
    }

    proptest! {
        /// Whatever the values are, they appear in the prompt exactly as
        /// given and nothing in them is expanded.
        #[test]
        fn values_pass_through_untouched(
            a in "[^\n]{0,40}",
            b in "[^\n]{0,40}",
        ) {
            let template = Template::parse("t", "<{{a}}|{{b}}|{{a}}>").unwrap();
            let rendered = template
                .render(&values(&[("a", a.as_str()), ("b", b.as_str())]))
                .unwrap();
            prop_assert_eq!(rendered.text, format!("<{a}|{b}|{a}>\n"));
        }

        /// Any text either is a template or is refused with a line number
        /// inside the text. A template renders once all its values exist.
        #[test]
        fn any_text_is_a_template_or_a_located_error(text in "[a-c{} \n]{0,60}") {
            match Template::parse("t", &text) {
                Ok(template) => {
                    let names: Vec<String> =
                        template.placeholders().into_iter().map(str::to_owned).collect();
                    let given: BTreeMap<&str, &str> =
                        names.iter().map(|name| (name.as_str(), "v")).collect();
                    let rendered = template.render(&given).unwrap();
                    prop_assert!(rendered.text.ends_with('\n'));
                    prop_assert!(!rendered.text.contains("\n\n\n"));
                    prop_assert!(!rendered.text.starts_with("\n\n"));
                }
                Err(RenderError::Unclosed { line, .. } | RenderError::BadName { line, .. }) => {
                    prop_assert!((1..=text.matches('\n').count() + 1).contains(&line));
                }
                Err(other) => prop_assert!(false, "{other:?}"),
            }
        }
    }
}
