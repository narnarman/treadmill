//! The words the engine says to an agent in each phase.
//!
//! Three templates are built in, one per phase that calls an agent. A
//! campaign replaces one by putting a file of the same name under
//! `.treadmill/prompts/` in its repository. Like the configuration, a
//! template is read from the base branch and never from a working tree: an
//! agent cannot rewrite its own instructions within an iteration, only
//! through a change that is merged.

use std::collections::BTreeMap;

use treadmill_agent::{OPEN_BRACES, RenderError, Rendered, Template};
use treadmill_core::Phase;

use crate::names::PROMPTS_DIR;

/// Largest accepted template file, in bytes.
pub const MAX_TEMPLATE_BYTES: usize = 64 * 1024;

const PLAN: &str = include_str!("../prompts/plan.md");
const BUILD: &str = include_str!("../prompts/build.md");
const FEEDBACK: &str = include_str!("../prompts/feedback.md");

/// The values a template may use, in the order of [`Values`].
pub const PLACEHOLDERS: [&str; 20] = [
    "mission",
    "campaign",
    "iteration",
    "attempt",
    "iteration_dir",
    "plan_file",
    "plan_doc",
    "report_file",
    "backlog_dir",
    "gates",
    "merge_rules",
    "history",
    "candidates",
    "learnings",
    "learnings_file",
    "metrics",
    "plan",
    "build",
    "experiment",
    "problems",
];

/// What goes into a prompt. A value that does not apply to a phase is
/// empty.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Values {
    /// What the campaign works toward.
    pub mission: String,
    /// The campaign's name.
    pub campaign: String,
    /// The number of the iteration.
    pub iteration: String,
    /// The number of the agent call within the phase.
    pub attempt: String,
    /// The directory of the iteration's documents.
    pub iteration_dir: String,
    /// The path of `plan.json`.
    pub plan_file: String,
    /// The path of `plan.md`.
    pub plan_doc: String,
    /// The path of `report.md`.
    pub report_file: String,
    /// The directory of the backlog.
    pub backlog_dir: String,
    /// The gates: names, stages and commands.
    pub gates: String,
    /// What becomes of a change whose gates pass: what is merged, what is
    /// left for a person and what is closed.
    pub merge_rules: String,
    /// How recent iterations ended, one line each.
    pub history: String,
    /// Which backlog items the planner may choose, and which it may not.
    pub candidates: String,
    /// What earlier iterations learned about the repository.
    pub learnings: String,
    /// The file the lessons are kept in.
    pub learnings_file: String,
    /// What the campaign's metrics are on the commit the iteration starts
    /// from, as a section of its own. Empty in a campaign without metrics.
    pub metrics: String,
    /// The plan, once there is one.
    pub plan: String,
    /// What it took to build it: the calls of the builder and what was
    /// wrong after each.
    pub build: String,
    /// How the experiment came out.
    pub experiment: String,
    /// What was wrong with the previous attempt, as a section of its own.
    pub problems: String,
}

impl Values {
    fn map(&self) -> BTreeMap<&'static str, &str> {
        let values: [&str; 20] = [
            &self.mission,
            &self.campaign,
            &self.iteration,
            &self.attempt,
            &self.iteration_dir,
            &self.plan_file,
            &self.plan_doc,
            &self.report_file,
            &self.backlog_dir,
            &self.gates,
            &self.merge_rules,
            &self.history,
            &self.candidates,
            &self.learnings,
            &self.learnings_file,
            &self.metrics,
            &self.plan,
            &self.build,
            &self.experiment,
            &self.problems,
        ];
        PLACEHOLDERS.into_iter().zip(values).collect()
    }
}

/// The file name of a phase's template: `plan.md`, `build.md` or
/// `feedback.md`. `None` for the experiment phase, which calls no agent.
#[must_use]
pub const fn template_file(phase: Phase) -> Option<&'static str> {
    match phase {
        Phase::Plan => Some("plan.md"),
        Phase::Build => Some("build.md"),
        Phase::Feedback => Some("feedback.md"),
        Phase::Experiment => None,
    }
}

/// The text of the built-in template of a phase.
#[must_use]
pub const fn builtin_text(phase: Phase) -> Option<&'static str> {
    match phase {
        Phase::Plan => Some(PLAN),
        Phase::Build => Some(BUILD),
        Phase::Feedback => Some(FEEDBACK),
        Phase::Experiment => None,
    }
}

/// The three templates of a campaign.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Prompts {
    plan: Template,
    build: Template,
    feedback: Template,
}

fn parse(name: &str, text: &str) -> Result<Template, String> {
    let template = Template::parse(name, text).map_err(|error| error.to_string())?;
    if let Some(unknown) = template
        .placeholders()
        .into_iter()
        .find(|name| *name != OPEN_BRACES && !PLACEHOLDERS.contains(name))
    {
        return Err(format!(
            "the template {name} uses {{{{{unknown}}}}}, and there is no such value; the values \
             are {}",
            PLACEHOLDERS.join(", ")
        ));
    }
    Ok(template)
}

impl Prompts {
    /// The templates of a campaign: for each phase the file that `read`
    /// finds under `.treadmill/prompts/`, or else the built-in one.
    ///
    /// `read` is given the path of a file in the repository and returns its
    /// content, or `None` when there is no such file.
    ///
    /// # Errors
    ///
    /// Returns what is wrong with the first file that cannot be used: it
    /// cannot be read, is too long, is not text, or is not a well-formed
    /// template with known placeholders.
    pub fn load(
        mut read: impl FnMut(&str) -> Result<Option<Vec<u8>>, String>,
    ) -> Result<Self, String> {
        let mut one = |phase: Phase| -> Result<Template, String> {
            let (Some(file), Some(builtin)) = (template_file(phase), builtin_text(phase)) else {
                return Err(format!("the {phase} phase has no template"));
            };
            let path = format!("{PROMPTS_DIR}/{file}");
            let Some(bytes) = read(&path)? else {
                return parse(&format!("{file} (built in)"), builtin);
            };
            if bytes.len() > MAX_TEMPLATE_BYTES {
                return Err(format!(
                    "the template {path} is {} bytes long; the limit is {MAX_TEMPLATE_BYTES}",
                    bytes.len()
                ));
            }
            let text = String::from_utf8(bytes)
                .map_err(|_| format!("the template {path} is not UTF-8 text"))?;
            if text.trim().is_empty() {
                return Err(format!("the template {path} is empty"));
            }
            parse(&path, &text)
        };
        Ok(Self {
            plan: one(Phase::Plan)?,
            build: one(Phase::Build)?,
            feedback: one(Phase::Feedback)?,
        })
    }

    /// The built-in templates.
    ///
    /// # Panics
    ///
    /// Never: the built-in templates are checked by this crate's tests.
    #[must_use]
    pub fn builtin() -> Self {
        Self::load(|_| Ok(None)).unwrap_or_else(|error| unreachable!("{error}"))
    }

    /// The prompt of a phase.
    ///
    /// # Errors
    ///
    /// Returns [`RenderError`] for the experiment phase, which has no
    /// template. Templates that were loaded render without error.
    pub fn render(&self, phase: Phase, values: &Values) -> Result<Rendered, RenderError> {
        let template = match phase {
            Phase::Plan => &self.plan,
            Phase::Build => &self.build,
            Phase::Feedback => &self.feedback,
            Phase::Experiment => {
                return Err(RenderError::Unknown {
                    template: "experiment".to_owned(),
                    line: 0,
                    name: "experiment".to_owned(),
                    known: Vec::new(),
                });
            }
        };
        template.render(&values.map())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn values() -> Values {
        Values {
            mission: "Build a dice roller.".to_owned(),
            campaign: "demo".to_owned(),
            iteration: "7".to_owned(),
            attempt: "2".to_owned(),
            iteration_dir: ".treadmill/iterations/000007".to_owned(),
            plan_file: ".treadmill/iterations/000007/plan.json".to_owned(),
            plan_doc: ".treadmill/iterations/000007/plan.md".to_owned(),
            report_file: ".treadmill/iterations/000007/report.md".to_owned(),
            backlog_dir: ".treadmill/backlog".to_owned(),
            gates: "- test (build stage, required): cargo test".to_owned(),
            merge_rules: "- Deleting a test file: left for a person.".to_owned(),
            history: "- iteration 6: merged".to_owned(),
            candidates: "You may plan one of these items, and no other:".to_owned(),
            learnings: "- The tests need --locked.".to_owned(),
            learnings_file: ".treadmill/LEARNINGS.md".to_owned(),
            metrics: String::new(),
            plan: "{\"item\": \"0001\"}".to_owned(),
            build: "- Call 1: passed the build gates.".to_owned(),
            experiment: "All gates passed.".to_owned(),
            problems: String::new(),
        }
    }

    #[test]
    fn the_built_in_templates_render_with_every_value_in_place() {
        let prompts = Prompts::builtin();
        for phase in [Phase::Plan, Phase::Build, Phase::Feedback] {
            let rendered = prompts.render(phase, &values()).unwrap();
            assert!(rendered.text.contains("Build a dice roller."), "{phase}");
            assert!(!rendered.text.contains("{{"), "{phase}: {}", rendered.text);
            assert!(rendered.text.ends_with('\n'));
        }
        let plan = prompts.render(Phase::Plan, &values()).unwrap().text;
        assert!(plan.contains("`.treadmill/iterations/000007/plan.json`"));
        assert!(plan.contains("- test (build stage, required): cargo test"));
        assert!(plan.contains("- iteration 6: merged"));
        // The example of the plan file is JSON a model can copy.
        assert!(plan.contains("\"acceptance\": ["));

        assert!(plan.contains("- Deleting a test file: left for a person."));

        let build = prompts.render(Phase::Build, &values()).unwrap().text;
        assert!(build.contains("attempt 2"));
        assert!(build.contains("- Deleting a test file: left for a person."));
        assert!(build.contains("{\"item\": \"0001\"}"));

        assert!(prompts.render(Phase::Experiment, &values()).is_err());
    }

    #[test]
    fn a_section_that_does_not_apply_leaves_no_gap() {
        let prompts = Prompts::builtin();
        let mut with = values();
        with.problems = "## What was wrong last time\n\n- the file is missing".to_owned();
        let text = prompts.render(Phase::Plan, &with).unwrap().text;
        assert!(text.ends_with("- the file is missing\n"));
        let without = prompts.render(Phase::Plan, &values()).unwrap().text;
        assert!(!without.contains("\n\n\n"));
        assert!(without.ends_with("One that says the same again is not taken.\n"));
    }

    #[test]
    fn a_file_in_the_repository_replaces_the_built_in_template() {
        let prompts = Prompts::load(|path| {
            Ok((path == ".treadmill/prompts/build.md")
                .then(|| b"Do {{plan}} for {{campaign}}.\n".to_vec()))
        })
        .unwrap();
        assert_eq!(
            prompts.render(Phase::Build, &values()).unwrap().text,
            "Do {\"item\": \"0001\"} for demo.\n"
        );
        // The other two are the built-in ones.
        assert_eq!(
            prompts.render(Phase::Plan, &values()).unwrap(),
            Prompts::builtin().render(Phase::Plan, &values()).unwrap()
        );
    }

    #[test]
    fn a_template_that_cannot_be_used_is_refused_with_its_name() {
        let load = |content: &'static [u8]| {
            Prompts::load(move |path| {
                Ok((path == ".treadmill/prompts/plan.md").then(|| content.to_vec()))
            })
            .unwrap_err()
        };
        let unknown = load(b"Plan for {{misson}}.");
        assert!(unknown.contains(".treadmill/prompts/plan.md"), "{unknown}");
        assert!(unknown.contains("{{misson}}"), "{unknown}");
        assert!(unknown.contains("mission"), "{unknown}");

        assert!(load(b"Plan for {{mission.").contains("not closed"));
        assert!(load(b"  \n").contains("is empty"));
        assert!(load(&[0xff, 0xfe]).contains("not UTF-8"));

        let long = Prompts::load(|path| {
            Ok((path == ".treadmill/prompts/feedback.md")
                .then(|| vec![b'x'; MAX_TEMPLATE_BYTES + 1]))
        })
        .unwrap_err();
        assert!(long.contains("the limit is"), "{long}");

        let unreadable = Prompts::load(|_| Err("the object is gone".to_owned())).unwrap_err();
        assert_eq!(unreadable, "the object is gone");
    }
}
